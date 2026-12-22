//! The steps of an installation or removal, shown before they run.

use std::{
    env, fs,
    io::{self, BufRead, IsTerminal, Write},
    path::{Path, PathBuf},
};

use n0_error::e;
use tracing::info;

use crate::{
    Daemon, Error, Paths, RunState, Scope, binary,
    daemon::{IS_PACKAGED, Target, words_text},
    files,
    manager::{PackageDefinition, ServiceManager, ServiceStep},
    platform, privilege,
    record::Record,
    script::Shell,
    status::Observation,
};

/// The hint for a service from elsewhere.
const MANAGE_HINT: &str = "Manage it the same way.";
/// The hint for an install over a package's service from another binary.
const PACKAGE_INSTALL_HINT: &str =
    "Update it with the package manager, or pass --override to replace it with this binary.";
/// The hint for an uninstall of a package's service from another binary.
const PACKAGE_UNINSTALL_HINT: &str = "Remove it with the package manager.";
/// The hint for an install with other arguments or environment than the package's service.
const PACKAGE_CHANGE_HINT: &str = "The package's unit has other arguments or environment \
     variables than this install. Pass --override to write a unit to /etc that takes precedence \
     over it. Or set the arguments and variables in a drop-in with `systemctl edit`, and run \
     install without them.";

/// The directory Nix keeps its packages in.
const NIX_STORE: &str = "/nix/store";

/// The Nix profiles only root can change.
const NIX_ROOT_PROFILES: [&str; 2] = [
    "/run/current-system/sw/bin",
    "/nix/var/nix/profiles/default/bin",
];

/// A single change a [`Plan`] makes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Step {
    /// Stops the running service.
    Stop,
    /// Copies the binary into place, over an older one.
    ///
    /// With the same `from` and `to`, it gives a binary already in place to root.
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
    /// Removes the record of the version and arguments the service started with.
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
    /// Removes the config directory and everything in it.
    RemoveConfigDir {
        /// The directory.
        path: PathBuf,
    },
    /// Removes the cache directory and everything in it.
    RemoveCacheDir {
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
    /// Updates an installed daemon.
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
    paths: Paths,
    manager: &'static dyn ServiceManager,
    steps: Vec<Step>,
    notes: Vec<String>,
    is_manual_install: bool,
}

impl Plan {
    /// Returns the plan that installs the running binary as the target's daemon.
    pub(crate) fn install(mut target: Target<'_>) -> Result<Self, Error> {
        let (daemon, manager) = (target.daemon, target.manager);
        check_install(&target)?;
        if let Some(plan) = Self::enable_package(&target, false)? {
            return Ok(plan);
        }
        let (binary, source) = service_binary(&target)?;
        let moved = fallback_note(&target, &binary);
        target.paths.binary.clone_from(&binary);
        let observation = manager.observe(&target);
        let state = observation.install_state();
        let mut steps = Vec::new();
        if let Some(from) = source {
            steps.push(Step::CopyBinary { from, to: binary });
        }
        if manager.has_data_dir_permissions(&target)
            || (!manager.creates_data_dir(&target) && !target.paths.dirs.data.is_dir())
        {
            steps.push(Step::CreateDataDir {
                path: target.paths.dirs.data.clone(),
            });
        }
        // The service keeps running until the restart, since it may carry the plan's session.
        let has_stop = manager.has_stop_before_start() && state.is_known_installed();
        push_service_steps(&mut steps, &target, has_stop)?;

        let mut notes = manager.install_notes(&target);
        // Without a start record, as after an older install, the arguments come from
        // the service manager.
        let installed_args = target
            .record()
            .map(|record| record.args)
            .or(observation.args);
        if let Some(installed) = installed_args
            && installed != daemon.args
        {
            notes.push(format!(
                "The service's arguments change from {} to {}.",
                args_text(&installed),
                args_text(&daemon.args)
            ));
        }
        // With the fallback, the user still runs their own binary from the PATH.
        notes.extend(moved.or_else(|| path_note(&target)));
        let action = install_action(state, &target);
        Ok(Self::new(target, action, steps, notes))
    }

    /// Returns the plan for the user to install the target's daemon by hand.
    ///
    /// [`Daemon::manual_install_plan`] describes the plan.
    pub(crate) fn manual_install(mut target: Target<'_>) -> Result<Self, Error> {
        let manager = target.manager;
        check_install(&target)?;
        if let Some(plan) = Self::enable_package(&target, true)? {
            return Ok(plan);
        }
        let (binary, source) = service_binary(&target)?;
        let moved = fallback_note(&target, &binary);
        target.paths.binary.clone_from(&binary);
        let state = manager.observe(&target).install_state();
        let mut steps = Vec::new();
        if manager.has_stop_before_update() && state.is_known_installed() {
            steps.push(Step::Stop);
        }
        if let Some(from) = source {
            steps.push(Step::CopyBinary { from, to: binary });
        }
        if !manager.creates_data_dir(&target) {
            steps.push(Step::CreateDataDir {
                path: target.paths.dirs.data.clone(),
            });
        }
        push_service_steps(&mut steps, &target, false)?;
        let mut notes = manager.install_notes(&target);
        // With the fallback, the user still runs their own binary from the PATH.
        notes.extend(moved.or_else(|| path_note(&target)));
        let action = install_action(state, &target);
        let mut plan = Self::new(target, action, steps, notes);
        plan.is_manual_install = true;
        Ok(plan)
    }

