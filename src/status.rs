//! What the service manager reports about a daemon.

use std::path::PathBuf;

use crate::{Paths, Scope};

/// The state of a service, from not installed to running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, derive_more::Display)]
#[non_exhaustive]
pub enum RunState {
    /// The service is running.
    #[display("running")]
    Running,
    /// The service is installed but not running.
    #[display("stopped")]
    Stopped,
    /// The service is installed, and stopped because it failed.
    #[display("failed")]
    Failed,
    /// The service manager does not know the service.
    ///
    /// A package's unit also counts as not installed while it is disabled and stopped.
    #[display("not installed")]
    NotInstalled,
    /// The service manager did not answer, or gave an answer in an unknown form.
    #[display("unknown")]
    Unknown,
}

impl RunState {
    /// Returns whether the service counts as installed.
    pub(crate) fn is_known_installed(self) -> bool {
        matches!(self, Self::Running | Self::Stopped | Self::Failed)
    }
}

/// The state of a daemon in one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Status {
    /// The scope asked about.
    pub scope: Scope,
    /// What the service manager reports, with a disabled and stopped package unit as not installed.
    pub state: RunState,
    /// The process id of the running service, where the service manager reports it.
    pub pid: Option<u32>,
    /// When the service entered its state, as the service manager writes it.
    pub since: Option<String>,
    /// The version the service last started with, if it keeps a start record.
    pub version: Option<String>,
    /// The arguments the service last started with, if it keeps a start record.
    ///
    /// An update can keep the values of options the user did not pass again.
    pub args: Option<Vec<String>>,
    /// Where the daemon's files are, or `None` if that is unknown.
    ///
    /// The binary and definition come from the service manager where it
    /// reports them, as for a package's service.
    pub paths: Option<Paths>,
}

impl Status {
    /// Returns whether the daemon is installed in the scope.
    ///
    /// When the service manager does not answer, an installed binary or
    /// service definition counts.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        is_installed(self.state, self.paths.as_ref())
    }
}

/// Returns whether a daemon in `state` with files in `paths` counts as installed.
pub(crate) fn is_installed(state: RunState, paths: Option<&Paths>) -> bool {
    state.is_known_installed()
        || (state == RunState::Unknown
            && paths.is_some_and(|paths| {
                paths.binary.exists() || paths.definition.as_ref().is_some_and(|d| d.exists())
            }))
}

/// What a backend learns from the service manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Observation {
    pub(crate) state: RunState,
    pub(crate) pid: Option<u32>,
    pub(crate) since: Option<String>,
    pub(crate) binary: Option<PathBuf>,
    /// The arguments after the binary, if the service manager shows them word by word.
    pub(crate) args: Option<Vec<String>>,
    pub(crate) definition: Option<PathBuf>,
    /// Whether the service is a package's, and stopped and disabled.
    ///
    /// systemd loads every package's unit, so the unit is there even if nobody installed it.
    pub(crate) is_unused_package_unit: bool,
}

impl Observation {
    /// Returns the state for status and installs, where an unused package's unit is not installed.
    ///
    /// A start, stop or restart still acts on such a unit.
    pub(crate) fn install_state(&self) -> RunState {
        if self.is_unused_package_unit {
            RunState::NotInstalled
        } else {
            self.state
        }
    }
}

impl From<RunState> for Observation {
    fn from(state: RunState) -> Self {
        Self {
            state,
            pid: None,
            since: None,
            binary: None,
            args: None,
            definition: None,
            is_unused_package_unit: false,
        }
    }
}
