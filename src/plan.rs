//! The steps of an installation or removal, shown before they run.

use std::{
    env,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
};

use n0_error::e;

use crate::{
    Daemon, Error, Layout, RunState, Scope, binary,
    daemon::{Target, words_text},
    files,
    manager::{ServiceManager, ServiceStep},
    platform, privilege,
    record::Record,
    status,
};

/// A single change a [`Plan`] makes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Step {
    /// Stops the running service.
    Stop,
    /// Copies the binary into place, replacing an older one.
    CopyBinary {
        /// The binary that runs now.
        from: PathBuf,
        /// Where the service runs it from.
        to: PathBuf,
    },
    /// Creates the data directory.
    CreateDataDir {
        /// The directory.
        path: PathBuf,
    },
    /// Writes the service definition, such as a systemd unit.
    WriteDefinition {
        /// The definition file.
        path: PathBuf,
        /// What the file holds.
        contents: String,
    },
    /// Records the installed version and arguments, for `status` and updates.
    WriteRecord {
        /// The file holding the record.
        path: PathBuf,
        /// What the file holds.
        contents: String,
    },
    /// Registers the service to start at boot or login.
    Register,
    /// Allows the binary through Windows Firewall.
    AddFirewallRules,
    /// Starts the service.
    Start,
    /// Stops the service from starting at boot or login.
    Unregister,
    /// Removes the Windows Firewall rules for the binary.
    RemoveFirewallRules,
    /// Removes the service definition.
    RemoveDefinition {
        /// The definition file.
        path: PathBuf,
    },
    /// Removes the installed binary.
    RemoveBinary {
        /// The binary.
        path: PathBuf,
    },
    /// Removes the record of the installed version and arguments.
    RemoveRecord {
        /// The file holding the record.
        path: PathBuf,
    },
    /// Removes a log file outside the data directory, and its rotated part.
    RemoveLog {
        /// The log file.
        path: PathBuf,
    },
    /// Removes the data directory and everything in it.
    RemoveDataDir {
        /// The directory.
        path: PathBuf,
    },
}

/// The kind of change a plan makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// Installs a daemon that was not installed.
    Install,
    /// Installs over an installed daemon.
    Update,
    /// Removes the daemon.
    Uninstall,
}

/// The steps that install or remove a daemon, to show before they run.
///
/// Its `Display` lists the steps and notes for the user to confirm.
#[derive(Debug, Clone, derive_more::Display)]
#[display("{}", self.text())]
pub struct Plan {
    daemon: Daemon,
    scope: Scope,
    action: Action,
    installed: Option<Record>,
    layout: Layout,
    manager: &'static dyn ServiceManager,
    steps: Vec<Step>,
    notes: Vec<String>,
}

impl Plan {
    /// Returns the plan that installs the running binary as the target's daemon.
    pub(crate) fn install(target: Target<'_>) -> Result<Self, Error> {
        let (daemon, manager) = (target.daemon, target.manager);
        let source = env::current_exe().map_err(|source| {
            e!(Error::Os {
                action: "find the running binary",
                source
            })
        })?;
        #[cfg(unix)]
        if target.scope == Scope::System
            && let Some(dir) = target.layout.binary.parent()
        {
            files::check_root_only(dir)?;
        }
        let state = manager.state(&target);
        let mut steps = Vec::new();
        // launchd keeps the old definition of a loaded job, even a stopped one.
        if state.is_known_installed() {
            steps.push(Step::Stop);
        }
        if !binary::is_same(&source, &target.layout.binary) {
            steps.push(Step::CopyBinary {
                from: source,
                to: target.layout.binary.clone(),
            });
        }
        if manager.has_data_dir_permissions(&target) || !target.layout.data_dir.is_dir() {
            steps.push(Step::CreateDataDir {
                path: target.layout.data_dir.clone(),
            });
        }
        if let (Some(path), Some(contents)) =
            (&target.layout.definition, manager.definition(&target)?)
        {
            steps.push(Step::WriteDefinition {
                path: path.clone(),
                contents,
            });
        }
        let record = Record {
            version: daemon.version.clone(),
            args: daemon.args.clone(),
        };
        steps.push(Step::WriteRecord {
            path: target.record_file(),
            contents: record.encode(),
        });
        if manager.has_register_step() {
            steps.push(Step::Register);
        }
        if manager.has_firewall_rules(&target) {
            steps.push(Step::AddFirewallRules);
        }
        steps.push(Step::Start);

        let mut notes = manager.install_notes(&target);
        if let Some(installed) = target.record()
            && installed.args != record.args
        {
            notes.push(format!(
                "The service's arguments change from {} to {}.",
                args_text(&installed.args),
                args_text(&record.args)
            ));
        }
        if let Some(dir) = target.layout.binary.parent()
            && !is_on_path(dir)
        {
            notes.push(format!(
                "{} is not on your PATH. Add it to run {} by name.",
                dir.display(),
                daemon.name
            ));
        }
        let action = if status::is_installed(state, Some(&target.layout)) {
            Action::Update
        } else {
            Action::Install
        };
        Ok(Self::new(target, action, steps, notes))
    }