    /// Returns the plan to remove the target's daemon.
    ///
    /// With `purge`, the plan also removes its data, config and log.
    pub(crate) fn uninstall(mut target: Target<'_>, purge: bool) -> Result<Self, Error> {
        let (daemon, manager) = (target.daemon, target.manager);
        check_own(&target, MANAGE_HINT)?;
        let observation = manager.observe(&target);
        let state = observation.install_state();
        let definition = target.paths.definition.clone().filter(|p| p.exists());
        let copy = target.binary_copy();
        let binary = copy.clone().filter(|p| p.exists());
        let dirs = &target.paths.dirs;
        // A link counts even if its target is hidden, as for a temporary user without root.
        let is_present = |path: &Path| path.symlink_metadata().is_ok();
        let private_dir = |dir: &Path| {
            let private = manager.private_dir(&target, dir)?;
            (dir.is_symlink() || private.exists()).then_some(private)
        };
        let data_dir = Some(dirs.data.clone()).filter(|p| is_present(p));
        let private_data_dir = private_dir(&dirs.data);
        let config_dir = Some(dirs.config.clone()).filter(|p| *p != dirs.data && is_present(p));
        // Every uninstall removes the cache, and a purge of the data removes a cache inside it.
        let cache = (dirs.cache.as_deref()).filter(|p| !(purge && p.starts_with(&dirs.data)));
        let cache_dir = cache.filter(|p| is_present(p)).map(Path::to_path_buf);
        let private_cache_dir = cache.and_then(private_dir);
        let has_data = data_dir.is_some() || private_data_dir.is_some() || config_dir.is_some();
        let has_files = cache_dir.is_some() || private_cache_dir.is_some() || (purge && has_data);
        // This check comes before the package check, so that every binary reports NotInstalled.
        if state == RunState::NotInstalled && definition.is_none() && binary.is_none() && !has_files
        {
            return Err(e!(Error::NotInstalled {
                name: daemon.name.clone(),
                scope: target.scope
            }));
        }
        let package = package_to_disable(&target, &observation)?;
        let mut steps = Vec::new();
        let mut notes = Vec::new();
        // The binary the service runs stays, unless an install copied it.
        let runs = observation
            .binary
            .unwrap_or_else(|| target.paths.binary.clone());
        let record = fs::metadata(target.copy_record_file());
        if let Some(package) = &package {
            notes.push(format!(
                "{} and {} stay, because the package installed them.",
                package.path.display(),
                runs.display()
            ));
        } else if matches!(record, Err(err) if err.kind() == io::ErrorKind::PermissionDenied) {
            notes.push(format!(
                "Without root rights, the plan cannot read {}. If an install copied {}, the \
                 uninstall removes it too.",
                dirs.data.display(),
                runs.display()
            ));
        } else if copy.as_ref() != Some(&runs) && runs.exists() {
            notes.push(format!(
                "{} stays, because no install copied it there.",
                runs.display()
            ));
        }
        if state.is_known_installed() {
            steps.push(Step::Stop);
            if manager.has_register_step() {
                steps.push(Step::Unregister);
            }
        } else if state == RunState::Unknown {
            notes.push(format!(
                "The service manager does not answer, so {} may stay registered.",
                daemon.name
            ));
        }
        if package.is_none() {
            notes.extend(manager.uninstall_notes(&target));
        }
        if manager.has_firewall_rules(&target) {
            steps.push(Step::RemoveFirewallRules);
        }
        steps.extend(definition.map(|path| Step::RemoveDefinition { path }));
        steps.extend(binary.map(|path| Step::RemoveBinary { path }));
        steps.extend(cache_dir.map(|path| Step::RemoveCacheDir { path }));
        steps.extend(private_cache_dir.map(|path| Step::RemoveCacheDir { path }));
        let log = target
            .paths
            .log_file
            .clone()
            .filter(|log| !log.starts_with(&target.paths.dirs.data))
            .filter(|log| log.exists() || platform::previous_log(log).exists());
        if purge {
            steps.extend(log.map(|path| Step::RemoveLog { path }));
            steps.extend(data_dir.map(|path| Step::RemoveDataDir { path }));
            steps.extend(private_data_dir.map(|path| Step::RemoveDataDir { path }));
            steps.extend(config_dir.map(|path| Step::RemoveConfigDir { path }));
        } else {
            let record_file = target.record_file();
            if record_file.exists() {
                steps.push(Step::RemoveRecord { path: record_file });
            }
            notes.extend(kept_note(data_dir.as_deref(), config_dir.as_deref()));
        }
        // The plan names the package's files, for an app's hooks to read.
        if let Some(package) = package {
            target.paths.binary = runs;
            target.paths.definition = Some(package.path);
        }
        Ok(Self::new(target, Action::Uninstall, steps, notes))
    }

    fn new(target: Target<'_>, action: Action, steps: Vec<Step>, notes: Vec<String>) -> Self {
        Self {
            daemon: target.daemon.clone(),
            scope: target.scope,
            action,
            installed: target.record(),
            paths: target.paths,
            manager: target.manager,
            steps,
            notes,
            is_manual_install: false,
        }
    }

    /// Returns the plan to enable a package's service of the daemon, or `None` without one.
    ///
    /// Only the package's own binary may enable it, so that an install never
    /// hides the package's unit behind another.
    fn enable_package(target: &Target<'_>, is_manual: bool) -> Result<Option<Self>, Error> {
        let manager = target.manager;
        let package = package_in_effect(target).filter(|_| !target.daemon.override_foreign);
        let Some(package) = package else {
            return Ok(None);
        };
        let observation = manager.observe(target);
        let refuse = |hint| {
            e!(Error::PackageService {
                name: target.daemon.name.clone(),
                path: package.path.clone(),
                hint
            })
        };
        if !is_package_binary(&observation, &package) {
            return Err(refuse(PACKAGE_INSTALL_HINT));
        }
        // Otherwise the package's unit would quietly run without the install's arguments.
        if !manager.matches_package(target, &package) {
            return Err(refuse(PACKAGE_CHANGE_HINT));
        }
        let mut steps = Vec::new();
        if manager.has_register_step() {
            steps.push(Step::Register);
        }
        steps.push(Step::Start);
        // The plan names the package's files, for an app's hooks to read.
        let mut target = target.clone();
        let state = observation.install_state();
        let binary = observation.binary.or(package.binary);
        target.paths.binary = binary.unwrap_or(target.paths.binary);
        target.paths.definition = Some(package.path.clone());
        let mut notes = manager.install_notes(&target);
        notes.push(format!(
            "The service uses {} from the package.",
            package.path.display()
        ));
        let action = install_action(state, &target);
        let mut plan = Self::new(target, action, steps, notes);
        plan.is_manual_install = is_manual;
        Ok(Some(plan))
    }

    /// Adds `notes` after the plan's own notes.
    #[cfg(feature = "clap")]
    pub(crate) fn add_notes(&mut self, notes: Vec<String>) {
        self.notes.extend(notes);
    }

    /// Returns the steps in the order they run.
    #[must_use]
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// Returns what the user should know beyond the steps.
    #[must_use]
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Returns the scope the plan changes.
    #[must_use]
    pub fn scope(&self) -> Scope {
        self.scope
    }

    /// Returns the paths of the daemon's files in the plan's scope.
    #[must_use]
    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// Checks that this process has the rights the plan's scope needs.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotPrivileged`] if the rights are missing. Its message
    /// holds the command to run again with them.
    pub fn check_privileges(&self) -> Result<(), Error> {
        privilege::check(self.scope)
    }

    /// Returns whether the plan installs, updates or removes the daemon.
    #[must_use]
    pub fn action(&self) -> Action {
        self.action
    }

    /// Returns whether [`Daemon::manual_install_plan`] made the plan.
    #[must_use]
    pub fn is_manual_install(&self) -> bool {
        self.is_manual_install
    }

    /// Returns the service definition the plan writes, such as a systemd unit.
    #[must_use]
    pub fn definition(&self) -> Option<&str> {
        self.steps.iter().find_map(|step| match step {
            Step::WriteDefinition { contents, .. } => Some(contents.as_str()),
            _ => None,
        })
    }

    /// Returns the definition the plan writes, or the one for the binary of a package's service.
    ///
    /// A plan for a package's service writes no definition of its own.
    #[cfg(feature = "clap")]
    pub(crate) fn service_definition(&self) -> Result<Option<String>, Error> {
        match self.definition() {
            Some(definition) => Ok(Some(definition.to_string())),
            None => self.daemon.definition(self.scope, &self.paths.binary),
        }
    }

