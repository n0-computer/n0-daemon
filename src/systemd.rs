//! systemd services on Linux.

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

use n0_error::e;
use tracing::debug;

use crate::{
    Daemon, Error, Paths, RunState, Scope,
    daemon::{SCOPE_ENV, Target, words_text},
    files,
    manager::{self, PackageDefinition, ServiceManager, ServiceStep},
    platform,
    script::Shell,
    status::Observation,
};

/// The directory present when systemd started the machine, as `sd_booted` checks.
const BOOTED_DIR: &str = "/run/systemd/system";
/// The file present on NixOS, where the system's units are read-only.
const NIXOS_MARKER: &str = "/etc/NIXOS";
/// The directories packages install units into, with `system` and `user` inside.
const PACKAGE_UNIT_DIRS: [&str; 2] = ["/usr/lib/systemd", "/lib/systemd"];
/// Characters an `ExecStart=` word may hold without quotes.
const PLAIN: &str = "/._:,@+=-";
/// The settings of a sandboxed system unit.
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
SystemCallFilter=@system-service
SystemCallErrorNumber=EPERM
";
/// The settings of a system unit for a temporary user.
///
/// Without root, the service needs the capability to bind low ports.
const DYNAMIC_USER: &str = "\
DynamicUser=yes
AmbientCapabilities=CAP_NET_BIND_SERVICE
";
/// The architectures a sandboxed unit may make system calls for, in systemd's names.
///
/// The binary's architecture can differ from systemd's, as for a 64-bit binary
/// on 32-bit Raspberry Pi OS.
const SYSTEM_CALL_ARCHITECTURES: &str = if cfg!(target_arch = "x86_64") {
    "native x86-64"
} else if cfg!(target_arch = "aarch64") {
    "native arm64"
} else if cfg!(target_arch = "x86") {
    "native x86"
} else if cfg!(target_arch = "arm") {
    "native arm"
} else if cfg!(target_arch = "riscv64") {
    "native riscv64"
} else {
    "native"
};

/// The systemd service manager, of the system or of the user.
#[derive(Debug)]
pub(crate) struct Systemd;

impl ServiceManager for Systemd {
    fn definition(&self, target: &Target<'_>) -> Result<Option<String>, Error> {
        Ok(Some(unit(target.daemon, target.scope, &target.paths)))
    }

    // StateDirectory= creates it for a system unit, and the daemon itself for a user unit.
    fn creates_data_dir(&self, _target: &Target<'_>) -> bool {
        true
    }

    // With DynamicUser=, systemd keeps /var/lib/<name> in /var/lib/private/<name> and
    // links it, and the same for the cache. An earlier install may have set it.
    fn private_dir(&self, target: &Target<'_>, dir: &Path) -> Option<PathBuf> {
        let parent = dir.parent().filter(|_| target.scope == Scope::System)?;
        Some(parent.join("private").join(dir.file_name()?))
    }

    fn check_reachable(&self, target: &Target<'_>) -> Result<(), Error> {
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        match unreachable_hint(
            target,
            Path::new(BOOTED_DIR).is_dir(),
            runtime_dir.as_deref(),
        ) {
            Some(hint) => Err(e!(Error::ManagerUnavailable { hint })),
            None => Ok(()),
        }
    }

    #[cfg(feature = "clap")]
    fn is_present(&self) -> bool {
        Path::new(BOOTED_DIR).is_dir()
    }

    fn check_installable(&self, target: &Target<'_>) -> Result<(), Error> {
        self.check_reachable(target)?;
        if target.scope == Scope::System && Path::new(NIXOS_MARKER).exists() {
            return Err(e!(Error::ManagerUnavailable {
                hint: format!(
                    "NixOS declares its system services in its configuration, so {} cannot \
                     install or remove itself as one. definition --inplace prints the unit \
                     to declare there.",
                    target.daemon.name
                )
            }));
        }
        Ok(())
    }

    // systemd restarts a service as one job, and finishes it even when the terminal that
    // asked for it goes away.
    fn has_stop_before_update(&self) -> bool {
        false
    }

    fn package_definition(&self, target: &Target<'_>) -> Option<PackageDefinition> {
        own_package_unit(PACKAGE_UNIT_DIRS.map(Path::new), target)
    }