    /// Returns the plan that removes the target's daemon, and with `purge` its data and log.
    pub(crate) fn uninstall(target: Target<'_>, purge: bool) -> Result<Self, Error> {
        let (daemon, manager) = (target.daemon, target.manager);
        let state = manager.state(&target);
        let definition = target.layout.definition.clone().filter(|p| p.exists());
        let binary = Some(target.layout.binary.clone()).filter(|p| p.exists());
        let data_dir = Some(target.layout.data_dir.clone()).filter(|p| p.exists());
        let has_data = purge && data_dir.is_some();
        if state == RunState::NotInstalled && definition.is_none() && binary.is_none() && !has_data
        {
            return Err(e!(Error::NotInstalled {
                name: daemon.name.clone(),
                scope: target.scope
            }));
        }
        let mut steps = Vec::new();
        let mut notes = Vec::new();
        if state.is_known_installed() {
            steps.push(Step::Stop);
            if manager.has_register_step() {
                steps.push(Step::Unregister);
            }
        } else if state == RunState::Unknown {
            notes.push(format!(
                "The service manager cannot be asked, so {} may stay registered.",
                daemon.name
            ));
        }
        if manager.has_firewall_rules(&target) {
            steps.push(Step::RemoveFirewallRules);
        }
        if let Some(path) = definition {
            steps.push(Step::RemoveDefinition { path });
        }
        if let Some(path) = binary {
            steps.push(Step::RemoveBinary { path });
        }
        let log = target
            .layout
            .log_file
            .clone()
            .filter(|log| !log.starts_with(&target.layout.data_dir))
            .filter(|log| log.exists() || platform::previous_log(log).exists());
        match (purge, data_dir) {
            (true, data_dir) => {
                if let Some(path) = log {
                    steps.push(Step::RemoveLog { path });
                }
                if let Some(path) = data_dir {
                    steps.push(Step::RemoveDataDir { path });
                }
            }
            (false, Some(data_dir)) => {
                let record_file = target.record_file();
                if record_file.exists() {
                    steps.push(Step::RemoveRecord { path: record_file });
                }
                notes.push(format!(
                    "The data in {} is kept. Remove it yourself to delete it.",
                    data_dir.display()
                ));
            }
            (false, None) => {}
        }
        Ok(Self::new(target, Action::Uninstall, steps, notes))
    }

    fn new(target: Target<'_>, action: Action, steps: Vec<Step>, notes: Vec<String>) -> Self {
        Self {
            daemon: target.daemon.clone(),
            scope: target.scope,
            action,
            installed: target.record(),
            layout: target.layout,
            manager: target.manager,
            steps,
            notes,
        }
    }

    /// Returns the steps in the order they run.
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// Returns what the user should know beyond the steps.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Returns the scope the plan changes.
    pub fn scope(&self) -> Scope {
        self.scope
    }

