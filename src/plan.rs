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
    daemon::{IS_PACKAGED, Target},
    files,
    manager::{PackageDefinition, ServiceManager, ServiceStep},
    platform, privilege,
    record::Record,
    script::{self, Shell},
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
    /// Copies the binary into place, or with the same `from` and `to` gives it to root.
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
    /// Removes a record n0-daemon keeps in the data directory, such as the start record.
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

/// The steps installing or removing a daemon, listed by `Display` for the user to confirm.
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
    /// Returns the plan to install this binary as the target's daemon, by hand if `is_manual`.
    pub(crate) fn install(mut target: Target<'_>, is_manual: bool) -> Result<Self, Error> {
        let (daemon, manager) = (target.daemon, target.manager);
        check_install(&target)?;
        if let Some(plan) = Self::enable_package(&target, is_manual)? {
            return Ok(plan);
        }
        let (binary, source) = service_binary(&target)?;
        let moved = fallback_note(&target, &binary);
        target.paths.binary.clone_from(&binary);
        let observation = manager.observe(&target);
        let state = observation.install_state();
        let mut steps = Vec::new();
        if is_manual && manager.has_stop_before_update() && state.is_known_installed() {
            steps.push(Step::Stop);
        }
        // The data directory gets its access rules before the copy writes its record there.
        let needs_data_dir = is_manual || !target.paths.dirs.data.is_dir();
        if manager.has_data_dir_permissions(&target)
            || (!manager.creates_data_dir(&target) && needs_data_dir)
        {
            steps.push(Step::CreateDataDir {
                path: target.paths.dirs.data.clone(),
            });
        }
        if let Some(from) = source {
            steps.push(Step::CopyBinary { from, to: binary });
        }
        // The service runs until the restart, because the plan's session may run through it.
        let has_stop = !is_manual && manager.has_stop_before_start() && state.is_known_installed();
        push_service_steps(&mut steps, &target, has_stop)?;

        let mut notes = manager.install_notes(&target);
        // Without a start record, the arguments come from the service manager.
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
        let mut plan = Self::new(target, action, steps, notes)?;
        plan.is_manual_install = is_manual;
        Ok(plan)
    }

    /// Returns the plan to remove the target's daemon, and with `purge` its data, config and log.
    pub(crate) fn uninstall(mut target: Target<'_>, purge: bool) -> Result<Self, Error> {
        let (daemon, manager) = (target.daemon, target.manager);
        check_own(&target, MANAGE_HINT)?;
        let observation = manager.observe(&target);
        let state = observation.install_state();
        let definition = target.paths.definition.clone().filter(|p| p.exists());
        let copy = target.binary_copy().map(Path::to_path_buf);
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
        let log = (target.paths.log_file.clone())
            .filter(|log| !log.starts_with(&dirs.data))
            .filter(|log| log.exists() || platform::previous_log(log).exists());
        let has_data = data_dir.is_some() || private_data_dir.is_some() || config_dir.is_some();
        let has_files = cache_dir.is_some()
            || private_cache_dir.is_some()
            || (purge && (has_data || log.is_some()));
        // This check comes before the package check, so that every binary reports NotInstalled.
        let has_nothing = definition.is_none() && binary.is_none() && !has_files;
        if has_nothing && state == RunState::NotInstalled {
            return Err(e!(Error::NotInstalled {
                name: daemon.name.clone(),
                scope: target.scope
            }));
        }
        // Without files on disk or an answer from the service manager, the plan fails,
        // because a stop fails on a missing service.
        if has_nothing && state == RunState::Unknown {
            let hint = format!(
                "the service manager did not answer, and no files of {} are here. Check that the \
                 service manager runs, then run the command again",
                daemon.name
            );
            return Err(e!(Error::ManagerUnavailable { hint }));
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
                "{} stays, because no install recorded a copy there. Remove it yourself if a \
                 manual install copied it.",
                runs.display()
            ));
        }
        // Without an answer from the service manager, the stop must succeed before any file
        // is removed.
        if state != RunState::NotInstalled {
            steps.push(Step::Stop);
            if manager.has_register_step() {
                steps.push(Step::Unregister);
            }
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
        if purge {
            steps.extend(log.map(|path| Step::RemoveLog { path }));
            steps.extend(data_dir.map(|path| Step::RemoveDataDir { path }));
            steps.extend(private_data_dir.map(|path| Step::RemoveDataDir { path }));
            steps.extend(config_dir.map(|path| Step::RemoveConfigDir { path }));
        } else {
            let records = [target.record_file(), target.copy_record_file()];
            let records = records.into_iter().filter(|path| path.exists());
            steps.extend(records.map(|path| Step::RemoveRecord { path }));
            notes.extend(kept_note(data_dir.as_deref(), config_dir.as_deref()));
        }
        // The plan names the package's files, for an app's hooks to read.
        if let Some(package) = package {
            target.paths.binary = runs;
            target.paths.definition = Some(package.path);
        }
        Self::new(target, Action::Uninstall, steps, notes)
    }

    fn new(
        target: Target<'_>,
        action: Action,
        steps: Vec<Step>,
        notes: Vec<String>,
    ) -> Result<Self, Error> {
        // Definitions and scripts take their paths from the plan, so the plan checks them.
        target.paths.check()?;
        let plan = Self {
            daemon: target.daemon.clone(),
            scope: target.scope,
            action,
            installed: target.record(),
            paths: target.paths,
            manager: target.manager,
            steps,
            notes,
            is_manual_install: false,
        };
        Ok(plan)
    }

    /// Returns the plan to enable a package's service of the daemon, or `None` without one.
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
        let mut plan = Self::new(target, action, steps, notes)?;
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
    /// Returns [`Error::NotPrivileged`], with the command to run again, if the
    /// rights are missing.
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
    #[cfg(feature = "clap")]
    pub(crate) fn service_definition(&self) -> Result<Option<String>, Error> {
        match self.definition() {
            Some(definition) => Ok(Some(definition.to_string())),
            None => self.daemon.definition(self.scope, &self.paths.binary),
        }
    }

    /// Returns the steps as commands for the user to run by hand, in sh or PowerShell.
    #[must_use]
    pub fn script(&self) -> String {
        self.script_with(None)
    }

    /// Returns the script, and writes the definition with the command `definition` if given.
    pub(crate) fn script_with(&self, definition: Option<&[String]>) -> String {
        let shell = Shell::new(self.scope);
        let target = self.target();
        let mut lines = vec![
            Shell::comment(&format!("This script {}.", self.summary())),
            Shell::comment("Nothing has run yet. Read the commands, then run them yourself."),
        ];
        if let Some(text) = shell.where_to_run(self.scope) {
            lines.push(Shell::comment(text));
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
            lines.push(Shell::comment(&format!("{}. {text}", number + 1)));
            lines.extend(commands);
        }
        for note in &self.notes {
            lines.push(String::new());
            lines.push(Shell::comment(&format!("Note: {note}")));
        }
        lines.push(String::new());
        lines.join("\n")
    }

    /// Runs the steps in order, and stops at the first that fails.
    ///
    /// # Errors
    ///
    /// If the process lacks the rights the scope needs, or a step fails.
    pub fn apply(&self) -> Result<(), Error> {
        self.apply_with(|_, _| {})
    }

    /// Runs the steps like [`Plan::apply`], and calls `before_step` with each one's index and text.
    ///
    /// # Errors
    ///
    /// If the process lacks the rights the scope needs, or a step fails.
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
fn is_package_binary(observation: &Observation, package: &PackageDefinition) -> bool {
    let current = platform::current_exe().ok();
    match observation.binary.as_deref().or(package.binary.as_deref()) {
        Some(binary) => current.is_some_and(|current| binary::is_same(&current, binary)),
        None => IS_PACKAGED,
    }
}