    /// Returns the steps as commands for the user to run by hand.
    ///
    /// The commands are for sh on Unix, with sudo for the system scope, and for
    /// PowerShell on Windows. Comments name each step and the plan's notes.
    #[must_use]
    pub fn script(&self) -> String {
        self.script_with(None)
    }

    /// Returns the script, and writes the definition with the command `definition` if given.
    ///
    /// The script then holds no copy of the definition.
    pub(crate) fn script_with(&self, definition: Option<&[String]>) -> String {
        let shell = Shell::new(self.scope);
        let target = self.target();
        let mut lines = vec![
            shell.comment(&format!("This script {}.", self.summary())),
            shell.comment("Nothing has run yet. Read the commands, then run them yourself."),
        ];
        if let Some(text) = shell.where_to_run(self.scope) {
            lines.push(shell.comment(text));
        }
        // A saved PowerShell script then stops at the first error.
        if shell == Shell::PowerShell {
            lines.push("$ErrorActionPreference = 'Stop'".into());
        }
        // A step with no command has nothing to do now, such as a stop of a daemon
        // that does not run.
        let steps = self
            .steps
            .iter()
            .map(|step| (step, step_commands(step, &target, shell, definition)));
        let steps = steps.filter(|(_, commands)| !commands.is_empty());
        for (number, (step, commands)) in steps.enumerate() {
            lines.push(String::new());
            let text = step_text(step, &target);
            lines.push(shell.comment(&format!("{}. {text}", number + 1)));
            lines.extend(commands);
        }
        for note in &self.notes {
            lines.push(String::new());
            lines.push(shell.comment(&format!("Note: {note}")));
        }
        lines.push(String::new());
        lines.join("\n")
    }

    /// Runs the steps in order, and stops at the first that fails.
    ///
    /// # Errors
    ///
    /// Returns an error if the process lacks the rights the scope needs, or if a
    /// step fails.
    pub fn apply(&self) -> Result<(), Error> {
        self.apply_with(|_, _| {})
    }

    /// Runs the steps in order like [`Plan::apply`], and calls `before_step` before each.
    ///
    /// `before_step` gets the index and the text of the step.
    ///
    /// # Errors
    ///
    /// Returns an error if the process lacks the rights the scope needs, or if a
    /// step fails.
    pub fn apply_with(&self, mut before_step: impl FnMut(usize, &str)) -> Result<(), Error> {
        self.check_privileges()?;
        let target = self.target();
        for (index, step) in self.steps.iter().enumerate() {
            let text = step_text(step, &target);
            info!(step = %text, "applying a plan step");
            before_step(index, &text);
            run_step(step, &target)?;
        }
        Ok(())
    }

    /// Returns the daemon, scope, paths and manager the plan changes.
    fn target(&self) -> Target<'_> {
        Target {
            daemon: &self.daemon,
            scope: self.scope,
            paths: self.paths.clone(),
            manager: self.manager,
        }
    }

    /// Returns what the plan does, as in "installs pigeons 0.3.0 as a user service".
    fn summary(&self) -> String {
        let name = &self.daemon.name;
        let scope = self.scope;
        let new = self.daemon.version.as_deref();
        let old = self
            .installed
            .as_ref()
            .and_then(|record| record.version.as_deref());
        match (self.action, old, new) {
            (Action::Install, _, Some(new)) => {
                format!("installs {name} {new} as a {scope} service")
            }
            (Action::Install, _, None) => format!("installs {name} as a {scope} service"),
            (Action::Update, Some(old), Some(new)) if old == new => {
                format!("reinstalls the {scope} service {name} {new}")
            }
            (Action::Update, Some(old), Some(new)) => {
                format!("updates the {scope} service {name} from {old} to {new}")
            }
            (Action::Update, None, Some(new)) => {
                format!("updates the {scope} service {name} to {new}")
            }
            (Action::Update, _, None) => format!("updates the {scope} service {name}"),
            (Action::Uninstall, Some(old), _) => {
                format!("removes the {scope} service {name} {old}")
            }
            (Action::Uninstall, None, _) => format!("removes the {scope} service {name}"),
        }
    }

    /// Returns the steps and notes as text for the user.
    fn text(&self) -> String {
        let target = self.target();
        let steps = self
            .steps
            .iter()
            .enumerate()
            .map(|(index, step)| format!("  {}. {}\n", index + 1, step_text(step, &target)));
        let notes = self.notes.iter().map(|note| format!("\nNote: {note}\n"));
        std::iter::once(format!("This {}:\n\n", self.summary()))
            .chain(steps)
            .chain(notes)
            .collect()
    }
}

/// Checks the service of the target's name like [`check_own`], unless the daemon overrides it.
fn check_install(target: &Target<'_>) -> Result<(), Error> {
    if target.daemon.override_foreign {
        return Ok(());
    }
    // A packaged build would only replace its package's service with the same binary.
    let hint = if IS_PACKAGED {
        MANAGE_HINT
    } else {
        "Manage it the same way, or pass --override to replace it."
    };
    check_own(target, hint)
}

/// Checks that no service of the target's name comes from outside n0-daemon.
fn check_own(target: &Target<'_>, hint: &'static str) -> Result<(), Error> {
    match target.manager.foreign_origin(target) {
        Some(origin) => Err(e!(Error::ForeignService {
            name: target.daemon.name.clone(),
            origin,
            hint
        })),
        None => Ok(()),
    }
}

/// Returns the package's definition for the target's daemon, unless n0-daemon installed its own.
fn package_in_effect(target: &Target<'_>) -> Option<PackageDefinition> {
    let own = target.paths.definition.as_deref();
    if own.is_some_and(Path::exists) {
        return None;
    }
    target.manager.package_definition(target)
}

/// Returns the definition of a package's service that an uninstall disables, if there is one.
///
/// # Errors
///
/// Returns [`Error::PackageService`] if this process does not run the package's binary.
fn package_to_disable(
    target: &Target<'_>,
    observation: &Observation,
) -> Result<Option<PackageDefinition>, Error> {
    match package_in_effect(target) {
        Some(package) if !is_package_binary(observation, &package) => {
            Err(e!(Error::PackageService {
                name: target.daemon.name.clone(),
                path: package.path,
                hint: PACKAGE_UNINSTALL_HINT
            }))
        }
        package => Ok(package),
    }
}

/// Returns whether this process runs the binary of the package's service.
///
/// The binary is the one the service manager reports, or else the one the
/// package's definition names. Without either, a packaged build counts.
fn is_package_binary(observation: &Observation, package: &PackageDefinition) -> bool {
    let current = platform::current_exe().ok();
    match observation.binary.as_deref().or(package.binary.as_deref()) {
        Some(binary) => current.is_some_and(|current| binary::is_same(&current, binary)),
        None => IS_PACKAGED,
    }
}

