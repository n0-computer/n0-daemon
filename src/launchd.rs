//! launchd daemons and agents on macOS.

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use n0_error::e;
use plist::{Dictionary, Value};

use crate::{
    Daemon, Error, Paths, RunState, Scope,
    daemon::{SCOPE_ENV, Target},
    files,
    manager::{ServiceManager, ServiceStep},
    platform,
    script::Shell,
    status::Observation,
};

/// How long a stop may take before it counts as failed.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a start may take before it counts as failed.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// The launchd service manager, with daemons for the system and agents for a user.
///
/// Loading a job registers and starts it, so plans have no register step.
#[derive(Debug)]
pub(crate) struct Launchd;

impl ServiceManager for Launchd {
    fn definition(&self, target: &Target<'_>) -> Result<Option<String>, Error> {
        property_list(target.daemon, target.scope, &target.paths).map(Some)
    }

    fn has_register_step(&self) -> bool {
        false
    }

    // `brew services` runs a job of its own label next to n0-daemon's.
    fn install_notes(&self, target: &Target<'_>) -> Vec<String> {
        let name = &target.daemon.name;
        let homebrew = format!("homebrew.mxcl.{name}.plist");
        let definition = target.paths.definition.as_deref();
        match definition.map(|path| path.with_file_name(&homebrew)) {
            Some(path) if path.exists() => {
                let sudo = if target.scope == Scope::System {
                    "sudo "
                } else {
                    ""
                };
                vec![format!(
                    "Homebrew runs {name} too, from {}. Stop it with: {sudo}brew services stop \
                     {name}",
                    path.display()
                )]
            }
            _ => Vec::new(),
        }
    }

    fn step_text(&self, step: ServiceStep, target: &Target<'_>) -> String {
        let label = target.daemon.launchd_label();
        let when = match target.scope {
            Scope::System => "boot",
            Scope::User => "login",
        };
        match step {
            ServiceStep::Stop => format!("Stop {label} and unload it from launchd"),
            ServiceStep::Start => {
                format!("Load {label} into launchd, so it starts now and at {when}")
            }
            ServiceStep::Register
            | ServiceStep::Unregister
            | ServiceStep::AddFirewallRules
            | ServiceStep::RemoveFirewallRules => step.text(),
        }
    }

    fn step_commands(&self, step: ServiceStep, target: &Target<'_>, shell: Shell) -> Vec<String> {
        match step {
            ServiceStep::Stop if is_loaded(target) => {
                vec![shell.command("launchctl", ["bootout", &service(target)])]
            }
            ServiceStep::Start => match &target.paths.definition {
                Some(plist) => vec![shell.command(
                    "launchctl",
                    ["bootstrap", &domain(target.scope), &plist.to_string_lossy()],
                )],
                None => Vec::new(),
            },
            ServiceStep::Stop
            | ServiceStep::Register
            | ServiceStep::Unregister
            | ServiceStep::AddFirewallRules
            | ServiceStep::RemoveFirewallRules => Vec::new(),
        }
    }

    fn create_data_dir(&self, target: &Target<'_>, path: &Path) -> Result<(), Error> {
        files::create_dir(path)?;
        match target.paths.log_file.as_deref().and_then(Path::parent) {
            Some(dir) => files::create_dir(dir),
            None => Ok(()),
        }
    }

    fn create_data_dir_commands(
        &self,
        target: &Target<'_>,
        path: &Path,
        shell: Shell,
    ) -> Vec<String> {
        std::iter::once(path)
            .chain(target.paths.log_file.as_deref().and_then(Path::parent))
            .map(|dir| shell.make_dir(dir))
            .collect()
    }

    fn register(&self, _target: &Target<'_>) -> Result<(), Error> {
        Ok(())
    }

    fn unregister(&self, _target: &Target<'_>) -> Result<(), Error> {
        Ok(())
    }

    /// Loads the service so it starts, or starts it again if it is loaded, and waits until it runs.
    fn start(&self, target: &Target<'_>) -> Result<(), Error> {
        if is_loaded(target) {
            platform::run(launchctl().args(["kickstart", &service(target)]))?;
        } else if let Some(plist) = &target.paths.definition {
            platform::run(
                launchctl()
                    .args(["bootstrap", &domain(target.scope)])
                    .arg(plist),
            )?;
        }
        wait_until_running(target)
    }

