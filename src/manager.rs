//! The service manager a daemon is installed into, one for each platform and scope.

use std::{
    fmt,
    path::{Path, PathBuf},
};

use crate::{
    Error, RunState, Scope, daemon::Target, files, platform, script::Shell, status::Observation,
};

/// A package's definition of the daemon's service, made by n0-daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackageDefinition {
    /// The package's definition file.
    pub(crate) path: PathBuf,
    /// The binary the definition runs, if the file names one.
    pub(crate) binary: Option<PathBuf>,
}

/// A step that only the service manager can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceStep {
    Stop,
    Register,
    Start,
    Unregister,
    AddFirewallRules,
    RemoveFirewallRules,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
impl ServiceStep {
    /// Returns the text for the step, in general terms.
    pub(crate) fn text(self) -> String {
        match self {
            ServiceStep::Stop => "Stop the service",
            ServiceStep::Register => "Register the service",
            ServiceStep::Start => "Start the service",
            ServiceStep::Unregister => "Unregister the service",
            ServiceStep::AddFirewallRules => "Add firewall rules",
            ServiceStep::RemoveFirewallRules => "Remove firewall rules",
        }
        .to_string()
    }
}

/// A service manager, such as systemd, and how a daemon is installed into it.
///
/// The methods block while they wait for the service manager.
pub(crate) trait ServiceManager: fmt::Debug {
    /// Returns the contents of the service definition file, or `None` without one.
    fn definition(&self, target: &Target<'_>) -> Result<Option<String>, Error>;

    /// Checks that the service manager runs, and that this process can reach it.
    fn check_reachable(&self, _target: &Target<'_>) -> Result<(), Error> {
        Ok(())
    }

    /// Returns whether the service manager runs on this machine at all.
    ///
    /// It may run while this process cannot reach it, as after `su` for a user service.
    #[cfg(feature = "clap")]
    fn is_present(&self) -> bool {
        true
    }

    /// Checks that this process can install the service into the manager, or remove it.
    fn check_installable(&self, target: &Target<'_>) -> Result<(), Error> {
        self.check_reachable(target)
    }

    /// Returns whether plans register and unregister the service in steps of their own.
    fn has_register_step(&self) -> bool {
        true
    }

    /// Returns whether an update stops the service right before it starts it again.
    fn has_stop_before_start(&self) -> bool {
        false
    }

    /// Returns whether a plan done by hand stops an installed service before it replaces it.
    fn has_stop_before_update(&self) -> bool {
        true
    }

    /// Returns whether only administrators and the service may change the data directory.
    ///
    /// Install plans then create the directory even if it exists, to set its permissions.
    fn has_data_dir_permissions(&self, _target: &Target<'_>) -> bool {
        false
    }

    /// Returns whether the service manager creates the data directory when it starts the service.
    fn creates_data_dir(&self, _target: &Target<'_>) -> bool {
        false
    }

    /// Returns where the service manager keeps the files of `dir` for a temporary user.
    fn private_dir(&self, _target: &Target<'_>, _dir: &Path) -> Option<PathBuf> {
        None
    }

    /// Returns whether plans add and remove firewall rules.
    fn has_firewall_rules(&self, _target: &Target<'_>) -> bool {
        false
    }

    /// Returns the definition a package installed for the daemon, if n0-daemon wrote it.
    ///
    /// The package's service then counts as the daemon's, but the package owns its file.
    fn package_definition(&self, _target: &Target<'_>) -> Option<PackageDefinition> {
        None
    }

    /// Returns whether the package's definition has the daemon's arguments and environment.
    fn matches_package(&self, _target: &Target<'_>, _package: &PackageDefinition) -> bool {
        true
    }

    /// Returns where a service of the daemon's name comes from, if n0-daemon did not write it.
    ///
    /// Such a service is a package's, or written by hand.
    fn foreign_origin(&self, target: &Target<'_>) -> Option<String> {
        unmarked_definition(target)
    }

    /// Returns what the user should know before an install.
    fn install_notes(&self, _target: &Target<'_>) -> Vec<String> {
        Vec::new()
    }

    /// Returns what the user should know before an uninstall.
    fn uninstall_notes(&self, _target: &Target<'_>) -> Vec<String> {
        Vec::new()
    }

    /// Returns the text for a step in this manager's terms.
    fn step_text(&self, step: ServiceStep, target: &Target<'_>) -> String;

    /// Returns the commands of a step, for the user to run by hand.
    fn step_commands(&self, step: ServiceStep, target: &Target<'_>, shell: Shell) -> Vec<String>;

    /// Creates the data directory.
    fn create_data_dir(&self, _target: &Target<'_>, path: &Path) -> Result<(), Error> {
        files::create_dir(path)
    }

    /// Returns the commands to create the data directory by hand.
    fn create_data_dir_commands(
        &self,
        _target: &Target<'_>,
        path: &Path,
        shell: Shell,
    ) -> Vec<String> {
        vec![shell.make_dir(path)]
    }

    /// Removes the service definition file.
    fn remove_definition(&self, _target: &Target<'_>, path: &Path) -> Result<(), Error> {
        files::remove_file(path)
    }

    /// Returns the commands to remove the service definition file by hand.
    fn remove_definition_commands(
        &self,
        _target: &Target<'_>,
        path: &Path,
        shell: Shell,
    ) -> Vec<String> {
        vec![shell.remove_file(path)]
    }

    /// Registers the service to start at boot or login.
    fn register(&self, target: &Target<'_>) -> Result<(), Error>;

    /// Stops the service from starting at boot or login.
    fn unregister(&self, target: &Target<'_>) -> Result<(), Error>;

    /// Allows the binary through the firewall.
    fn add_firewall_rules(&self, _target: &Target<'_>) -> Result<(), Error> {
        Ok(())
    }

    /// Removes the firewall rules for the binary.
    fn remove_firewall_rules(&self, _target: &Target<'_>) -> Result<(), Error> {
        Ok(())
    }

    /// Starts the service.
    fn start(&self, target: &Target<'_>) -> Result<(), Error>;

    /// Stops the service, and waits until it stops.
    fn stop(&self, target: &Target<'_>) -> Result<(), Error>;

    /// Restarts the service, and starts it if it is stopped.
    fn restart(&self, target: &Target<'_>) -> Result<(), Error>;

    /// Asks the service manager about the service.
    fn observe(&self, target: &Target<'_>) -> Observation;

    /// Asks the service manager whether the service is installed and running.
    fn state(&self, target: &Target<'_>) -> RunState {
        self.observe(target).state
    }

    /// Writes the service's log to standard output.
    ///
    /// With `lines`, it starts at the last lines. With `follow`, it keeps
    /// writing new lines.
    fn print_logs(
        &self,
        target: &Target<'_>,
        lines: Option<usize>,
        follow: bool,
    ) -> Result<(), Error> {
        match &target.paths.log_file {
            Some(log) => platform::print_log_file(log, lines, follow),
            None => Ok(()),
        }
    }
}

/// Returns the path of the target's definition file if neither n0-daemon nor the app wrote it.
pub(crate) fn unmarked_definition(target: &Target<'_>) -> Option<String> {
    let path = target.paths.definition.as_ref()?;
    let contents = std::fs::read_to_string(path).ok()?;
    (!target.daemon.is_own_definition(&contents)).then(|| path.display().to_string())
}

/// Returns the service manager for `scope` on this platform.
#[cfg_attr(
    any(target_os = "linux", target_os = "macos", windows),
    expect(
        clippy::unnecessary_wraps,
        reason = "other platforms have no service manager"
    )
)]
pub(crate) fn for_scope(scope: Scope) -> Result<&'static dyn ServiceManager, Error> {
    match scope {
        #[cfg(target_os = "linux")]
        _ => Ok(&crate::systemd::Systemd),
        #[cfg(target_os = "macos")]
        _ => Ok(&crate::launchd::Launchd),
        #[cfg(windows)]
        Scope::System => Ok(&crate::windows::WindowsService),
        #[cfg(windows)]
        Scope::User => Ok(&crate::windows_user::RunKey),
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        _ => Err(n0_error::e!(Error::Unsupported { scope })),
    }
}

/// Returns whether the service manager of `scope` runs on this machine at all.
#[cfg(feature = "clap")]
pub(crate) fn is_present(scope: Scope) -> bool {
    for_scope(scope).is_ok_and(ServiceManager::is_present)
}
