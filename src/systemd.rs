//! systemd services on Linux.

use std::{path::Path, process::Command};

use crate::{
    Daemon, Error, Layout, RunState, Scope,
    daemon::{SCOPE_ENV, Target},
    files,
    manager::{ServiceManager, ServiceStep},
    platform,
    status::Observation,
};

/// Characters an `ExecStart=` word may hold without quotes.
const PLAIN: &str = "/._:,@+=-";
/// The settings of a sandboxed system unit, apart from the directory it may write.
const SANDBOX: &str = "\
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictSUIDSGID=yes
RestrictRealtime=yes
RestrictNamespaces=yes
LockPersonality=yes
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK
SystemCallArchitectures=native
SystemCallFilter=@system-service
SystemCallErrorNumber=EPERM
";

/// The systemd service manager, of the system or of the user.
#[derive(Debug)]
pub(crate) struct Systemd;

impl ServiceManager for Systemd {
    fn definition(&self, target: &Target<'_>) -> Result<Option<String>, Error> {
        Ok(Some(unit(target.daemon, target.scope, &target.layout)))
    }

    fn has_register_step(&self) -> bool {
        true
    }

    fn install_notes(&self, target: &Target<'_>) -> Vec<String> {
        let user = std::env::var("USER").or_else(|_| std::env::var("LOGNAME"));
        match (target.scope, user) {
            (Scope::User, Ok(user))
                if !Path::new("/var/lib/systemd/linger").join(&user).exists() =>
            {
                vec![format!(
                    "{} runs while you are logged in. To run it from boot until shutdown, run: \
                     sudo loginctl enable-linger {user}",
                    target.daemon.name
                )]
            }
            _ => Vec::new(),
        }
    }

    fn step_text(&self, step: ServiceStep, target: &Target<'_>) -> String {
        let unit = unit_name(target);
        let when = match target.scope {
            Scope::System => "boot",
            Scope::User => "login",
        };
        match step {
            ServiceStep::Stop => format!("Stop {unit}"),
            ServiceStep::Register => format!("Enable {unit} to start at {when}"),
            ServiceStep::Start => format!("Start {unit}"),
            ServiceStep::Unregister => format!("Disable {unit}"),
            ServiceStep::AddFirewallRules | ServiceStep::RemoveFirewallRules => step.text(),
        }
    }

    fn remove_definition(&self, target: &Target<'_>, path: &Path) -> Result<(), Error> {
        files::remove_file(path)?;
        platform::run(systemctl(target.scope).arg("daemon-reload")).map(drop)
    }

    fn register(&self, target: &Target<'_>) -> Result<(), Error> {
        platform::run(systemctl(target.scope).arg("daemon-reload"))?;
        platform::run(systemctl(target.scope).args(["enable", &unit_name(target)])).map(drop)
    }

    fn unregister(&self, target: &Target<'_>) -> Result<(), Error> {
        platform::run(systemctl(target.scope).args(["disable", &unit_name(target)])).map(drop)
    }

    fn start(&self, target: &Target<'_>) -> Result<(), Error> {
        platform::run(systemctl(target.scope).args(["start", &unit_name(target)])).map(drop)
    }

    fn stop(&self, target: &Target<'_>) -> Result<(), Error> {
        platform::run(systemctl(target.scope).args(["stop", &unit_name(target)])).map(drop)
    }

    fn restart(&self, target: &Target<'_>) -> Result<(), Error> {
        platform::run(systemctl(target.scope).args(["restart", &unit_name(target)])).map(drop)
    }

    fn observe(&self, target: &Target<'_>) -> Observation {
        let show = [
            "show",
            "--property=LoadState,ActiveState,SubState,MainPID,StateChangeTimestamp",
            &unit_name(target),
        ];
        match platform::run(systemctl(target.scope).args(show)) {
            Ok(stdout) => parse_show(&stdout),
            Err(err) => {
                tracing::debug!("cannot ask systemd about {}: {err}", target.daemon.name);
                RunState::Unknown.into()
            }
        }
    }

    fn print_logs(
        &self,
        target: &Target<'_>,
        lines: Option<usize>,
        follow: bool,
    ) -> Result<(), Error> {
        let mut command = Command::new("journalctl");
        match target.scope {
            Scope::System => command.args(["-u", &unit_name(target)]),
            Scope::User => command.args(["--user-unit", &unit_name(target)]),
        };
        if let Some(lines) = lines {
            command.arg(format!("--lines={lines}"));
        }
        command.arg(if follow { "--follow" } else { "--no-pager" });
        platform::run_attached(&mut command)
    }
}

