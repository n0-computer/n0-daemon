//! The service manager a daemon is installed into, one for each platform and scope.

use std::{fmt, path::Path};

use crate::{Error, RunState, Scope, daemon::Target, files, platform, status::Observation};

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

impl ServiceStep {
    /// Returns the text for the step in no particular manager's terms.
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

    /// Returns whether plans register and unregister the service in steps of their own.
    fn has_register_step(&self) -> bool;

    /// Returns whether only administrators and the service may change the data directory.
    ///
    /// Install plans then create the directory even if it exists, to set its permissions.
    fn has_data_dir_permissions(&self, _target: &Target<'_>) -> bool {
        false
    }

    /// Returns whether plans add and remove firewall rules.
    fn has_firewall_rules(&self, _target: &Target<'_>) -> bool {
        false
    }

    /// Returns what the user should know before an install.
    fn install_notes(&self, _target: &Target<'_>) -> Vec<String> {
        Vec::new()
    }

    /// Returns the text for a step in this manager's terms.
    fn step_text(&self, step: ServiceStep, target: &Target<'_>) -> String;

    /// Creates the data directory.
    fn create_data_dir(&self, _target: &Target<'_>, path: &Path) -> Result<(), Error> {
        files::create_dir(path)
    }

    /// Removes the service definition file.
    fn remove_definition(&self, _target: &Target<'_>, path: &Path) -> Result<(), Error> {
        files::remove_file(path)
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

    /// Stops the service and waits until it has stopped.
    fn stop(&self, target: &Target<'_>) -> Result<(), Error>;

    /// Restarts the service, and starts it if it is stopped.
    fn restart(&self, target: &Target<'_>) -> Result<(), Error>;

    /// Asks the service manager about the service.
    fn observe(&self, target: &Target<'_>) -> Observation;

    /// Asks the service manager whether the service is installed and running.
    fn state(&self, target: &Target<'_>) -> RunState {
        self.observe(target).state
    }

    /// Writes the service's log to standard output, from its last `lines` lines if set, and
    /// with `follow` keeps writing new lines.
    fn print_logs(
        &self,
        target: &Target<'_>,
        lines: Option<usize>,
        follow: bool,
    ) -> Result<(), Error> {
        match &target.layout.log_file {
            Some(log) => platform::print_log_file(log, lines, follow),
            None => Ok(()),
        }
    }
}

/// Returns the service manager for `scope` on this platform.
#[cfg(target_os = "linux")]
pub(crate) fn for_scope(_scope: Scope) -> &'static dyn ServiceManager {
    &crate::systemd::Systemd
}

/// Returns the service manager for `scope` on this platform.
#[cfg(target_os = "macos")]
pub(crate) fn for_scope(_scope: Scope) -> &'static dyn ServiceManager {
    &crate::launchd::Launchd
}

/// Returns the service manager for `scope` on this platform.
#[cfg(windows)]
pub(crate) fn for_scope(scope: Scope) -> &'static dyn ServiceManager {
    match scope {
        Scope::System => &crate::windows::WindowsService,
        Scope::User => &crate::windows_user::RunKey,
    }
}

/// Returns the service manager for `scope` on this platform.
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn for_scope(_scope: Scope) -> &'static dyn ServiceManager {
    &crate::unsupported::Unsupported
}