    /// Returns the layout of the daemon's files in the plan's scope.
    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Checks that this process has the rights the plan's scope needs.
    ///
    /// # Errors
    ///
    /// With [`Error::NotPrivileged`], whose message says how to run the
    /// command again with the right rights.
    pub fn check_privileges(&self) -> Result<(), Error> {
        privilege::check(self.scope)
    }

    /// Returns whether the plan installs, updates or removes the daemon.
    pub fn action(&self) -> Action {
        self.action
    }

    /// Runs the steps in order, and stops at the first that fails.
    ///
    /// # Errors
    ///
    /// If the process lacks the rights the scope needs, or a step fails.
    pub fn apply(&self) -> Result<(), Error> {
        self.apply_with(|_, _| {})
    }

    /// Runs the steps in order like [`Plan::apply`], and before each calls `before_step` with
    /// its index and text.
    ///
    /// # Errors
    ///
    /// If the process lacks the rights the scope needs, or a step fails.
    pub fn apply_with(&self, mut before_step: impl FnMut(usize, &str)) -> Result<(), Error> {
        self.check_privileges()?;
        let target = self.target();
        for (index, step) in self.steps.iter().enumerate() {
            let text = step_text(step, &target);
            tracing::info!("{text}");
            before_step(index, &text);
            run_step(step, &target)?;
        }
        Ok(())
    }

    /// Returns the daemon, scope, layout and manager the plan changes.
    fn target(&self) -> Target<'_> {
        Target {
            daemon: &self.daemon,
            scope: self.scope,
            layout: self.layout.clone(),
            manager: self.manager,
        }
    }

    /// Returns the steps and notes as text for the user.
    fn text(&self) -> String {
        let name = &self.daemon.name;
        let scope = self.scope;
        let new = self.daemon.version.as_deref();
        let old = self
            .installed
            .as_ref()
            .and_then(|record| record.version.as_deref());
        let mut text = match (self.action, old, new) {
            (Action::Install, _, Some(new)) => {
                format!("This installs {name} {new} as a {scope} service:\n\n")
            }
            (Action::Install, _, None) => format!("This installs {name} as a {scope} service:\n\n"),
            (Action::Update, Some(old), Some(new)) if old == new => {
                format!("This reinstalls the {scope} service {name} {new}:\n\n")
            }
            (Action::Update, Some(old), Some(new)) => {
                format!("This updates the {scope} service {name} from {old} to {new}:\n\n")
            }
            (Action::Update, None, Some(new)) => {
                format!("This updates the {scope} service {name} to {new}:\n\n")
            }
            (Action::Update, _, None) => format!("This updates the {scope} service {name}:\n\n"),
            (Action::Uninstall, Some(old), _) => {
                format!("This removes the {scope} service {name} {old}:\n\n")
            }
            (Action::Uninstall, None, _) => {
                format!("This removes the {scope} service {name}:\n\n")
            }
        };
        let target = self.target();
        for (number, step) in self.steps.iter().enumerate() {
            text.push_str(&format!("  {}. {}\n", number + 1, step_text(step, &target)));
        }
        for note in &self.notes {
            text.push_str(&format!("\nNote: {note}\n"));
        }
        text
    }
}