    // Only what the service runs counts. A package's unit may differ in the
    // sandbox's architecture or a Documentation= line.
    fn matches_package(&self, target: &Target<'_>, package: &PackageDefinition) -> bool {
        let Ok(contents) = std::fs::read_to_string(&package.path) else {
            return false;
        };
        let mut paths = target.paths.clone();
        if let Some(binary) = &package.binary {
            paths.binary.clone_from(binary);
        }
        service_lines(&unit(target.daemon, target.scope, &paths)) == service_lines(&contents)
    }

    // systemd loads a unit from the first directory holding it, such as a package's in /usr/lib.
    fn foreign_origin(&self, target: &Target<'_>) -> Option<String> {
        let show = [
            "show",
            "--property=FragmentPath",
            "--value",
            &unit_name(target),
        ];
        let loaded = platform::run(systemctl(target.scope).args(show)).ok();
        let package = self.package_definition(target).map(|package| package.path);
        let own = target.paths.definition.as_deref();
        match loaded.as_deref().map(str::trim) {
            Some(fragment) => foreign_fragment(fragment, own, package.as_deref()),
            None => None,
        }
        .or_else(|| manager::unmarked_definition(target))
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

    // `disable` also removes the enable link of a package's unit, if this install replaced one.
    fn uninstall_notes(&self, target: &Target<'_>) -> Vec<String> {
        let Some(path) = package_unit(target) else {
            return Vec::new();
        };
        let when = match target.scope {
            Scope::System => "boot",
            Scope::User => "login",
        };
        let enable = systemctl_command(
            target,
            Shell::new(target.scope),
            &["enable", "--now", &unit_name(target)],
        );
        vec![format!(
            "After the uninstall, systemd uses the unit in {}. It does not start at {when}. To \
             start it now and at {when}, run: {enable}",
            path.display()
        )]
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

    fn step_commands(&self, step: ServiceStep, target: &Target<'_>, shell: Shell) -> Vec<String> {
        let unit = unit_name(target);
        match step {
            ServiceStep::Stop => vec![systemctl_command(target, shell, &["stop", &unit])],
            ServiceStep::Register => vec![
                systemctl_command(target, shell, &["daemon-reload"]),
                systemctl_command(target, shell, &["enable", &unit]),
            ],
            ServiceStep::Start => vec![systemctl_command(target, shell, &["restart", &unit])],
            ServiceStep::Unregister => vec![systemctl_command(target, shell, &["disable", &unit])],
            ServiceStep::AddFirewallRules | ServiceStep::RemoveFirewallRules => Vec::new(),
        }
    }

    fn remove_definition(&self, target: &Target<'_>, path: &Path) -> Result<(), Error> {
        files::remove_file(path)?;
        platform::run(systemctl(target.scope).arg("daemon-reload")).map(drop)
    }

    fn remove_definition_commands(
        &self,
        target: &Target<'_>,
        path: &Path,
        shell: Shell,
    ) -> Vec<String> {
        vec![
            shell.remove_file(path),
            systemctl_command(target, shell, &["daemon-reload"]),
        ]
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
            "--property=LoadState,ActiveState,SubState,UnitFileState,MainPID,StateChangeTimestamp,\
             FragmentPath,\
             ExecStart",
            &unit_name(target),
        ];
        match platform::run(systemctl(target.scope).args(show)) {
            Ok(stdout) => parse_show(&stdout),
            Err(err) => {
                debug!(name = %target.daemon.name, %err, "cannot ask systemd about the service");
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
        let mut command = Command::new(program("journalctl"));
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
fn unit(daemon: &Daemon, scope: Scope, paths: &Paths) -> String {
    let binary = exec_word(&paths.binary.to_string_lossy(), "%");
    let exec = std::iter::once(binary)
        .chain(daemon.args.iter().map(|arg| exec_word(arg, "%$")))
        .collect::<Vec<_>>()
        .join(" ");
    let environment = std::iter::once((SCOPE_ENV, scope.as_env_value()))
        .chain(daemon.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        // systemd expands `%` in an assignment, but not `$`.
        .map(|(key, value)| format!("Environment={}\n", quote(&format!("{key}={value}"), "%")))
        .collect::<Vec<_>>()
        .concat();
    // StateDirectory= and CacheDirectory= keep the directories writable under ProtectSystem=strict.
    let cache = if daemon.has_cache {
        format!("CacheDirectory={}\n", daemon.name)
    } else {
        String::new()
    };
    let (order, state_directory, sandbox, wanted_by) = match scope {
        Scope::System => {
            let after = daemon
                .after
                .iter()
                .map(|name| {
                    let suffix = if name.contains('.') { "" } else { ".service" };
                    format!("After={name}{suffix}\n")
                })
                .collect::<Vec<_>>()
                .concat();
            (
                format!("After=network-online.target\nWants=network-online.target\n{after}"),
                format!(
                    "StateDirectory={}\n{cache}{}",
                    daemon.name,
                    if daemon.dynamic_user {
                        DYNAMIC_USER
                    } else {
                        ""
                    }
                ),
                if daemon.sandbox {
                    format!("{SANDBOX}SystemCallArchitectures={SYSTEM_CALL_ARCHITECTURES}\n")
                } else {
                    String::new()
                },
                "multi-user.target",
            )
        }
        Scope::User => (
            String::new(),
            String::new(),
            String::new(),
            "default.target",
        ),
    };
    format!(
        "[Unit]\n\
         Description={description}\n\
         {order}\n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         {state_directory}\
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

/// Quotes a word for an `ExecStart=` line, and doubles the characters in `doubled`.
///
/// systemd expands `%` specifiers even inside quotes, and `$` variables in the
/// arguments but not in the program's path.
fn exec_word(word: &str, doubled: &str) -> String {
    let is_plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || PLAIN.contains(c));
    if is_plain {
        return word.to_string();
    }
    quote(word, doubled)
}

/// Quotes `text` for a systemd setting, and doubles the characters in `doubled`.
fn quote(text: &str, doubled: &str) -> String {
    let mut quoted = String::from("\"");
    for c in text.chars() {
        match c {
            '\\' | '"' => quoted.extend(['\\', c]),
            c if doubled.contains(c) => quoted.extend([c, c]),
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

/// Returns the name of the unit.
fn unit_name(target: &Target<'_>) -> String {
    format!("{}.service", target.daemon.name)
}

/// Returns a `systemctl` command for the scope's service manager.
fn systemctl(scope: Scope) -> Command {
    let mut command = Command::new(program("systemctl"));
    if scope == Scope::User {
        command.arg("--user");
    }
    command
}

/// Returns the path of the systemd program `name`, or else `name` for a search of the path.
///
/// Root under sudo may keep a search path its user can change. NixOS keeps the
/// programs outside /usr/bin.
fn program(name: &str) -> PathBuf {
    ["/usr/bin", "/bin", "/run/current-system/sw/bin"]
        .into_iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|path| path.exists())
        .unwrap_or_else(|| PathBuf::from(name))
}

/// Returns the unit of the target's name in a package's directory, if one is there.
///
/// systemd looks in the directories after the install's own, as its search path orders them.
fn package_unit(target: &Target<'_>) -> Option<PathBuf> {
    let own_dir = target.paths.definition.as_deref()?.parent()?;
    let mut command = Command::new(program("systemd-analyze"));
    if target.scope == Scope::User {
        command.arg("--user");
    }
    let dirs = platform::run(command.arg("unit-paths")).ok()?;
    let unit = unit_name(target);
    dirs.lines()
        .map(Path::new)
        .skip_while(|dir| *dir != own_dir)
        .skip(1)
        .map(|dir| dir.join(&unit))
        .find(|path| path.exists())
}

/// Returns the unit of the target's name in the package directories `dirs`, if n0-daemon wrote it.
///
/// Only the first unit counts, because systemd loads that one.
fn own_package_unit<'a>(
    dirs: impl IntoIterator<Item = &'a Path>,
    target: &Target<'_>,
) -> Option<PackageDefinition> {
    let kind = match target.scope {
        Scope::System => "system",
        Scope::User => "user",
    };
    let path = dirs
        .into_iter()
        .map(|dir| dir.join(kind).join(unit_name(target)))
        .find(|path| path.exists())?;
    let contents = std::fs::read_to_string(&path).ok()?;
    let binary = exec_program(&contents);
    target
        .daemon
        .is_own_definition(&contents)
        .then_some(PackageDefinition { path, binary })
}

/// Returns the unit file systemd loads, if it is neither the daemon's own nor the package's.
fn foreign_fragment(fragment: &str, own: Option<&Path>, package: Option<&Path>) -> Option<String> {
    let path = Path::new(fragment);
    let is_known = own == Some(path) || package == Some(path);
    (!fragment.is_empty() && !is_known).then(|| fragment.to_string())
}

/// Returns the program of the first `ExecStart=` line of `unit`, without its quotes.
fn exec_program(unit: &str) -> Option<PathBuf> {
    let exec = unit
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart="))?;
    let program = match exec.strip_prefix('"') {
        Some(quoted) => {
            let mut program = String::new();
            let mut chars = quoted.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    '\\' => program.extend(chars.next()),
                    c => program.push(c),
                }
            }
            program.replace("%%", "%")
        }
        None => exec.split_whitespace().next()?.to_string(),
    };
    Some(PathBuf::from(program))
}

/// Returns the lines of `unit` that decide what the service runs, sorted.
fn service_lines(unit: &str) -> Vec<&str> {
    let mut lines = unit
        .lines()
        .filter(|line| line.starts_with("ExecStart=") || line.starts_with("Environment="))
        .collect::<Vec<_>>();
    lines.sort_unstable();
    lines
}

/// Returns a `systemctl` command line with `args`, for the user to run.
fn systemctl_command(target: &Target<'_>, shell: Shell, args: &[&str]) -> String {
    let user = (target.scope == Scope::User).then_some("--user");
    shell.command("systemctl", user.into_iter().chain(args.iter().copied()))
}

/// Returns why this process cannot reach the systemd of the target's scope, if it cannot.
fn unreachable_hint(
    target: &Target<'_>,
    is_booted: bool,
    runtime_dir: Option<&Path>,
) -> Option<String> {
    let name = &target.daemon.name;
    if !is_booted {
        let command = env::current_exe()
            .map_or_else(|_| name.clone(), |exe| exe.to_string_lossy().into_owned());
        let command = words_text(
            std::iter::once(command.as_str()).chain(target.daemon.args.iter().map(String::as_str)),
        );
        return Some(format!(
            "systemd does not run on this machine, so {name} cannot install or control itself \
             as a service. Run `{command}` with the service manager you use instead."
        ));
    }
    if target.scope == Scope::System {
        return None;
    }
    match runtime_dir {
        None => {
            let uid = rustix::process::getuid().as_raw();
            Some(format!(
                "cannot reach your systemd user instance, because XDG_RUNTIME_DIR is not set, as \
                 after su or sudo. Log in as yourself, or run: \
                 export XDG_RUNTIME_DIR=/run/user/{uid}"
            ))
        }
        Some(dir) if !dir.join("systemd/private").exists() => Some(format!(
            "your systemd user instance does not run, so {name} cannot install or control itself \
             as a user service. Pass --system to use the system service instead."
        )),
        Some(_) => None,
    }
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
    // systemd always loads a package's unit. While the unit is disabled and stopped, status
    // and installs count it as not installed.
    let is_package_unit = property("FragmentPath").is_some_and(|path| {
        PACKAGE_UNIT_DIRS
            .iter()
            .any(|dir| Path::new(path).starts_with(dir))
    });
    let is_disabled = property("UnitFileState") == Some("disabled");
    let state = match (property("LoadState"), property("ActiveState")) {
        (_, Some("activating")) if restarting => RunState::Failed,
        (_, Some("active" | "reloading" | "activating" | "deactivating")) => RunState::Running,
        (Some("not-found"), _) => RunState::NotInstalled,
        (Some(_), Some("failed")) => RunState::Failed,
        (Some(_), Some(_)) => RunState::Stopped,
        _ => RunState::Unknown,
    };
    Observation {
        state,
        pid: property("MainPID")
            .and_then(|pid| pid.parse().ok())
            .filter(|&pid| pid != 0),
        since: property("StateChangeTimestamp")
            .filter(|_| state.is_known_installed())
            .map(str::to_string),
        // systemd writes a command as `{ path=/usr/bin/x ; argv[]=/usr/bin/x run ; ... }`.
        binary: property("ExecStart")
            .and_then(|exec| exec.strip_prefix("{ path=")?.split(" ;").next())
            .map(PathBuf::from),
        // The words of argv[] lose their quotes, but still show a change.
        args: property("ExecStart")
            .and_then(|exec| exec.split_once("argv[]=")?.1.split(" ;").next())
            .map(|argv| {
                argv.split_whitespace()
                    .skip(1)
                    .map(str::to_string)
                    .collect()
            }),
        definition: property("FragmentPath").map(PathBuf::from),
        is_unused_package_unit: is_package_unit && is_disabled && state == RunState::Stopped,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::Dirs;

    fn paths() -> Paths {
        Paths {
            binary: PathBuf::from("/usr/local/bin/pigeons"),
            definition: Some(PathBuf::from("/etc/systemd/system/pigeons.service")),
            dirs: Dirs {
                data: PathBuf::from("/var/lib/pigeons"),
                config: PathBuf::from("/etc/pigeons"),
                cache: None,
            },
            log_file: None,
        }
    }

    #[test]
    fn unit_runs_the_binary_with_its_arguments() {
        let daemon = Daemon::new("pigeons")
            .description("carrier pigeons, 100% reliable")
            .args(["roost", "--relay-url", "https://r.example/?a=1&b=$x"])
            .env("RUST_LOG", "info");

        let unit = unit(&daemon, Scope::System, &paths());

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
             StateDirectory=pigeons\n\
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

        let unit = unit(&daemon, Scope::System, &paths());

        assert!(unit.contains("After=sshd.service\n"), "{unit}");
        assert!(unit.contains("After=time-sync.target\n"), "{unit}");
    }

    #[test]
    fn sandboxed_system_unit_writes_only_its_data_directory() {
        let daemon = Daemon::new("pigeons").sandbox(true);

        let system = unit(&daemon, Scope::System, &paths());
        let user = unit(&daemon, Scope::User, &paths());

        assert!(system.contains("ProtectSystem=strict\n"), "{system}");
        assert!(system.contains("StateDirectory=pigeons\n"), "{system}");
        assert!(
            system.contains("SystemCallArchitectures=native x86-64\n")
                || !cfg!(target_arch = "x86_64"),
            "{system}"
        );
        assert!(!user.contains("ProtectSystem"), "{user}");
    }

    #[test]
    fn system_unit_runs_as_a_temporary_user_that_can_bind_low_ports() {
        let daemon = Daemon::new("pigeons").dynamic_user(true);

        let system = unit(&daemon, Scope::System, &paths());
        let user = unit(&daemon, Scope::User, &paths());
        let root = unit(&Daemon::new("pigeons"), Scope::System, &paths());

        assert!(system.contains("DynamicUser=yes\n"), "{system}");
        assert!(
            system.contains("AmbientCapabilities=CAP_NET_BIND_SERVICE\n"),
            "{system}"
        );
        assert!(!user.contains("DynamicUser"), "{user}");
        assert!(!root.contains("DynamicUser"), "{root}");
    }

    #[test]
    fn private_dir_is_in_the_private_directory_of_the_system_scope_only() {
        let daemon = Daemon::new("pigeons");
        let dir = Path::new("/var/lib/pigeons");

        let system = Systemd.private_dir(&setup_target(&daemon, Scope::System), dir);
        let user = Systemd.private_dir(&setup_target(&daemon, Scope::User), dir);

        assert_eq!(system, Some(PathBuf::from("/var/lib/private/pigeons")));
        assert_eq!(user, None);
    }

    #[test]
    fn system_unit_lets_systemd_create_a_cache_only_for_a_daemon_with_one() {
        let daemon = Daemon::new("pigeons").cache(true);

        let system = unit(&daemon, Scope::System, &paths());
        let user = unit(&daemon, Scope::User, &paths());
        let without = unit(&Daemon::new("pigeons"), Scope::System, &paths());

        assert!(system.contains("CacheDirectory=pigeons\n"), "{system}");
        assert!(!user.contains("CacheDirectory"), "{user}");
        assert!(!without.contains("CacheDirectory"), "{without}");
    }

    #[test]
    fn user_unit_starts_with_the_user_session() {
        let unit = unit(&Daemon::new("pigeons"), Scope::User, &paths());

        assert!(unit.contains("WantedBy=default.target\n"), "{unit}");
        assert!(!unit.contains("network-online"), "{unit}");
        assert!(!unit.contains("StateDirectory"), "{unit}");
    }

    #[test]
    fn unit_passes_systemd_analyze() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            binary: PathBuf::from("/bin/true"),
            definition: None,
            dirs: Dirs {
                data: dir.path().to_path_buf(),
                config: dir.path().to_path_buf(),
                cache: None,
            },
            log_file: None,
        };
        let daemon = Daemon::new("n0-daemon-test")
            .description("a test, 100% harmless")
            .args(["a b", "c\"d", "$e", "%f"])
            .after("time-sync.target")
            .sandbox(true)
            .dynamic_user(true)
            .cache(true);
        let path = dir.path().join("n0-daemon-test.service");

        for scope in Scope::ALL {
            std::fs::write(&path, unit(&daemon, scope, &paths)).unwrap();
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

    fn setup_target(daemon: &Daemon, scope: Scope) -> Target<'_> {
        Target {
            daemon,
            scope,
            paths: paths(),
            manager: &Systemd,
        }
    }

    #[test]
    fn own_package_unit_is_the_first_unit_of_the_name_if_it_has_the_scope_variable() {
        let dir = tempfile::tempdir().unwrap();
        let (usr_lib, lib) = (dir.path().join("usr"), dir.path().join("lib"));
        let daemon = Daemon::new("hello");
        let system = setup_target(&daemon, Scope::System);
        let user = setup_target(&daemon, Scope::User);
        for kind in ["system", "user"] {
            std::fs::create_dir_all(usr_lib.join(kind)).unwrap();
            std::fs::create_dir_all(lib.join(kind)).unwrap();
        }
        std::fs::write(
            usr_lib.join("system/hello.service"),
            "ExecStart=/usr/bin/hello",
        )
        .unwrap();
        let own = format!("ExecStart=/usr/bin/hello run\nEnvironment=\"{SCOPE_ENV}=user\"\n");
        std::fs::write(lib.join("system/hello.service"), &own).unwrap();
        std::fs::write(lib.join("user/hello.service"), &own).unwrap();

        let hidden = own_package_unit([usr_lib.as_path(), lib.as_path()], &system);
        let found = own_package_unit([usr_lib.as_path(), lib.as_path()], &user);

        assert_eq!(hidden, None);
        assert_eq!(
            found,
            Some(PackageDefinition {
                path: lib.join("user/hello.service"),
                binary: Some(PathBuf::from("/usr/bin/hello")),
            })
        );
    }

    #[test]
    fn exec_program_reads_a_quoted_path() {
        let quoted = exec_program("ExecStart=\"/opt/my app/100%% x\" run\n");
        let plain = exec_program("[Service]\nExecStart=/usr/bin/x run\n");

        assert_eq!(quoted, Some(PathBuf::from("/opt/my app/100% x")));
        assert_eq!(plain, Some(PathBuf::from("/usr/bin/x")));
        assert_eq!(exec_program("[Service]\n"), None);
    }

    #[test]
    fn foreign_fragment_skips_the_own_and_the_package_unit() {
        let own = Path::new("/etc/systemd/system/x.service");
        let package = Path::new("/usr/lib/systemd/system/x.service");

        let foreign = |fragment| foreign_fragment(fragment, Some(own), Some(package));

        assert_eq!(foreign("/etc/systemd/system/x.service"), None);
        assert_eq!(foreign("/usr/lib/systemd/system/x.service"), None);
        assert_eq!(foreign(""), None);
        assert_eq!(
            foreign("/usr/local/lib/systemd/system/x.service").as_deref(),
            Some("/usr/local/lib/systemd/system/x.service")
        );
    }

    #[test]
    fn matches_package_compares_the_command_and_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").arg("run");
        let other = Daemon::new("hello").arg("run").arg("--port=2222");
        let path = dir.path().join("hello.service");
        let binary = PathBuf::from("/usr/bin/hello");
        let mut paths = paths();
        paths.binary.clone_from(&binary);
        let unit = unit(&daemon, Scope::System, &paths).replacen(
            "[Unit]\n",
            "[Unit]\nDocumentation=https://x\n",
            1,
        );
        std::fs::write(&path, unit).unwrap();
        let package = PackageDefinition {
            path,
            binary: Some(binary),
        };

        let environment = Daemon::new("hello").arg("run").env("RUST_LOG", "debug");
        let matches =
            |daemon| Systemd.matches_package(&setup_target(daemon, Scope::System), &package);

        assert!(matches(&daemon));
        assert!(!matches(&other));
        assert!(!matches(&environment));
    }

    #[test]
    fn unreachable_hint_explains_a_machine_without_systemd() {
        let daemon = Daemon::new("pigeons").arg("roost");

        let hint = unreachable_hint(&setup_target(&daemon, Scope::System), false, None).unwrap();

        assert!(
            hint.contains("systemd does not run on this machine"),
            "{hint}"
        );
        assert!(hint.contains(" roost`"), "{hint}");
    }

    #[test]
    fn unreachable_hint_checks_the_user_instance() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("pigeons");
        let user = setup_target(&daemon, Scope::User);

        let unset = unreachable_hint(&user, true, None).unwrap();
        let stopped = unreachable_hint(&user, true, Some(dir.path())).unwrap();
        std::fs::create_dir(dir.path().join("systemd")).unwrap();
        std::fs::write(dir.path().join("systemd/private"), "").unwrap();
        let running = unreachable_hint(&user, true, Some(dir.path()));
        let system = unreachable_hint(&setup_target(&daemon, Scope::System), true, None);

        assert!(unset.contains("XDG_RUNTIME_DIR is not set"), "{unset}");
        assert!(stopped.contains("user instance does not run"), "{stopped}");
        assert_eq!(running, None);
        assert_eq!(system, None);
    }

    #[test]
    fn step_commands_run_systemctl_of_the_scope() {
        let daemon = Daemon::new("pigeons");
        let user = setup_target(&daemon, Scope::User);
        let system = setup_target(&daemon, Scope::System);

        let register =
            Systemd.step_commands(ServiceStep::Register, &user, Shell::Sh { is_sudo: false });
        let start = Systemd.step_commands(ServiceStep::Start, &system, Shell::Sh { is_sudo: true });
        let remove = Systemd.remove_definition_commands(
            &system,
            Path::new("/etc/systemd/system/pigeons.service"),
            Shell::Sh { is_sudo: true },
        );

        assert_eq!(
            register,
            [
                "systemctl --user daemon-reload",
                "systemctl --user enable pigeons.service"
            ]
        );
        assert_eq!(start, ["sudo systemctl restart pigeons.service"]);
        assert_eq!(
            remove,
            [
                "sudo rm -f /etc/systemd/system/pigeons.service",
                "sudo systemctl daemon-reload"
            ]
        );
    }

    #[test]
    fn exec_word_quotes_only_what_needs_it() {
        assert_eq!(
            exec_word("/usr/local/bin/pigeons", "%"),
            "/usr/local/bin/pigeons"
        );
        assert_eq!(exec_word("/opt/d$x/bin", "%"), r#""/opt/d$x/bin""#);
        assert_eq!(exec_word("--ssh-port=22", "%$"), "--ssh-port=22");
        assert_eq!(exec_word("", "%$"), r#""""#);
        assert_eq!(exec_word("a b", "%$"), r#""a b""#);
        assert_eq!(exec_word(r#"say "hi"\"#, "%$"), r#""say \"hi\"\\""#);
        assert_eq!(exec_word("100%", "%$"), r#""100%%""#);
        assert_eq!(exec_word("$HOME", "%$"), r#""$$HOME""#);
    }

    #[test]
    fn parse_show_reads_state_pid_time_and_files() {
        let observation = parse_show(
            "LoadState=loaded\nActiveState=active\nMainPID=1234\n\
             StateChangeTimestamp=Fri 2026-12-18 10:00:00 CET\n\
             FragmentPath=/usr/lib/systemd/system/x.service\n\
             ExecStart={ path=/usr/bin/x ; argv[]=/usr/bin/x run ; ignore_errors=no ; pid=0 }\n",
        );

        assert_eq!(
            observation,
            Observation {
                state: RunState::Running,
                pid: Some(1234),
                since: Some("Fri 2026-12-18 10:00:00 CET".into()),
                binary: Some(PathBuf::from("/usr/bin/x")),
                args: Some(vec!["run".into()]),
                definition: Some(PathBuf::from("/usr/lib/systemd/system/x.service")),
                is_unused_package_unit: false,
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
        let package = |unit_state| {
            parse_show(&format!(
                "LoadState=loaded\nActiveState=inactive\nUnitFileState={unit_state}\n\
                 FragmentPath=/usr/lib/systemd/user/x.service\n"
            ))
        };
        let unused = package("disabled");
        assert_eq!(unused.state, RunState::Stopped);
        assert_eq!(unused.install_state(), RunState::NotInstalled);
        assert!(!package("enabled").is_unused_package_unit);
        let own = "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\n\
                   FragmentPath=/etc/systemd/system/x.service\n";
        assert_eq!(parse_show(own).install_state(), RunState::Stopped);
        assert_eq!(parse_show("").state, RunState::Unknown);
    }
}
