//! launchd daemons and agents on macOS.

use std::{
    io,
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
#[derive(Debug)]
pub(crate) struct Launchd;

impl ServiceManager for Launchd {
    fn definition(&self, target: &Target<'_>) -> Result<Option<String>, Error> {
        property_list(target.daemon, target.scope, &target.paths).map(Some)
    }

    // launchd registers and starts a job when it loads the job.
    fn has_register_step(&self) -> bool {
        false
    }

    // launchd keeps the old definition of a loaded job, even a stopped one.
    fn has_stop_before_start(&self) -> bool {
        true
    }

    // `brew services` runs its own job, with its own label, next to n0-daemon's.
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
        let when = target.scope.starts_at();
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
            ServiceStep::Stop => loaded_services(target)
                .iter()
                .map(|service| shell.command("launchctl", ["bootout", service]))
                .collect(),
            ServiceStep::Start => match &target.paths.definition {
                Some(plist) => {
                    let domain = domain(target.scope);
                    let service = format!("{domain}/{}", target.daemon.launchd_label());
                    vec![
                        shell.command("launchctl", ["enable", &service]),
                        shell.command(
                            "launchctl",
                            ["bootstrap", &domain, &plist.to_string_lossy()],
                        ),
                    ]
                }
                None => Vec::new(),
            },
            ServiceStep::Register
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
            .filter_map(|dir| shell.make_dir(dir))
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
        if let Some((service, _)) = print(target) {
            platform::run(launchctl().args(["kickstart", &service]))?;
        } else if let Some(plist) = &target.paths.definition {
            let domain = domain(target.scope);
            // A job disabled with `launchctl disable` refuses to load.
            let service = format!("{domain}/{}", target.daemon.launchd_label());
            platform::run(launchctl().args(["enable", &service]))?;
            platform::run(launchctl().args(["bootstrap", &domain]).arg(plist))?;
        }
        wait_until_running(target)
    }

    /// Unloads the service, so it stays stopped until the next boot or login.
    fn stop(&self, target: &Target<'_>) -> Result<(), Error> {
        let loaded = loaded_services(target);
        if loaded.is_empty() {
            return Ok(());
        }
        for service in &loaded {
            platform::run(launchctl().args(["bootout", service]))?;
        }
        platform::wait_until(&target.daemon.name, "stop", STOP_TIMEOUT, || {
            print(target).is_none()
        })
    }

    fn restart(&self, target: &Target<'_>) -> Result<(), Error> {
        if let Some((service, _)) = print(target) {
            platform::run(launchctl().args(["kickstart", "-k", &service]))?;
            wait_until_running(target)
        } else {
            self.start(target)
        }
    }

    fn observe(&self, target: &Target<'_>) -> Observation {
        match print(target) {
            Some((_, stdout)) => parse_print(&stdout),
            // launchctl knows only loaded jobs, and a stop unloads the job.
            None => match &target.paths.definition {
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
    let environment = std::iter::once((SCOPE_ENV.to_string(), scope.to_string()))
        .chain(daemon.env.iter().cloned())
        .map(|(key, value)| (key, Value::from(value)))
        .collect();
    // KeepAlive restarts the job only after a failed exit, at most every
    // ThrottleInterval seconds. A stop waits ExitTimeOut seconds before SIGKILL.
    let keep_alive = Dictionary::from_iter([("SuccessfulExit".to_string(), Value::Boolean(false))]);
    let log = paths.log_file.as_deref().map(path);
    // System Settings shows the app of the first bundle in Login Items. Only a
    // binary inside an app bundle, as in X.app/Contents/MacOS/x, has one.
    let (macos, app) = (paths.binary.parent(), paths.binary.ancestors().nth(3));
    let is_in_bundle = macos.is_some_and(|dir| dir.ends_with("Contents/MacOS"))
        && app.is_some_and(|app| app.extension() == Some("app".as_ref()));
    let bundle = (daemon.identifier.as_deref().filter(|_| is_in_bundle))
        .map(|id| ("AssociatedBundleIdentifiers", Value::Array(vec![id.into()])));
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
    .chain(bundle)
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
        .map_err(|err| {
            let source = io::Error::other(err);
            e!(Error::Os {
                action: "write the launchd property list",
                source
            })
        })?;
    Ok(String::from_utf8_lossy(&xml).into_owned())
}

/// Returns the domain of `scope`: `gui/<uid>` with a login at the screen, else `user/<uid>`.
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

/// Returns the service targets `<domain>/<label>` the job may be loaded as.
fn services(target: &Target<'_>) -> Vec<String> {
    let label = target.daemon.launchd_label();
    match target.scope {
        Scope::System => vec![format!("system/{label}")],
        // A user agent loaded over SSH stays in `user/<uid>` after a login at the screen.
        Scope::User => {
            let uid = rustix::process::getuid().as_raw();
            vec![format!("gui/{uid}/{label}"), format!("user/{uid}/{label}")]
        }
    }
}

/// Returns the service target of the loaded job, and the job's `launchctl print` output.
fn print(target: &Target<'_>) -> Option<(String, String)> {
    services(target).into_iter().find_map(|service| {
        let stdout = platform::run(launchctl().args(["print", &service])).ok()?;
        Some((service, stdout))
    })
}

/// Returns the service targets the job is loaded as.
fn loaded_services(target: &Target<'_>) -> Vec<String> {
    let services = services(target).into_iter();
    services
        .filter(|service| platform::run(launchctl().args(["print", service])).is_ok())
        .collect()
}

/// Returns a `launchctl` command.
fn launchctl() -> Command {
    Command::new("/bin/launchctl")
}

/// Waits until launchd reports the service as running.
fn wait_until_running(target: &Target<'_>) -> Result<(), Error> {
    platform::wait_until(&target.daemon.name, "start", START_TIMEOUT, || {
        Launchd.state(target) == RunState::Running
    })
}

/// Reads the arguments after the program, two tabs deep in the `arguments` of `launchctl print`.
fn arguments(stdout: &str) -> Option<Vec<String>> {
    let mut lines = stdout.lines().skip_while(|line| *line != "\targuments = {");
    lines.next()?;
    let words = lines
        .take_while(|line| line.starts_with("\t\t"))
        .map(|line| line.trim().to_string())
        .skip(1)
        .collect();
    Some(words)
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
    let pid = value("pid").and_then(|pid| pid.parse().ok());
    // A job has a pid only while its process runs, whatever its state is called.
    let state = match (value("state"), exit_code) {
        (Some("running"), _) => RunState::Running,
        _ if pid.is_some() => RunState::Running,
        (_, Some(code)) if code != 0 => RunState::Failed,
        _ if value("last terminating signal").is_some() => RunState::Failed,
        _ => RunState::Stopped,
    };
    Observation {
        state,
        pid,
        since: None,
        binary: value("program").map(PathBuf::from),
        args: arguments(stdout),
        definition: value("path").map(PathBuf::from),
        is_unused_package_unit: false,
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
            fallback_binary: None,
            definition: Some(home.join("Library/LaunchAgents/pigeons.plist")),
            dirs: Dirs {
                data: home.join("Library/Application Support/pigeons"),
                config: home.join("Library/Application Support/pigeons"),
                cache: None,
            },
            log_file: Some(home.join("Library/Logs/pigeons.log")),
        };
        let daemon = Daemon::new("pigeons")
            .identifier("computer.n0.pigeons")
            .args(["roost", "--relay-url", "https://r.example/?a=1&b='<x>'"]);
        let in_bundle = Paths {
            binary: "/Applications/Pigeons.app/Contents/MacOS/pigeons".into(),
            ..paths.clone()
        };

        let xml = property_list(&daemon, Scope::User, &paths).unwrap();
        let values = Value::from_reader_xml(xml.as_bytes()).unwrap();
        let values = values.as_dictionary().unwrap();
        let bundled = property_list(&daemon, Scope::System, &in_bundle).unwrap();
        let bundled = Value::from_reader_xml(bundled.as_bytes()).unwrap();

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
        assert!(!values.contains_key("AssociatedBundleIdentifiers"));
        assert_eq!(
            bundled.as_dictionary().unwrap()["AssociatedBundleIdentifiers"],
            Value::Array(vec!["computer.n0.pigeons".into()])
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
        let renamed = "gui/501/computer.n0.pigeons = {\n\tstate = spawned\n\tpid = 812\n}";
        let arguments = "system/x = {\n\targuments = {\n\t\t/usr/local/bin/x\n\t\troost\n\t\t\
                         --ssh-port\n\t\t2222\n\t}\n\tstate = running\n}";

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
        assert_eq!(parse_print(tricked).state, RunState::Stopped);
        assert_eq!(parse_print(renamed).state, RunState::Running);
        assert_eq!(parse_print(running).args, None);
        assert_eq!(
            parse_print(arguments).args,
            Some(vec!["roost".into(), "--ssh-port".into(), "2222".into()])
        );
    }
}