/// Returns the text for a step, in the terms of the target's service manager.
fn step_text(step: &Step, target: &Target<'_>) -> String {
    let manager = target.manager;
    match step {
        Step::Stop => manager.step_text(ServiceStep::Stop, target),
        Step::CopyBinary { from, to } => format!("Copy {} to {}", from.display(), to.display()),
        Step::CreateDataDir { path } if manager.has_data_dir_permissions(target) => format!(
            "Create the data directory {} and let only administrators change it",
            path.display()
        ),
        Step::CreateDataDir { path } => format!("Create the data directory {}", path.display()),
        Step::WriteDefinition { path, .. } => format!(
            "Write the service definition {} to run `{}`",
            path.display(),
            target.command_text()
        ),
        Step::WriteRecord { path, .. } => match &target.daemon.version {
            Some(version) => format!(
                "Record version {version} and the arguments in {}",
                path.display()
            ),
            None => format!("Record the arguments in {}", path.display()),
        },
        Step::Register => manager.step_text(ServiceStep::Register, target),
        Step::AddFirewallRules => manager.step_text(ServiceStep::AddFirewallRules, target),
        Step::Start => manager.step_text(ServiceStep::Start, target),
        Step::Unregister => manager.step_text(ServiceStep::Unregister, target),
        Step::RemoveFirewallRules => manager.step_text(ServiceStep::RemoveFirewallRules, target),
        Step::RemoveDefinition { path } => {
            format!("Remove the service definition {}", path.display())
        }
        Step::RemoveBinary { path } | Step::RemoveRecord { path } => {
            format!("Remove {}", path.display())
        }
        Step::RemoveLog { path } => format!("Remove the log {}", path.display()),
        Step::RemoveDataDir { path } => {
            format!(
                "Remove the data directory {} and everything in it",
                path.display()
            )
        }
    }
}

/// Runs a step.
fn run_step(step: &Step, target: &Target<'_>) -> Result<(), Error> {
    let manager = target.manager;
    match step {
        Step::Stop => manager.stop(target),
        Step::CopyBinary { from, to } => binary::install(from, to),
        Step::CreateDataDir { path } => manager.create_data_dir(target, path),
        Step::WriteDefinition { path, contents } => files::write_file(path, contents),
        Step::WriteRecord { path, contents } => files::write_file(path, contents),
        Step::Register => manager.register(target),
        Step::AddFirewallRules => manager.add_firewall_rules(target),
        // A restart also replaces an old process that the plan could not stop,
        // because the manager did not report it.
        Step::Start => manager.restart(target),
        Step::Unregister => manager.unregister(target),
        Step::RemoveFirewallRules => manager.remove_firewall_rules(target),
        Step::RemoveDefinition { path } => manager.remove_definition(target, path),
        Step::RemoveBinary { path } => binary::remove(path),
        Step::RemoveRecord { path } => files::remove_file(path),
        Step::RemoveLog { path } => {
            files::remove_file(path)?;
            files::remove_file(&platform::previous_log(path))
        }
        Step::RemoveDataDir { path } => files::remove_dir_all(path),
    }
}

/// Returns the arguments quoted for the user to read.
fn args_text(args: &[String]) -> String {
    if args.is_empty() {
        return "no arguments".into();
    }
    format!("`{}`", words_text(args.iter().map(String::as_str)))
}

/// Returns whether `dir` is one of the directories in `PATH`.
fn is_on_path(dir: &Path) -> bool {
    env::var_os("PATH").is_some_and(|paths| env::split_paths(&paths).any(|p| p == dir))
}