/// Returns the binary the target's service runs, and the binary to copy there first.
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
    let installed = install_path(target)?;
    // An installed binary a user other than root can change gets a copy step, and
    // the step gives the binary to root. On Windows, only administrators can change
    // Program Files.
    let is_same = binary::is_same(&current, &installed);
    #[cfg(unix)]
    let is_installed = is_same && (!is_system || files::check_root_only(&current).is_ok());
    #[cfg(not(unix))]
    let is_installed = is_same;
    let from = if is_same { installed.clone() } else { current };
    Ok((installed, (!is_installed).then_some(from)))
}

/// Returns where the binary's copy goes: the fallback if others can change the usual place.
#[cfg_attr(
    not(unix),
    allow(clippy::unnecessary_wraps, reason = "only Unix checks the directory")
)]
fn install_path(target: &Target<'_>) -> Result<PathBuf, Error> {
    let (usual, copy) = (&target.paths.binary, target.binary_copy());
    #[cfg(unix)]
    if target.scope == Scope::System {
        let is_safe = |path: &Path| {
            path.parent()
                .is_none_or(|dir| files::check_root_only(dir).is_ok())
        };
        if let Some(copy) = copy.filter(|path| is_safe(path)) {
            return Ok(copy.to_path_buf());
        }
        let dir = usual.parent().unwrap_or(Path::new("/"));
        return match (files::check_root_only(dir), &target.paths.fallback_binary) {
            (Ok(()), _) => Ok(usual.clone()),
            (Err(_), Some(fallback)) if is_safe(fallback) => Ok(fallback.clone()),
            (Err(err), _) => Err(err),
        };
    }
    Ok(copy.unwrap_or(usual).to_path_buf())
}