/// Returns the unit of `daemon` in `scope`.
fn unit(daemon: &Daemon, scope: Scope, layout: &Layout) -> String {
    let exec = std::iter::once(layout.binary.to_string_lossy().into_owned())
        .chain(daemon.args.iter().cloned())
        .map(|word| exec_word(&word))
        .collect::<Vec<_>>()
        .join(" ");
    let environment: String = std::iter::once((SCOPE_ENV, scope.as_env_value()))
        .chain(daemon.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .map(|(key, value)| format!("Environment={}\n", environment_assignment(key, value)))
        .collect();
    let (order, wanted_by) = match scope {
        Scope::System => {
            let after: String = daemon
                .after
                .iter()
                .map(|name| {
                    if name.contains('.') {
                        format!("After={name}\n")
                    } else {
                        format!("After={name}.service\n")
                    }
                })
                .collect();
            (
                format!("After=network-online.target\nWants=network-online.target\n{after}"),
                "multi-user.target",
            )
        }
        Scope::User => (String::new(), "default.target"),
    };
    let working_directory = escape_specifiers(&layout.data_dir.to_string_lossy());
    let sandbox = if daemon.sandbox && scope == Scope::System {
        format!("{SANDBOX}ReadWritePaths={working_directory}\n")
    } else {
        String::new()
    };
    format!(
        "[Unit]\n\
         Description={description}\n\
         {order}\n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         WorkingDirectory={working_directory}\n\
         {environment}\
         Restart=on-failure\n\
         RestartSec=5s\n\
         {sandbox}\
         \n\
         [Install]\n\
         WantedBy={wanted_by}\n",
        description = escape_specifiers(daemon.description_or_name()),
    )
}

/// Quotes a word for an `ExecStart=` line.
///
/// systemd expands `%` specifiers and `$` variables even inside quotes, so
/// both are doubled.
fn exec_word(word: &str) -> String {
    let is_plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || PLAIN.contains(c));
    if is_plain {
        return word.to_string();
    }
    let mut quoted = String::from("\"");
    for c in word.chars() {
        match c {
            '\\' | '"' => quoted.extend(['\\', c]),
            '%' | '$' => quoted.extend([c, c]),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// Escapes the `%` specifiers in the value of a systemd setting.
fn escape_specifiers(value: &str) -> String {
    value.replace('%', "%%")
}

/// Quotes a `KEY=value` assignment for `Environment=`, where systemd expands `%` but not `$`.
fn environment_assignment(key: &str, value: &str) -> String {
    let mut quoted = String::from("\"");
    for c in format!("{key}={value}").chars() {
        match c {
            '\\' | '"' => quoted.extend(['\\', c]),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// Returns the name of the unit.
fn unit_name(target: &Target<'_>) -> String {
    format!("{}.service", target.daemon.name)
}

/// Returns a `systemctl` command for the scope's service manager.
fn systemctl(scope: Scope) -> Command {
    let mut command = Command::new("systemctl");
    if scope == Scope::User {
        command.arg("--user");
    }
    command
}

/// Reads the state from the output of `systemctl show`.
fn parse_show(stdout: &str) -> Observation {
    let property = |name: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .filter(|value| !value.is_empty())
    };
    // A unit waiting to restart after a crash is `activating`, in the `auto-restart` substate.
    let restarting = property("SubState").is_some_and(|sub| sub.starts_with("auto-restart"));
    let state = match (property("LoadState"), property("ActiveState")) {
        (_, Some("activating")) if restarting => RunState::Failed,
        (_, Some("active" | "reloading" | "activating" | "deactivating")) => RunState::Running,
        (Some("not-found"), _) => RunState::NotInstalled,
        (Some(_), Some("failed")) => RunState::Failed,
        (Some(_), Some(_)) => RunState::Stopped,
        _ => RunState::Unknown,
    };
    let installed = !matches!(state, RunState::NotInstalled | RunState::Unknown);
    Observation {
        state,
        pid: property("MainPID")
            .and_then(|pid| pid.parse().ok())
            .filter(|&pid| pid != 0),
        since: property("StateChangeTimestamp")
            .filter(|_| installed)
            .map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn layout() -> Layout {
        Layout {
            binary: PathBuf::from("/usr/local/bin/pigeons"),
            definition: Some(PathBuf::from("/etc/systemd/system/pigeons.service")),
            data_dir: PathBuf::from("/var/lib/pigeons"),
            log_file: None,
        }
    }

    #[test]
    fn unit_runs_the_binary_with_its_arguments() {
        let daemon = Daemon::new("pigeons")
            .description("carrier pigeons, 100% reliable")
            .args(["roost", "--relay-url", "https://r.example/?a=1&b=$x"])
            .env("RUST_LOG", "info");

        let unit = unit(&daemon, Scope::System, &layout());

        assert_eq!(
            unit,
            "[Unit]\n\
             Description=carrier pigeons, 100%% reliable\n\
             After=network-online.target\n\
             Wants=network-online.target\n\
             \n\
             [Service]\n\
             Type=simple\n\
             ExecStart=/usr/local/bin/pigeons roost --relay-url \"https://r.example/?a=1&b=$$x\"\n\
             WorkingDirectory=/var/lib/pigeons\n\
             Environment=\"N0_DAEMON_SCOPE=system\"\n\
             Environment=\"RUST_LOG=info\"\n\
             Restart=on-failure\n\
             RestartSec=5s\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n"
        );
    }

    #[test]
    fn system_unit_starts_after_the_given_services() {
        let daemon = Daemon::new("pigeons")
            .after("sshd")
            .after("time-sync.target");

        let unit = unit(&daemon, Scope::System, &layout());

        assert!(unit.contains("After=sshd.service\n"), "{unit}");
        assert!(unit.contains("After=time-sync.target\n"), "{unit}");
    }

    #[test]
    fn sandboxed_system_unit_writes_only_its_data_directory() {
        let daemon = Daemon::new("pigeons").sandbox(true);

        let system = unit(&daemon, Scope::System, &layout());
        let user = unit(&daemon, Scope::User, &layout());

        assert!(system.contains("ProtectSystem=strict\n"), "{system}");
        assert!(
            system.contains("ReadWritePaths=/var/lib/pigeons\n"),
            "{system}"
        );
        assert!(!user.contains("ProtectSystem"), "{user}");
    }

    #[test]
    fn user_unit_starts_with_the_user_session() {
        let unit = unit(&Daemon::new("pigeons"), Scope::User, &layout());

        assert!(unit.contains("WantedBy=default.target\n"), "{unit}");
        assert!(!unit.contains("network-online"), "{unit}");
    }

    #[test]
    fn unit_passes_systemd_analyze() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            binary: PathBuf::from("/bin/true"),
            definition: None,
            data_dir: dir.path().to_path_buf(),
            log_file: None,
        };
        let daemon = Daemon::new("n0-daemon-test")
            .description("a test, 100% harmless")
            .args(["a b", "c\"d", "$e", "%f"])
            .after("time-sync.target")
            .sandbox(true);
        let path = dir.path().join("n0-daemon-test.service");

        for scope in Scope::ALL {
            std::fs::write(&path, unit(&daemon, scope, &layout)).unwrap();
            let output = Command::new("systemd-analyze")
                .args(["verify", "--man=no"])
                .arg(&path)
                .output();

            if let Ok(output) = output {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    !stderr.contains("n0-daemon-test.service:"),
                    "systemd-analyze rejected the {scope} unit: {stderr}"
                );
            }
        }
    }

    #[test]
    fn exec_word_leaves_plain_words_alone() {
        assert_eq!(
            exec_word("/usr/local/bin/pigeons"),
            "/usr/local/bin/pigeons"
        );
        assert_eq!(exec_word("--ssh-port=22"), "--ssh-port=22");
    }

    #[test]
    fn exec_word_escapes_quotes_specifiers_and_variables() {
        assert_eq!(exec_word(""), r#""""#);
        assert_eq!(exec_word("a b"), r#""a b""#);
        assert_eq!(exec_word(r#"say "hi"\"#), r#""say \"hi\"\\""#);
        assert_eq!(exec_word("100%"), r#""100%%""#);
        assert_eq!(exec_word("$HOME"), r#""$$HOME""#);
    }

    #[test]
    fn parse_show_reads_state_pid_and_time() {
        let observation = parse_show(
            "LoadState=loaded\nActiveState=active\nMainPID=1234\n\
             StateChangeTimestamp=Fri 2026-12-18 10:00:00 CET\n",
        );

        assert_eq!(
            observation,
            Observation {
                state: RunState::Running,
                pid: Some(1234),
                since: Some("Fri 2026-12-18 10:00:00 CET".into()),
            }
        );
    }

    #[test]
    fn parse_show_reads_the_states() {
        let state = |load, active| {
            parse_show(&format!(
                "LoadState={load}\nActiveState={active}\nMainPID=0\nStateChangeTimestamp=\n"
            ))
        };

        assert_eq!(state("loaded", "inactive").state, RunState::Stopped);
        assert_eq!(state("loaded", "inactive").pid, None);
        assert_eq!(state("loaded", "failed").state, RunState::Failed);
        assert_eq!(
            parse_show("LoadState=loaded\nActiveState=activating\nSubState=auto-restart\n").state,
            RunState::Failed
        );
        assert_eq!(state("not-found", "inactive").state, RunState::NotInstalled);
        assert_eq!(parse_show("").state, RunState::Unknown);
    }
}