/// Returns the binary the target's service runs, and the binary to copy there first.
///
/// The service runs a copy in its installed place, unless the daemon runs in place.
fn service_binary(target: &Target<'_>) -> Result<(PathBuf, Option<PathBuf>), Error> {
    let current = platform::current_exe()?;
    // A copy out of the Nix store still uses libraries in the store, and garbage
    // collection can remove them.
    let (current, in_place) = match nix_profile_link(&current, target.scope)? {
        Some(link) => (link, true),
        None => (current, target.daemon.in_place),
    };
    let is_system = target.scope == Scope::System;
    if in_place {
        // A system service must not run a binary another user can replace.
        #[cfg(unix)]
        if is_system {
            files::check_root_only(&current)?;
        }
        #[cfg(not(unix))]
        if is_system && !binary::is_same(&current, &target.paths.binary) {
            return Err(e!(Error::InsecureDirectory {
                path: current,
                reason: "a system service runs only its copy in Program Files"
            }));
        }
        return Ok((current, None));
    }
    let installed = install_path(target, &Paths::opt_binary(&target.daemon.name))?;
    // An installed binary a user other than root can change gets a copy step, and
    // the step gives the binary to root.
    let is_same = binary::is_same(&current, &installed);
    let is_installed = is_same && (!is_system || is_protected(&current, &installed));
    let from = if is_same { installed.clone() } else { current };
    Ok((installed, (!is_installed).then_some(from)))
}

/// Returns where the service's copy of the binary goes.
///
/// An update keeps the place of the earlier copy. A system service uses
/// `fallback` if another user can change the usual directory.
#[cfg_attr(
    not(unix),
    allow(clippy::unnecessary_wraps, reason = "only Unix checks the directory")
)]
fn install_path(target: &Target<'_>, fallback: &Path) -> Result<PathBuf, Error> {
    let usual = &target.paths.binary;
    let copy = target.binary_copy();
    #[cfg(unix)]
    if target.scope == Scope::System {
        let is_safe = |path: &Path| {
            path.parent()
                .is_none_or(|dir| files::check_root_only(dir).is_ok())
        };
        if let Some(copy) = copy.filter(|path| is_safe(path)) {
            return Ok(copy);
        }
        let dir = usual.parent().unwrap_or(Path::new("/"));
        return match files::check_root_only(dir) {
            Ok(()) => Ok(usual.clone()),
            Err(_) if is_safe(fallback) => Ok(fallback.to_path_buf()),
            Err(err) => Err(err),
        };
    }
    let _ = fallback;
    Ok(copy.unwrap_or_else(|| usual.clone()))
}

/// Returns a note if a system service runs its copy from the fallback directory.
fn fallback_note(target: &Target<'_>, binary: &Path) -> Option<String> {
    let dir = target.paths.binary.parent()?;
    let is_fallback = *binary == Paths::opt_binary(&target.daemon.name);
    #[cfg(unix)]
    let is_fallback = is_fallback && files::check_root_only(dir).is_err();
    is_fallback.then(|| {
        format!(
            "A user other than root can change {}, so the service runs {}.",
            dir.display(),
            binary.display()
        )
    })
}

/// Returns the link a Nix profile has to `binary`, if `binary` is in the Nix store.
///
/// A system service looks first in the profiles only root can change.
///
/// # Errors
///
/// Returns [`Error::NixStore`] if no profile links to `binary`.
fn nix_profile_link(binary: &Path, scope: Scope) -> Result<Option<PathBuf>, Error> {
    let Ok(real) = binary.canonicalize() else {
        return Ok(None);
    };
    if !real.starts_with(NIX_STORE) {
        return Ok(None);
    }
    let search = env::var_os("PATH").unwrap_or_default();
    let on_path = env::split_paths(&search);
    let root = NIX_ROOT_PROFILES.iter().map(PathBuf::from);
    let dirs: Vec<PathBuf> = match scope {
        Scope::System => root.chain(on_path).collect(),
        Scope::User => on_path.chain(root).collect(),
    };
    match find_link(&real, dirs) {
        Some(link) => Ok(Some(link)),
        None => Err(e!(Error::NixStore { binary: real })),
    }
}

/// Returns the first link in `dirs` to `binary`, outside the Nix store.
fn find_link(binary: &Path, dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let name = binary.file_name()?;
    dirs.into_iter().map(|dir| dir.join(name)).find(|link| {
        !link.starts_with(NIX_STORE) && link.canonicalize().is_ok_and(|path| path == binary)
    })
}

/// Returns a note if the service runs a copy in a directory off the search path.
fn path_note(target: &Target<'_>) -> Option<String> {
    let dir = target.paths.binary.parent()?;
    (!target.daemon.in_place && !is_on_path(dir)).then(|| {
        format!(
            "{} is not on your PATH. Add it to run {} by name.",
            dir.display(),
            target.daemon.name
        )
    })
}

/// Adds the steps to write the definition, register the service and start it.
///
/// With `has_stop`, the service stops right before the start.
fn push_service_steps(
    steps: &mut Vec<Step>,
    target: &Target<'_>,
    has_stop: bool,
) -> Result<(), Error> {
    let manager = target.manager;
    if let (Some(path), Some(contents)) = (&target.paths.definition, manager.definition(target)?) {
        let path = path.clone();
        steps.push(Step::WriteDefinition { path, contents });
    }
    if manager.has_register_step() {
        steps.push(Step::Register);
    }
    if manager.has_firewall_rules(target) {
        steps.push(Step::AddFirewallRules);
    }
    if has_stop {
        steps.push(Step::Stop);
    }
    steps.push(Step::Start);
    Ok(())
}

/// Returns the action of an install over a daemon in `state`.
fn install_action(state: RunState, target: &Target<'_>) -> Action {
    // Without an answer from the service manager, an earlier install shows in its definition
    // or its copy record. A binary in place may be the user's or a package's.
    let definition = target.paths.definition.as_deref();
    let has_install = definition.is_some_and(Path::exists) || target.binary_copy().is_some();
    if state.is_known_installed() || (state == RunState::Unknown && has_install) {
        Action::Update
    } else {
        Action::Install
    }
}

/// Returns the text for a step, in the terms of the target's service manager.
fn step_text(step: &Step, target: &Target<'_>) -> String {
    let manager = target.manager;
    match step {
        Step::Stop => manager.step_text(ServiceStep::Stop, target),
        Step::CopyBinary { from, to } if from == to => {
            format!(
                "Make root the owner of {}, so only root can change it",
                to.display()
            )
        }
        Step::CopyBinary { from, to } => format!("Copy {} to {}", from.display(), to.display()),
        Step::CreateDataDir { path } if manager.has_data_dir_permissions(target) => format!(
            "Create the data directory {} and let only administrators change it",
            path.display()
        ),
        Step::CreateDataDir { path } => format!("Create the data directory {}", path.display()),
        Step::WriteDefinition { path, .. } => format!(
            "Write {} to run `{}`",
            path.display(),
            target.command_text()
        ),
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
        Step::RemoveConfigDir { path } => {
            format!(
                "Remove the config directory {} and everything in it",
                path.display()
            )
        }
        Step::RemoveCacheDir { path } => {
            format!(
                "Remove the cache directory {} and everything in it",
                path.display()
            )
        }
    }
}