/// Returns a note if a system service runs its copy from the fallback directory.
fn fallback_note(target: &Target<'_>, binary: &Path) -> Option<String> {
    let dir = target.paths.binary.parent()?;
    let is_fallback = target.paths.fallback_binary.as_deref() == Some(binary);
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

/// Returns the commands of a step, with `definition` as the command writing the definition.
fn step_commands(
    step: &Step,
    target: &Target<'_>,
    shell: Shell,
    definition: Option<&[String]>,
) -> Vec<String> {
    let manager = target.manager;
    match step {
        Step::Stop => manager.step_commands(ServiceStep::Stop, target, shell),
        // The service can write its data directory, so a manual copy writes no record there.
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
        Step::RemoveBinary { path } => shell.remove_binary(path),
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
            // The directories an install made for the fallback go too, if nothing else is in them.
            if target.paths.fallback_binary.as_ref() == Some(path) {
                for dir in path.ancestors().skip(1).take(2) {
                    fs::remove_dir(dir).ok();
                }
            }
            Ok(())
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

/// Returns the arguments quoted for the user to read.
fn args_text(args: &[String]) -> String {
    if args.is_empty() {
        return "no arguments".into();
    }
    format!("`{}`", script::command_line(args))
}

/// Returns whether `dir` is one of the directories in `PATH`.
fn is_on_path(dir: &Path) -> bool {
    env::var_os("PATH").is_some_and(|paths| env::split_paths(&paths).any(|p| p == dir))
}

/// Asks a yes or no question on the terminal, and returns whether the answer was yes.
///
/// # Errors
///
/// Returns [`Error::NoTerminal`] if standard input is not a terminal.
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
    struct FakeManager {
        state: RunState,
        package: Option<PackageDefinition>,
        matches: bool,
        is_unused: bool,
    }

    impl FakeManager {
        fn new(state: RunState) -> Self {
            Self {
                state,
                package: None,
                matches: true,
                is_unused: false,
            }
        }

        fn with_package(dir: &Path, binary: Option<PathBuf>) -> Self {
            let path = dir.join("usr-lib").join("hello.service");
            Self {
                package: Some(PackageDefinition { path, binary }),
                ..Self::new(RunState::Stopped)
            }
        }
    }

    impl ServiceManager for FakeManager {
        fn definition(&self, _target: &Target<'_>) -> Result<Option<String>, Error> {
            Ok(Some("definition".into()))
        }

        fn package_definition(&self, _target: &Target<'_>) -> Option<PackageDefinition> {
            self.package.clone()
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
            match &self.package {
                Some(package) => Observation {
                    binary: package.binary.clone(),
                    definition: Some(package.path.clone()),
                    is_unused_package_unit: self.is_unused,
                    ..self.state.into()
                },
                None => self.state.into(),
            }
        }

        fn private_dir(&self, _target: &Target<'_>, dir: &Path) -> Option<PathBuf> {
            Some(dir.parent()?.join("private").join(dir.file_name()?))
        }
    }

    fn setup_target<'a>(daemon: &'a Daemon, dir: &Path, state: RunState) -> Target<'a> {
        setup_target_with(daemon, dir, FakeManager::new(state))
    }

    fn setup_package_target<'a>(daemon: &'a Daemon, dir: &Path, binary: PathBuf) -> Target<'a> {
        setup_target_with(daemon, dir, FakeManager::with_package(dir, Some(binary)))
    }

    fn setup_target_with<'a>(daemon: &'a Daemon, dir: &Path, manager: FakeManager) -> Target<'a> {
        Target {
            daemon,
            scope: Scope::User,
            paths: Paths {
                binary: dir.join("bin").join("hello"),
                fallback_binary: None,
                definition: Some(dir.join("hello.service")),
                dirs: Dirs {
                    data: dir.join("data"),
                    config: dir.join("config"),
                    cache: None,
                },
                log_file: None,
            },
            manager: Box::leak(Box::new(manager)),
        }
    }

    #[test]
    fn install_over_a_running_service_restarts_it_last() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").version("1.2.0").in_place(false);
        let target = setup_target(&daemon, dir.path(), RunState::Running);
        let paths = target.paths.clone();

        let plan = Plan::install(target, false).unwrap();

        assert_eq!(
            plan.steps(),
            [
                Step::CreateDataDir {
                    path: paths.dirs.data.clone(),
                },
                Step::CopyBinary {
                    from: env::current_exe().unwrap(),
                    to: paths.binary,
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

        let plain = Plan::install(target, false).unwrap().to_string();
        let named = Plan::install(
            setup_target(&recording, dir.path(), RunState::Running),
            false,
        )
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

        let plans =
            [true, false].map(|is_manual| Plan::install(target.clone(), is_manual).unwrap());

        let quoted = if cfg!(windows) { r#""2 2""# } else { "'2 2'" };
        let change = format!("change from `run --port {quoted}` to `run`");
        for plan in plans {
            let notes = plan.notes();
            assert!(notes.iter().any(|note| note.contains(&change)), "{notes:?}");
        }
    }

    #[test]
    fn install_does_not_stop_a_service_the_manager_cannot_see() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");

        let plan =
            Plan::install(setup_target(&daemon, dir.path(), RunState::Unknown), false).unwrap();

        assert!(!plan.steps().contains(&Step::Stop));
        assert!(!plan.is_manual_install());
    }

    #[test]
    fn manual_install_copies_this_binary() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").in_place(false);
        let target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let (binary, data_dir) = (target.paths.binary.clone(), target.paths.dirs.data.clone());
        let current = env::current_exe().unwrap();

        let plan = Plan::install(target, true).unwrap();

        assert_eq!(
            plan.steps(),
            [
                Step::CreateDataDir { path: data_dir },
                Step::CopyBinary {
                    from: current,
                    to: binary.clone(),
                },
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
            Plan::install(setup_target(&daemon, dir.path(), RunState::Running), true).unwrap();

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
        let daemon = Daemon::new("hello").in_place(false);
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        target.scope = Scope::System;
        target.paths.binary = PathBuf::from("/usr/bin/n0-daemon-test-hello");

        let plan = Plan::install(target, true).unwrap();

        assert!(plan.steps().contains(&Step::CopyBinary {
            from: env::current_exe().unwrap(),
            to: PathBuf::from("/usr/bin/n0-daemon-test-hello"),
        }));
    }

    #[cfg(unix)]
    #[test]
    fn manual_system_install_makes_the_fallback_directory_only_root_can_change() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").in_place(false);
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        target.scope = Scope::System;
        target.paths.fallback_binary = Some("/nonexistent-n0-daemon-test/bin/hello".into());

        let script = Plan::install(target, true).unwrap().script();

        let make_dir =
            "install -d -m 0755 /nonexistent-n0-daemon-test /nonexistent-n0-daemon-test/bin\n";
        assert!(script.contains(make_dir), "{script}");
    }

    #[cfg(unix)]
    #[test]
    fn system_install_in_place_refuses_a_binary_others_can_change() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").in_place(true);
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        target.scope = Scope::System;

        let err = Plan::install(target, true).unwrap_err();

        assert!(matches!(err, Error::InsecureDirectory { .. }), "{err}");
    }

    #[test]
    fn script_lists_each_step_with_its_commands() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").version("1.2.0").in_place(false);
        let target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let data_dir = target.paths.dirs.data.to_string_lossy().into_owned();
        let quoted = Shell::new(Scope::User).quote(&data_dir);

        let script = Plan::install(target, true).unwrap().script();

        assert!(
            script.starts_with("# This script installs hello 1.2.0 as a user service.\n"),
            "{script}"
        );
        assert!(script.contains("\n# 2. Copy "), "{script}");
        assert!(script.contains("\n# 3. Write "), "{script}");
        assert!(
            script.contains("\n# 4. Register the service\nfake Register\n"),
            "{script}"
        );
        if cfg!(unix) {
            let create = format!("# 1. Create the data directory {data_dir}\nmkdir -p {quoted}\n");
            assert!(script.contains(&create), "{script}");
            assert!(!script.contains("hello.copied"), "{script}");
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

        let install = Plan::install(target(&daemon), false).unwrap_err();
        let uninstall = Plan::uninstall(target(&daemon), false).unwrap_err();

        assert!(matches!(install, Error::ForeignService { .. }), "{install}");
        assert!(
            matches!(uninstall, Error::ForeignService { .. }),
            "{uninstall}"
        );
        assert!(Plan::install(target(&overriding), false).is_ok());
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

    #[test]
    fn uninstall_of_an_unused_package_unit_says_not_installed_from_any_binary() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let manager = FakeManager {
            is_unused: true,
            ..FakeManager::with_package(dir.path(), Some(dir.path().join("other")))
        };
        let target = setup_target_with(&daemon, dir.path(), manager);

        let err = Plan::uninstall(target.clone(), false).unwrap_err();
        let state = target.manager.state(&target);

        assert!(matches!(err, Error::NotInstalled { .. }), "{err}");
        assert_eq!(state, RunState::Stopped);
    }

    #[test]
    fn the_package_binary_refuses_a_unit_with_other_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello").arg("--port=2222");
        let manager = FakeManager {
            matches: false,
            ..FakeManager::with_package(dir.path(), Some(env::current_exe().unwrap()))
        };
        let target = setup_target_with(&daemon, dir.path(), manager);

        let err = Plan::install(target, false).unwrap_err();

        assert!(matches!(err, Error::PackageService { hint, .. } if hint == PACKAGE_CHANGE_HINT));
    }

    #[test]
    fn an_unknown_package_binary_counts_only_for_a_packaged_build() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target_with(
            &daemon,
            dir.path(),
            FakeManager::with_package(dir.path(), None),
        );

        let install = Plan::install(target, false);

        assert_eq!(install.is_ok(), IS_PACKAGED);
    }

    #[test]
    fn the_plan_of_a_package_service_names_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let current = env::current_exe().unwrap();
        let target = setup_package_target(&daemon, dir.path(), current.clone());

        let install = Plan::install(target.clone(), false).unwrap();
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

        let install = Plan::install(target, false).unwrap();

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

        let definition = Plan::install(target, true).unwrap().service_definition();

        let unit = definition.unwrap().unwrap();
        let exec = format!("ExecStart={} run\n", binary.display());
        assert!(unit.contains(&exec), "{unit}");
    }

    #[test]
    fn the_package_binary_enables_and_disables_the_package_unit() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_package_target(&daemon, dir.path(), env::current_exe().unwrap());

        let install = Plan::install(target.clone(), false).unwrap();
        let manual = Plan::install(target.clone(), true).unwrap();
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

        let install = Plan::install(target.clone(), false).unwrap_err();
        let uninstall = Plan::uninstall(target, false).unwrap_err();
        let replaced = Plan::install(override_target, false).unwrap();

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

        let install = Plan::install(target.clone(), false).unwrap();
        let uninstall = Plan::uninstall(target, false).unwrap();

        let wrote = |step: &Step| matches!(step, Step::WriteDefinition { .. });
        assert!(install.steps().iter().any(wrote), "{:?}", install.steps());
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

        assert!(Plan::install(target(), false).is_ok());
        assert!(Plan::uninstall(target(), false).is_ok());
    }

    #[test]
    fn uninstall_stops_a_service_the_manager_cannot_see_before_it_removes_files() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let definition = dir.path().join("hello.service");
        let target = || setup_target(&daemon, dir.path(), RunState::Unknown);

        let nothing = Plan::uninstall(target(), false).unwrap_err();
        fs::write(&definition, "N0_DAEMON_SCOPE=user").unwrap();
        let plan = Plan::uninstall(target(), false).unwrap();

        assert!(
            matches!(nothing, Error::ManagerUnavailable { .. }),
            "{nothing}"
        );
        let remove = Step::RemoveDefinition { path: definition };
        assert_eq!(plan.steps(), [Step::Stop, Step::Unregister, remove]);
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
        let mut over_the_data = target.clone();
        over_the_data.paths.dirs.cache = Some(dir.path().to_path_buf());

        let refused = Plan::uninstall(over_the_data, false).unwrap_err();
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
        assert!(
            matches!(refused, Error::InsecureDirectory { .. }),
            "{refused}"
        );
    }

    #[test]
    fn a_lone_log_counts_as_installed_only_for_a_purge() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let log = dir.path().join("hello.log");
        target.paths.log_file = Some(log.clone());
        fs::write(&log, "line\n").unwrap();

        let uninstall = Plan::uninstall(target.clone(), false);
        let purge = Plan::uninstall(target, true).unwrap();

        assert!(matches!(uninstall, Err(Error::NotInstalled { .. })));
        assert_eq!(purge.steps(), [Step::RemoveLog { path: log }]);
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
        assert!(plan.notes()[0].contains("stays, because no install recorded a copy there"));
    }

    #[test]
    fn uninstall_removes_the_binary_its_copy_record_names() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        let (binary, record) = (dir.path().join("opt/hello"), target.copy_record_file());
        target.paths.fallback_binary = Some(binary.clone());
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, "binary").unwrap();
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(&record, format!("{}\n", binary.display())).unwrap();

        let plan = Plan::uninstall(target, false).unwrap();
        plan.apply_with(|_, _| {}).unwrap();

        assert!(!binary.exists());
        assert!(!record.exists());
    }

    #[test]
    fn uninstall_removes_a_copy_record_whose_binary_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::Stopped);
        let record = target.copy_record_file();
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(&record, format!("{}\n", target.paths.binary.display())).unwrap();

        let plan = Plan::uninstall(target, false).unwrap();

        assert!(
            plan.steps()
                .ends_with(&[Step::RemoveRecord { path: record }])
        );
    }

    #[cfg(unix)]
    #[test]
    fn system_install_falls_back_if_others_can_change_the_usual_directory() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::NotInstalled);
        target.scope = Scope::System;
        let fallback = PathBuf::from("/usr/bin/n0-daemon-test-hello");
        target.paths.fallback_binary = Some(fallback.clone());

        assert_eq!(install_path(&target).unwrap(), fallback);
    }

    #[cfg(unix)]
    #[test]
    fn system_update_keeps_the_place_of_the_earlier_copy() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("n0-daemon-test-hello");
        let mut target = setup_target(&daemon, dir.path(), RunState::Stopped);
        target.scope = Scope::System;
        target.paths.binary = PathBuf::from("/usr/local/bin/n0-daemon-test-hello");
        let copy = PathBuf::from("/usr/bin/n0-daemon-test-hello");
        target.paths.fallback_binary = Some(copy.clone());
        fs::create_dir_all(&target.paths.dirs.data).unwrap();
        fs::write(target.copy_record_file(), format!("{}\n", copy.display())).unwrap();

        assert_eq!(install_path(&target).unwrap(), copy);
    }

    #[test]
    fn binary_copy_skips_a_record_outside_the_places_an_install_copies_to() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = Daemon::new("hello");
        let target = setup_target(&daemon, dir.path(), RunState::Stopped);
        fs::create_dir_all(&target.paths.dirs.data).unwrap();
        let record = |path: &str| fs::write(target.copy_record_file(), path).unwrap();

        record("/etc/cron.daily/hello\n");
        let elsewhere = target.binary_copy().map(Path::to_path_buf);
        record(&format!("{}\r\n", target.paths.binary.display()));

        assert_eq!(elsewhere, None);
        assert_eq!(target.binary_copy(), Some(target.paths.binary.as_path()));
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