    /// Unloads the service, so it stays stopped until the next boot or login.
    fn stop(&self, target: &Target<'_>) -> Result<(), Error> {
        if !is_loaded(target) {
            return Ok(());
        }
        platform::run(launchctl().args(["bootout", &service(target)]))?;
        platform::wait_until(&target.daemon.name, "stop", STOP_TIMEOUT, || {
            !is_loaded(target)
        })
    }

    fn restart(&self, target: &Target<'_>) -> Result<(), Error> {
        if is_loaded(target) {
            platform::run(launchctl().args(["kickstart", "-k", &service(target)]))?;
            wait_until_running(target)
        } else {
            self.start(target)
        }
    }

    fn observe(&self, target: &Target<'_>) -> Observation {
        match platform::run(launchctl().args(["print", &service(target)])) {
            Ok(stdout) => parse_print(&stdout),
            // launchctl knows only loaded jobs, and a stop unloads the job.
            Err(_) => match &target.paths.definition {
                Some(plist) if plist.exists() => RunState::Stopped.into(),
                _ => RunState::NotInstalled.into(),
            },
        }
    }
}

/// Returns the property list of `daemon` in `scope`.
fn property_list(daemon: &Daemon, scope: Scope, paths: &Paths) -> Result<String, Error> {
    let path = |path: &Path| Value::String(path.to_string_lossy().into_owned());
    let arguments = std::iter::once(path(&paths.binary))
        .chain(daemon.args.iter().map(|arg| arg.clone().into()))
        .collect();
    let environment = std::iter::once((SCOPE_ENV, scope.as_env_value()))
        .chain(daemon.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .map(|(key, value)| (key.to_string(), Value::from(value)))
        .collect();
    // KeepAlive restarts the job only after a failed exit, at most every
    // ThrottleInterval seconds. A stop waits ExitTimeOut seconds before SIGKILL.
    let keep_alive = Dictionary::from_iter([("SuccessfulExit".to_string(), Value::Boolean(false))]);
    let log = paths.log_file.as_deref().map(path);
    let values = [
        ("Label", daemon.launchd_label().into()),
        ("ProgramArguments", Value::Array(arguments)),
        ("EnvironmentVariables", Value::Dictionary(environment)),
        ("RunAtLoad", true.into()),
        ("KeepAlive", Value::Dictionary(keep_alive)),
        ("ThrottleInterval", 10_u64.into()),
        ("ExitTimeOut", 30_u64.into()),
    ]
    .into_iter()
    .chain(log.iter().flat_map(|log| {
        [
            ("StandardOutPath", log.clone()),
            ("StandardErrorPath", log.clone()),
        ]
    }))
    .map(|(key, value)| (key.to_string(), value));
    let values: Dictionary = values.collect();
    let mut xml = Vec::new();
    Value::Dictionary(values)
        .to_writer_xml(&mut xml)
        .map_err(|source| e!(Error::Plist, source))?;
    Ok(String::from_utf8_lossy(&xml).into_owned())
}

/// Returns the launchd domain of the scope.
///
/// A user agent belongs to the login session's `gui/<uid>` domain, or to
/// `user/<uid>` when nobody is logged in at the screen, as over ssh.
fn domain(scope: Scope) -> String {
    match scope {
        Scope::System => "system".into(),
        Scope::User => {
            let uid = rustix::process::getuid().as_raw();
            let gui = format!("gui/{uid}");
            if platform::run(Command::new("/bin/launchctl").args(["print", &gui])).is_ok() {
                gui
            } else {
                format!("user/{uid}")
            }
        }
    }
}

/// Returns the service target `<domain>/<label>` that launchctl takes.
fn service(target: &Target<'_>) -> String {
    format!("{}/{}", domain(target.scope), target.daemon.launchd_label())
}

/// Returns a `launchctl` command.
fn launchctl() -> Command {
    Command::new("/bin/launchctl")
}

/// Returns whether launchd has loaded the service.
fn is_loaded(target: &Target<'_>) -> bool {
    platform::run(launchctl().args(["print", &service(target)])).is_ok()
}

/// Waits until launchd reports the service as running.
fn wait_until_running(target: &Target<'_>) -> Result<(), Error> {
    platform::wait_until(&target.daemon.name, "start", START_TIMEOUT, || {
        Launchd.state(target) == RunState::Running
    })
}

/// Reads the state from the output of `launchctl print`.
fn parse_print(stdout: &str) -> Observation {
    // Lines one tab deep are the job's own. Deeper lines belong to nested values.
    let value = |name: &str| {
        stdout.lines().find_map(|line| {
            let line = line
                .strip_prefix('\t')
                .filter(|line| !line.starts_with('\t'))?;
            let (key, value) = line.trim_end().split_once(" = ")?;
            (key == name).then_some(value)
        })
    };
    // Newer macOS versions name the code, as in `78: EX_CONFIG`.
    let exit_code = value("last exit code")
        .and_then(|code| code.split(':').next())
        .and_then(|code| code.trim().parse::<i32>().ok());
    let state = match (value("state"), exit_code) {
        (Some("running"), _) => RunState::Running,
        (_, Some(code)) if code != 0 => RunState::Failed,
        _ if value("last terminating signal").is_some() => RunState::Failed,
        _ => RunState::Stopped,
    };
    Observation {
        state,
        pid: value("pid").and_then(|pid| pid.parse().ok()),
        since: None,
        binary: value("program").map(PathBuf::from),
        definition: value("path").map(PathBuf::from),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::Dirs;

    #[test]
    fn property_list_keeps_arguments_whole_and_restarts_only_failures() {
        let home = Path::new("/Users/A & B");
        let paths = Paths {
            binary: home.join(".local/bin/pigeons"),
            definition: Some(home.join("Library/LaunchAgents/pigeons.plist")),
            dirs: Dirs {
                data: home.join("Library/Application Support/pigeons"),
                config: home.join("Library/Application Support/pigeons"),
                cache: None,
            },
            log_file: Some(home.join("Library/Logs/pigeons.log")),
        };
        let daemon = Daemon::new("pigeons").label("computer.n0.pigeons").args([
            "roost",
            "--relay-url",
            "https://r.example/?a=1&b='<x>'",
        ]);

        let xml = property_list(&daemon, Scope::User, &paths).unwrap();
        let values = Value::from_reader_xml(xml.as_bytes()).unwrap();
        let values = values.as_dictionary().unwrap();

        let arguments: Vec<_> = values["ProgramArguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_string().unwrap())
            .collect();
        assert_eq!(
            arguments,
            [
                "/Users/A & B/.local/bin/pigeons",
                "roost",
                "--relay-url",
                "https://r.example/?a=1&b='<x>'"
            ]
        );
        assert_eq!(values["Label"].as_string(), Some("computer.n0.pigeons"));
        assert_eq!(
            values["KeepAlive"].as_dictionary().unwrap()["SuccessfulExit"].as_boolean(),
            Some(false)
        );
        assert_eq!(
            values["EnvironmentVariables"].as_dictionary().unwrap()[SCOPE_ENV].as_string(),
            Some("user")
        );
        assert_eq!(
            values["StandardOutPath"].as_string(),
            Some("/Users/A & B/Library/Logs/pigeons.log")
        );
    }

    #[test]
    fn parse_print_reads_state_pid_and_exit_code() {
        let running = "gui/501/computer.n0.pigeons = {\n\tpath = /L/x.plist\n\tstate = running\n\t\
                       program = /bin/x\n\tstdout path = /L/x.log\n\tpid = 812\n}";
        let stopped =
            "gui/501/computer.n0.pigeons = {\n\tstate = not running\n\tlast exit code = 0\n}";
        let failed =
            "gui/501/computer.n0.pigeons = {\n\tstate = not running\n\tlast exit code = 78\n}";
        let never = "gui/501/computer.n0.pigeons = {\n\tlast exit code = (never exited)\n}";
        let named = "gui/501/computer.n0.pigeons = {\n\tlast exit code = 78: EX_CONFIG\n}";
        let killed = "gui/501/computer.n0.pigeons = {\n\tlast terminating signal = Killed: 9\n}";
        let tricked = "gui/501/x = {\n\targuments = {\n\t\tpid = 1\n\t}\n\tstate = not running\n}";

        assert_eq!(parse_print(running).state, RunState::Running);
        assert_eq!(parse_print(running).pid, Some(812));
        assert_eq!(parse_print(running).binary, Some(PathBuf::from("/bin/x")));
        assert_eq!(
            parse_print(running).definition,
            Some(PathBuf::from("/L/x.plist"))
        );
        assert_eq!(parse_print(stopped).state, RunState::Stopped);
        assert_eq!(parse_print(failed).state, RunState::Failed);
        assert_eq!(parse_print(never).state, RunState::Stopped);
        assert_eq!(parse_print(named).state, RunState::Failed);
        assert_eq!(parse_print(killed).state, RunState::Failed);
        assert_eq!(parse_print(tricked).pid, None);
    }
}