/// Returns the commands of a step, for the user to run by hand.
///
/// With `definition`, the step runs this command to write the service definition.
fn step_commands(
    step: &Step,
    target: &Target<'_>,
    shell: Shell,
    definition: Option<&[String]>,
) -> Vec<String> {
    let manager = target.manager;
    match step {
        Step::Stop => manager.step_commands(ServiceStep::Stop, target, shell),
        Step::CopyBinary { from, to } => shell.copy_binary(from, to),
        Step::CreateDataDir { path } => manager.create_data_dir_commands(target, path, shell),
        Step::WriteDefinition { path, contents } => match definition {
            Some([program, args @ ..]) => {
                vec![shell.command(&shell.quote(program), args.iter().map(String::as_str))]
            }
            _ => shell.write_file(path, contents),
        },
        Step::Register => manager.step_commands(ServiceStep::Register, target, shell),
        Step::AddFirewallRules => {
            manager.step_commands(ServiceStep::AddFirewallRules, target, shell)
        }
        Step::Start => manager.step_commands(ServiceStep::Start, target, shell),
        Step::Unregister => manager.step_commands(ServiceStep::Unregister, target, shell),
        Step::RemoveFirewallRules => {
            manager.step_commands(ServiceStep::RemoveFirewallRules, target, shell)
        }
        Step::RemoveDefinition { path } => manager.remove_definition_commands(target, path, shell),
        Step::RemoveBinary { path } => {
            let mut commands = shell.remove_binary(path);
            commands.push(shell.remove_file(&target.copy_record_file()));
            commands
        }
        Step::RemoveRecord { path } => vec![shell.remove_file(path)],
        Step::RemoveLog { path } => {
            let previous = platform::previous_log(path);
            std::iter::once(path.as_path())
                .chain(previous.exists().then_some(previous.as_path()))
                .map(|path| shell.remove_file(path))
                .collect()
        }
        Step::RemoveDataDir { path }
        | Step::RemoveConfigDir { path }
        | Step::RemoveCacheDir { path } => vec![shell.remove_dir_all(path)],
    }
}

/// Runs a step.
fn run_step(step: &Step, target: &Target<'_>) -> Result<(), Error> {
    let manager = target.manager;
    match step {
        Step::Stop => manager.stop(target),
        Step::CopyBinary { from, to } => {
            let is_in_place = from == to;
            // The plan copies the running binary. /proc/self/exe is that binary,
            // even if another file took its place at `from` since it started.
            let from = if cfg!(target_os = "linux") {
                Path::new("/proc/self/exe")
            } else {
                from
            };
            binary::install(from, to)?;
            // An uninstall keeps a binary the user put in place.
            if is_in_place {
                Ok(())
            } else {
                files::write_file(&target.copy_record_file(), &format!("{}\n", to.display()))
            }
        }
        Step::CreateDataDir { path } => manager.create_data_dir(target, path),
        Step::WriteDefinition { path, contents } => files::write_file(path, contents),
        Step::Register => manager.register(target),
        Step::AddFirewallRules => manager.add_firewall_rules(target),
        // A restart also replaces an old process that the plan could not stop,
        // because the manager did not report it.
        Step::Start => {
            manager.restart(target)?;
            target.check_start()
        }
        Step::Unregister => manager.unregister(target),
        Step::RemoveFirewallRules => manager.remove_firewall_rules(target),
        Step::RemoveDefinition { path } => manager.remove_definition(target, path),
        Step::RemoveBinary { path } => {
            binary::remove(path)?;
            // The directories an install made under /opt go too, if nothing else is in them.
            if *path == Paths::opt_binary(&target.daemon.name) {
                for dir in path.ancestors().skip(1).take(2) {
                    fs::remove_dir(dir).ok();
                }
            }
            files::remove_file(&target.copy_record_file())
        }
        Step::RemoveRecord { path } => files::remove_file(path),
        Step::RemoveLog { path } => {
            files::remove_file(path)?;
            files::remove_file(&platform::previous_log(path))
        }
        Step::RemoveDataDir { path }
        | Step::RemoveConfigDir { path }
        | Step::RemoveCacheDir { path } => files::remove_dir_all(path),
    }
}

/// Returns the note about the data and config an uninstall keeps, if it keeps any.
fn kept_note(data_dir: Option<&Path>, config_dir: Option<&Path>) -> Option<String> {
    let remove = "Remove the directory yourself if you do not need it.";
    let note = match (data_dir, config_dir) {
        (Some(data), Some(config)) => format!(
            "The data in {} and the config in {} are kept. Remove them yourself if you do not \
             need them.",
            data.display(),
            config.display()
        ),
        (Some(dir), None) => format!("The data in {} is kept. {remove}", dir.display()),
        (None, Some(dir)) => format!("The config in {} is kept. {remove}", dir.display()),
        (None, None) => return None,
    };
    Some(note)
}