/// Asks a yes or no question on the terminal, and returns whether the answer was yes.
///
/// # Errors
///
/// If standard input is not a terminal, so nobody can answer.
pub fn confirm(question: &str) -> Result<bool, Error> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(e!(Error::NoTerminal));
    }
    let os_error = |source| {
        e!(Error::Os {
            action: "read the answer",
            source
        })
    };
    eprint!("{question} [y/N] ");
    io::stderr().flush().map_err(os_error)?;
    let mut answer = String::new();
    stdin.lock().read_line(&mut answer).map_err(os_error)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::status::Observation;

    #[derive(Debug)]
    struct FakeManager(RunState);

    impl ServiceManager for FakeManager {
        fn definition(&self, _target: &Target<'_>) -> Result<Option<String>, Error> {
            Ok(Some("definition".into()))
        }

        fn has_register_step(&self) -> bool {
            true
        }

        fn step_text(&self, step: ServiceStep, _target: &Target<'_>) -> String {
            step.text()
        }

        fn register(&self, _target: &Target<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn unregister(&self, _target: &Target<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn start(&self, _target: &Target<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn stop(&self, _target: &Target<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn restart(&self, _target: &Target<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn observe(&self, _target: &Target<'_>) -> Observation {
            self.0.into()
        }
    }

    fn setup_target<'a>(daemon: &'a Daemon, dir: &Path, state: RunState) -> Target<'a> {
        Target {
            daemon,
            scope: Scope::User,
            layout: Layout {
                binary: dir.join("bin").join("hello"),
                definition: Some(dir.join("hello.service")),
                data_dir: dir.join("data"),
                log_file: None,
            },
            manager: Box::leak(Box::new(FakeManager(state))),
        }
    }

    #[test]
    fn install_over_a_running_service_stops_it_and_records_the_version() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").version("1.2.0");
        let target = setup_target(&daemon, dir.path(), RunState::Running);
        let layout = target.layout.clone();

        let plan = Plan::install(target).unwrap();

        assert_eq!(
            plan.steps(),
            [
                Step::Stop,
                Step::CopyBinary {
                    from: env::current_exe().unwrap(),
                    to: layout.binary,
                },
                Step::CreateDataDir {
                    path: layout.data_dir.clone(),
                },
                Step::WriteDefinition {
                    path: dir.path().join("hello.service"),
                    contents: "definition".into(),
                },
                Step::WriteRecord {
                    path: layout.data_dir.join("hello.installed"),
                    contents: "version=1.2.0\n".into(),
                },
                Step::Register,
                Step::Start,
            ]
        );
        assert!(
            plan.to_string()
                .contains("updates the user service hello to 1.2.0")
        );
    }

    #[test]
    fn install_notes_arguments_that_change() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").arg("run");
        let target = setup_target(&daemon, dir.path(), RunState::Stopped);
        fs::create_dir(&target.layout.data_dir).unwrap();
        fs::write(target.record_file(), "arg=run\narg=--port\narg=2 2\n").unwrap();

        let plan = Plan::install(target).unwrap();

        assert!(
            plan.notes()
                .iter()
                .any(|note| note.contains("change from `run --port '2 2'` to `run`")),
            "{:?}",
            plan.notes()
        );
    }

    #[test]
    fn install_does_not_stop_a_service_the_manager_cannot_see() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");

        let plan = Plan::install(setup_target(&daemon, dir.path(), RunState::Unknown)).unwrap();

        assert!(matches!(
            plan.steps().first(),
            Some(Step::CopyBinary { .. })
        ));
        assert!(!plan.steps().contains(&Step::Stop));
    }

    #[test]
    fn uninstall_keeps_a_registration_it_cannot_see_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let definition = dir.path().join("hello.service");
        fs::write(&definition, "definition").unwrap();

        let plan =
            Plan::uninstall(setup_target(&daemon, dir.path(), RunState::Unknown), false).unwrap();

        assert_eq!(plan.steps(), [Step::RemoveDefinition { path: definition }]);
        assert!(
            plan.notes()
                .iter()
                .any(|note| note.contains("may stay registered"))
        );
    }

    #[test]
    fn purge_removes_leftover_data_and_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let log = dir.path().join("hello.log");
        target.layout.log_file = Some(log.clone());
        fs::create_dir(&target.layout.data_dir).unwrap();
        fs::write(&log, "line\n").unwrap();
        let data_dir = target.layout.data_dir.clone();

        let plan = Plan::uninstall(target, true).unwrap();
        plan.apply_with(|_, _| {}).unwrap();

        assert_eq!(
            plan.steps(),
            [
                Step::RemoveLog { path: log.clone() },
                Step::RemoveDataDir {
                    path: data_dir.clone()
                },
            ]
        );
        assert!(!log.exists());
        assert!(!data_dir.exists());
    }

    #[test]
    fn uninstall_of_nothing_fails() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");

        let result = Plan::uninstall(
            setup_target(&daemon, dir.path(), RunState::NotInstalled),
            false,
        );

        assert!(matches!(result, Err(Error::NotInstalled { .. })));
    }
}