/// Returns whether only root or administrators can replace `binary`.
///
/// A system service may then run the binary where it is. On Windows only the
/// binary at `installed` counts, because only administrators can change it.
fn is_protected(binary: &Path, installed: &Path) -> bool {
    #[cfg(unix)]
    {
        let _ = installed;
        files::check_root_only(binary).is_ok()
    }
    #[cfg(not(unix))]
    {
        binary::is_same(binary, installed)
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
/// Returns an error if standard input is not a terminal, so nobody can answer.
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
    use super::*;
    use crate::{Dirs, daemon::SCOPE_ENV};

    #[derive(Debug)]
    struct FakeManager(RunState);

    impl ServiceManager for FakeManager {
        fn definition(&self, _target: &Target<'_>) -> Result<Option<String>, Error> {
            Ok(Some("definition".into()))
        }

        fn register(&self, _target: &Target<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn unregister(&self, _target: &Target<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn step_text(&self, step: ServiceStep, _target: &Target<'_>) -> String {
            step.text()
        }

        fn step_commands(
            &self,
            step: ServiceStep,
            _target: &Target<'_>,
            _shell: Shell,
        ) -> Vec<String> {
            vec![format!("fake {step:?}")]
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

        fn private_dir(&self, _target: &Target<'_>, dir: &Path) -> Option<PathBuf> {
            Some(dir.parent()?.join("private").join(dir.file_name()?))
        }
    }

    fn setup_target<'a>(daemon: &'a Daemon, dir: &Path, state: RunState) -> Target<'a> {
        Target {
            daemon,
            scope: Scope::User,
            paths: Paths {
                binary: dir.join("bin").join("hello"),
                definition: Some(dir.join("hello.service")),
                dirs: Dirs {
                    data: dir.join("data"),
                    config: dir.join("config"),
                    cache: None,
                },
                log_file: None,
            },
            manager: Box::leak(Box::new(FakeManager(state))),
        }
    }

    #[test]
    fn install_over_a_running_service_restarts_it_last() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").version("1.2.0");
        let target = setup_target(&daemon, dir.path(), RunState::Running);
        let paths = target.paths.clone();

        let plan = Plan::install(target).unwrap();

        assert_eq!(
            plan.steps(),
            [
                Step::CopyBinary {
                    from: env::current_exe().unwrap(),
                    to: paths.binary,
                },
                Step::CreateDataDir {
                    path: paths.dirs.data.clone(),
                },
                Step::WriteDefinition {
                    path: dir.path().join("hello.service"),
                    contents: "definition".into(),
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
    fn install_names_the_version_the_service_started_with() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").version("1.3.0");
        let recording = daemon.clone().start_record(true);
        let target = setup_target(&daemon, dir.path(), RunState::Running);
        fs::create_dir(&target.paths.dirs.data).unwrap();
        fs::write(target.record_file(), "version=1.2.0\n").unwrap();

        let plain = Plan::install(target).unwrap().to_string();
        let named = Plan::install(setup_target(&recording, dir.path(), RunState::Running))
            .unwrap()
            .to_string();

        assert!(
            plain.contains("updates the user service hello to 1.3.0"),
            "{plain}"
        );
        assert!(
            named.contains("updates the user service hello from 1.2.0 to 1.3.0"),
            "{named}"
        );
    }

    #[test]
    fn install_notes_arguments_that_change() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").arg("run").start_record(true);
        let target = setup_target(&daemon, dir.path(), RunState::Stopped);
        fs::create_dir(&target.paths.dirs.data).unwrap();
        fs::write(target.record_file(), "arg=run\narg=--port\narg=2 2\n").unwrap();

        let plan = Plan::install(target).unwrap();

        let quoted = if cfg!(windows) { r#""2 2""# } else { "'2 2'" };
        let change = format!("change from `run --port {quoted}` to `run`");
        assert!(
            plan.notes().iter().any(|note| note.contains(&change)),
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
        assert!(!plan.is_manual_install());
    }

    #[test]
    fn manual_install_copies_this_binary() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let (binary, data_dir) = (target.paths.binary.clone(), target.paths.dirs.data.clone());
        let current = env::current_exe().unwrap();

        let plan = Plan::manual_install(target).unwrap();

        assert_eq!(
            plan.steps(),
            [
                Step::CopyBinary {
                    from: current,
                    to: binary.clone(),
                },
                Step::CreateDataDir { path: data_dir },
                Step::WriteDefinition {
                    path: dir.path().join("hello.service"),
                    contents: "definition".into(),
                },
                Step::Register,
                Step::Start,
            ]
        );
        assert_eq!(plan.paths().binary, binary);
        assert_eq!(plan.definition(), Some("definition"));
        assert_eq!(plan.action(), Action::Install);
        assert!(plan.is_manual_install());
    }

    #[test]
    fn manual_install_in_place_runs_this_binary_and_stops_an_installed_service() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").in_place(true);

        let plan =
            Plan::manual_install(setup_target(&daemon, dir.path(), RunState::Running)).unwrap();

        assert_eq!(plan.steps().first(), Some(&Step::Stop));
        assert!(
            !plan
                .steps()
                .iter()
                .any(|step| matches!(step, Step::CopyBinary { .. }))
        );
        assert_eq!(plan.paths().binary, env::current_exe().unwrap());
        assert_eq!(plan.action(), Action::Update);
    }

    #[test]
    fn manual_system_install_copies_a_binary_others_can_change() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        target.scope = Scope::System;
        target.paths.binary = PathBuf::from("/usr/bin/n0-daemon-test-hello");

        let plan = Plan::manual_install(target).unwrap();

        assert_eq!(
            plan.steps().first(),
            Some(&Step::CopyBinary {
                from: env::current_exe().unwrap(),
                to: PathBuf::from("/usr/bin/n0-daemon-test-hello"),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn system_install_in_place_refuses_a_binary_others_can_change() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").in_place(true);
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        target.scope = Scope::System;

        let err = Plan::manual_install(target).unwrap_err();

        assert!(matches!(err, Error::InsecureDirectory { .. }), "{err}");
    }

    #[test]
    fn script_lists_each_step_with_its_commands() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").version("1.2.0");
        let target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let data_dir = target.paths.dirs.data.to_string_lossy().into_owned();
        let quoted = Shell::new(Scope::User).quote(&data_dir);

        let script = Plan::manual_install(target).unwrap().script();

        assert!(
            script.starts_with("# This script installs hello 1.2.0 as a user service.\n"),
            "{script}"
        );
        assert!(script.contains("\n# 1. Copy "), "{script}");
        assert!(script.contains("\n# 3. Write "), "{script}");
        assert!(
            script.contains("\n# 4. Register the service\nfake Register\n"),
            "{script}"
        );
        if cfg!(unix) {
            let create = format!("# 2. Create the data directory {data_dir}\nmkdir -p {quoted}\n");
            assert!(script.contains(&create), "{script}");
            assert!(script.contains("<<'EOF'\ndefinition\nEOF\n"), "{script}");
        }
    }

    #[test]
    fn install_and_uninstall_refuse_a_definition_from_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let overriding = Daemon::new("hello").override_foreign(true);
        fs::write(dir.path().join("hello.service"), "[Service]\n").unwrap();
        let target = |daemon| setup_target(daemon, dir.path(), RunState::Stopped);

        let install = Plan::install(target(&daemon)).unwrap_err();
        let uninstall = Plan::uninstall(target(&daemon), false).unwrap_err();

        assert!(matches!(install, Error::ForeignService { .. }), "{install}");
        assert!(
            matches!(uninstall, Error::ForeignService { .. }),
            "{uninstall}"
        );
        assert!(Plan::install(target(&overriding)).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn find_link_returns_the_first_link_to_the_binary() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let (store, other, empty, profile) = (
            dir.join("store"),
            dir.join("other"),
            dir.join("empty"),
            dir.join("profile"),
        );
        for path in [&store, &other, &empty, &profile] {
            fs::create_dir(path).unwrap();
        }
        let binary = store.join("hello");
        fs::write(&binary, "").unwrap();
        fs::write(other.join("hello"), "").unwrap();
        std::os::unix::fs::symlink(&binary, profile.join("hello")).unwrap();

        let dirs = [empty.clone(), other.clone(), profile.clone()];

        assert_eq!(find_link(&binary, dirs), Some(profile.join("hello")));
        assert_eq!(find_link(&binary, [empty, other]), None);
    }

    /// A service manager with a package's unit of the daemon, run from `binary`.
    #[derive(Debug)]
    struct FakePackage {
        unit: PathBuf,
        binary: Option<PathBuf>,
        matches: bool,
        is_unused: bool,
    }

    impl ServiceManager for FakePackage {
        fn definition(&self, target: &Target<'_>) -> Result<Option<String>, Error> {
            FakeManager(RunState::Stopped).definition(target)
        }

        fn package_definition(&self, _target: &Target<'_>) -> Option<PackageDefinition> {
            Some(PackageDefinition {
                path: self.unit.clone(),
                binary: self.binary.clone(),
            })
        }

        fn matches_package(&self, _target: &Target<'_>, _package: &PackageDefinition) -> bool {
            self.matches
        }

        fn register(&self, _target: &Target<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn unregister(&self, _target: &Target<'_>) -> Result<(), Error> {
            Ok(())
        }

        fn step_text(&self, step: ServiceStep, _target: &Target<'_>) -> String {
            step.text()
        }

        fn step_commands(&self, step: ServiceStep, _: &Target<'_>, _: Shell) -> Vec<String> {
            vec![format!("fake {step:?}")]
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
            Observation {
                binary: self.binary.clone(),
                definition: Some(self.unit.clone()),
                is_unused_package_unit: self.is_unused,
                ..RunState::Stopped.into()
            }
        }
    }

    fn setup_package_target<'a>(daemon: &'a Daemon, dir: &Path, binary: PathBuf) -> Target<'a> {
        setup_package_manager(daemon, dir, Some(binary), true)
    }

    fn setup_package_manager<'a>(
        daemon: &'a Daemon,
        dir: &Path,
        binary: Option<PathBuf>,
        matches: bool,
    ) -> Target<'a> {
        let unit = dir.join("usr-lib").join("hello.service");
        let manager = Box::leak(Box::new(FakePackage {
            unit,
            binary,
            matches,
            is_unused: false,
        }));
        Target {
            manager,
            ..setup_target(daemon, dir, RunState::Stopped)
        }
    }

    #[test]
    fn uninstall_of_an_unused_package_unit_says_not_installed_from_any_binary() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let manager = Box::leak(Box::new(FakePackage {
            unit: dir.path().join("usr-lib").join("hello.service"),
            binary: Some(dir.path().join("other")),
            matches: true,
            is_unused: true,
        }));
        let target = Target {
            manager,
            ..setup_target(&daemon, dir.path(), RunState::Stopped)
        };

        let err = Plan::uninstall(target.clone(), false).unwrap_err();
        let state = manager.state(&target);

        assert!(matches!(err, Error::NotInstalled { .. }), "{err}");
        assert_eq!(state, RunState::Stopped);
    }

    #[test]
    fn the_package_binary_refuses_a_unit_with_other_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").arg("--port=2222");
        let current = Some(env::current_exe().unwrap());
        let target = setup_package_manager(&daemon, dir.path(), current, false);

        let err = Plan::install(target).unwrap_err();

        assert!(matches!(err, Error::PackageService { hint, .. } if hint == PACKAGE_CHANGE_HINT));
    }

    #[test]
    fn an_unknown_package_binary_counts_only_for_a_packaged_build() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_package_manager(&daemon, dir.path(), None, true);

        let install = Plan::install(target);

        assert_eq!(install.is_ok(), IS_PACKAGED);
    }

    #[test]
    fn the_plan_of_a_package_service_names_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let current = env::current_exe().unwrap();
        let target = setup_package_target(&daemon, dir.path(), current.clone());

        let install = Plan::install(target.clone()).unwrap();
        let uninstall = Plan::uninstall(target, false).unwrap();

        for plan in [install, uninstall] {
            assert_eq!(plan.paths().binary, current);
            let unit = dir.path().join("usr-lib").join("hello.service");
            assert_eq!(plan.paths().definition.as_deref(), Some(unit.as_path()));
        }
    }

    #[test]
    fn override_from_the_package_binary_writes_an_own_definition() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").override_foreign(true);
        let target = setup_package_target(&daemon, dir.path(), env::current_exe().unwrap());

        let install = Plan::install(target).unwrap();

        let wrote = |step: &Step| matches!(step, Step::WriteDefinition { .. });
        assert!(install.steps().iter().any(wrote), "{:?}", install.steps());
    }

    #[test]
    fn install_with_an_own_definition_and_a_package_unit_updates_the_own_one() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_package_target(&daemon, dir.path(), dir.path().join("other"));
        fs::write(dir.path().join("hello.service"), SCOPE_ENV).unwrap();

        let install = Plan::install(target).unwrap();

        let wrote = |step: &Step| matches!(step, Step::WriteDefinition { .. });
        assert!(install.steps().iter().any(wrote), "{:?}", install.steps());
    }

    #[cfg(all(target_os = "linux", feature = "clap"))]
    #[test]
    fn the_definition_of_a_package_service_runs_its_binary() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").arg("run");
        let binary = env::current_exe().unwrap();
        let target = setup_package_target(&daemon, dir.path(), binary.clone());

        let definition = Plan::manual_install(target).unwrap().service_definition();

        let unit = definition.unwrap().unwrap();
        let exec = format!("ExecStart={} run\n", binary.display());
        assert!(unit.contains(&exec), "{unit}");
    }

    #[test]
    fn the_package_binary_enables_and_disables_the_package_unit() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_package_target(&daemon, dir.path(), env::current_exe().unwrap());

        let install = Plan::install(target.clone()).unwrap();
        let manual = Plan::manual_install(target.clone()).unwrap();
        let uninstall = Plan::uninstall(target, false).unwrap();

        assert_eq!(install.steps(), [Step::Register, Step::Start]);
        assert_eq!(manual.steps(), [Step::Register, Step::Start]);
        assert!(manual.is_manual_install());
        assert!(
            install.notes()[0].contains("usr-lib"),
            "{:?}",
            install.notes()
        );
        assert_eq!(uninstall.steps(), [Step::Stop, Step::Unregister]);
        assert!(
            uninstall.notes()[0].contains("stay"),
            "{:?}",
            uninstall.notes()
        );
    }

    #[test]
    fn another_binary_leaves_the_package_unit_alone() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let overriding = Daemon::new("hello").override_foreign(true);
        let other = dir.path().join("other");
        let target = setup_package_target(&daemon, dir.path(), other.clone());
        let override_target = setup_package_target(&overriding, dir.path(), other);

        let install = Plan::install(target.clone()).unwrap_err();
        let uninstall = Plan::uninstall(target, false).unwrap_err();
        let replaced = Plan::install(override_target).unwrap();

        assert!(matches!(install, Error::PackageService { .. }), "{install}");
        assert!(
            matches!(uninstall, Error::PackageService { .. }),
            "{uninstall}"
        );
        let wrote = |step: &Step| matches!(step, Step::WriteDefinition { .. });
        assert!(replaced.steps().iter().any(wrote), "{:?}", replaced.steps());
    }

    #[test]
    fn an_own_definition_hides_the_package_unit() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_package_target(&daemon, dir.path(), dir.path().join("other"));
        fs::write(dir.path().join("hello.service"), SCOPE_ENV).unwrap();

        let uninstall = Plan::uninstall(target, false).unwrap();

        let path = dir.path().join("hello.service");
        assert!(uninstall.steps().contains(&Step::RemoveDefinition { path }));
    }

    #[test]
    fn install_and_uninstall_take_over_a_definition_with_the_legacy_marker() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").legacy_marker("--port");
        fs::write(
            dir.path().join("hello.service"),
            "ExecStart=/x run --port 1\n",
        )
        .unwrap();
        let target = || setup_target(&daemon, dir.path(), RunState::Stopped);

        assert!(Plan::install(target()).is_ok());
        assert!(Plan::uninstall(target(), false).is_ok());
    }

    #[test]
    fn uninstall_keeps_a_registration_it_cannot_see_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let definition = dir.path().join("hello.service");
        fs::write(&definition, "N0_DAEMON_SCOPE=user").unwrap();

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
        target.paths.log_file = Some(log.clone());
        fs::create_dir(&target.paths.dirs.data).unwrap();
        fs::create_dir(&target.paths.dirs.config).unwrap();
        fs::write(&log, "line\n").unwrap();
        let data_dir = target.paths.dirs.data.clone();
        let config_dir = target.paths.dirs.config.clone();

        let plan = Plan::uninstall(target, true).unwrap();
        plan.apply_with(|_, _| {}).unwrap();

        assert_eq!(
            plan.steps(),
            [
                Step::RemoveLog { path: log.clone() },
                Step::RemoveDataDir {
                    path: data_dir.clone()
                },
                Step::RemoveConfigDir {
                    path: config_dir.clone()
                },
            ]
        );
        assert!(!log.exists());
        assert!(!data_dir.exists());
        assert!(!config_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn purge_removes_the_private_directories_of_a_temporary_user() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let (data, cache) = (dir.path().join("data"), dir.path().join("cache"));
        let private = dir.path().join("private");
        target.paths.dirs.cache = Some(cache.clone());
        for name in ["data", "cache"] {
            fs::create_dir_all(private.join(name)).unwrap();
            fs::write(private.join(name).join("file"), "x").unwrap();
            std::os::unix::fs::symlink(private.join(name), dir.path().join(name)).unwrap();
        }

        let plan = Plan::uninstall(target, true).unwrap();
        plan.apply_with(|_, _| {}).unwrap();

        assert_eq!(
            plan.steps(),
            [
                Step::RemoveCacheDir {
                    path: cache.clone()
                },
                Step::RemoveCacheDir {
                    path: private.join("cache")
                },
                Step::RemoveDataDir { path: data.clone() },
                Step::RemoveDataDir {
                    path: private.join("data")
                },
            ]
        );
        assert_eq!(fs::read_dir(&private).unwrap().count(), 0);
        assert!(data.symlink_metadata().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_without_rights_to_the_data_does_not_say_the_binary_stays() {
        use std::os::unix::fs::PermissionsExt;

        if rustix::process::geteuid().is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::Stopped);
        let (binary, data) = (target.paths.binary.clone(), target.paths.dirs.data.clone());
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "").unwrap();
        fs::create_dir(&data).unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o000)).unwrap();

        let plan = Plan::uninstall(target, false);
        fs::set_permissions(&data, fs::Permissions::from_mode(0o755)).unwrap();

        let notes = plan.unwrap().notes().join("\n");
        assert!(notes.contains("Without root rights"), "{notes}");
        assert!(!notes.contains("stays"), "{notes}");
    }

    #[test]
    fn install_counts_only_a_definition_or_copy_record_as_an_earlier_install() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::Unknown);
        let binary = target.paths.binary.clone();
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::create_dir(&target.paths.dirs.data).unwrap();
        fs::write(&binary, "").unwrap();

        let in_place = install_action(RunState::Unknown, &target);
        fs::write(target.copy_record_file(), format!("{}\n", binary.display())).unwrap();
        let copied = install_action(RunState::Unknown, &target);
        fs::remove_file(target.copy_record_file()).unwrap();
        fs::write(target.paths.definition.as_ref().unwrap(), "").unwrap();
        let defined = install_action(RunState::Unknown, &target);

        assert_eq!(in_place, Action::Install);
        assert_eq!(copied, Action::Update);
        assert_eq!(defined, Action::Update);
        assert_eq!(install_action(RunState::Running, &target), Action::Update);
        assert_eq!(
            install_action(RunState::NotInstalled, &target),
            Action::Install
        );
    }

    #[test]
    fn uninstall_removes_the_cache_and_keeps_the_data() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let cache_dir = dir.path().join("cache");
        target.paths.dirs.cache = Some(cache_dir.clone());
        fs::create_dir(&target.paths.dirs.data).unwrap();
        fs::create_dir(&cache_dir).unwrap();
        let data_dir = target.paths.dirs.data.clone();

        let plan = Plan::uninstall(target, false).unwrap();
        plan.apply_with(|_, _| {}).unwrap();

        assert_eq!(
            plan.steps(),
            [Step::RemoveCacheDir {
                path: cache_dir.clone()
            }]
        );
        assert!(!cache_dir.exists());
        assert!(data_dir.exists());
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

    #[test]
    fn uninstall_keeps_a_binary_from_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::Stopped);
        let binary = target.paths.binary.clone();
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "binary").unwrap();

        let plan = Plan::uninstall(target, false).unwrap();

        assert_eq!(plan.steps(), [Step::Stop, Step::Unregister]);
        assert!(plan.notes()[0].contains("stays, because no install copied it there"));
    }

    #[test]
    fn uninstall_removes_the_binary_its_copy_record_names() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let (binary, record) = (dir.path().join("opt/hello"), target.copy_record_file());
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "binary").unwrap();
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(&record, format!("{}\n", binary.display())).unwrap();

        let plan = Plan::uninstall(target, false).unwrap();
        plan.apply_with(|_, _| {}).unwrap();

        assert_eq!(
            plan.steps(),
            [Step::RemoveBinary {
                path: binary.clone()
            }]
        );
        assert!(!binary.exists());
        assert!(!record.exists());
    }

    #[cfg(unix)]
    #[test]
    fn system_install_falls_back_if_others_can_change_the_usual_directory() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        target.scope = Scope::System;
        let fallback = Path::new("/usr/bin/n0-daemon-test-hello");

        assert_eq!(install_path(&target, fallback).unwrap(), fallback);
    }

    #[cfg(unix)]
    #[test]
    fn system_update_keeps_the_place_of_the_earlier_copy() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("n0-daemon-test-hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::Stopped);
        target.scope = Scope::System;
        target.paths.binary = PathBuf::from("/usr/local/bin/n0-daemon-test-hello");
        let copy = Path::new("/usr/bin/n0-daemon-test-hello");
        fs::create_dir_all(&target.paths.dirs.data).unwrap();
        fs::write(target.copy_record_file(), format!("{}\n", copy.display())).unwrap();

        let fallback = Path::new("/nonexistent-fallback/n0-daemon-test-hello");
        assert_eq!(install_path(&target, fallback).unwrap(), copy);
    }

    #[test]
    fn binary_copy_skips_a_record_of_another_program() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::Stopped);
        fs::create_dir_all(&target.paths.dirs.data).unwrap();
        fs::write(target.copy_record_file(), "/usr/bin/sudo\n").unwrap();

        assert_eq!(target.binary_copy(), None);
    }

    #[test]
    #[cfg(unix)]
    fn copy_over_a_binary_in_place_writes_no_copy_record() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let binary = target.paths.binary.clone();
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "binary").unwrap();

        let step = Step::CopyBinary {
            from: binary.clone(),
            to: binary.clone(),
        };
        run_step(&step, &target).unwrap();

        assert!(binary.exists());
        assert!(!target.copy_record_file().exists());
    }

    #[test]
    fn start_step_fails_when_the_service_exits_right_away() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::Failed);

        let result = run_step(&Step::Start, &target);

        assert!(matches!(result, Err(Error::EarlyExit { .. })));
    }
}
