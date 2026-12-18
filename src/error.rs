//! The error type of the crate.

use std::{io, path::PathBuf};

use n0_error::stack_error;

use crate::Scope;

/// An error from installing, controlling or serving a daemon.
#[stack_error(derive, add_meta)]
#[non_exhaustive]
pub enum Error {
    /// The daemon's name or launchd label cannot name a file or a service.
    #[error("invalid name {name:?}: use ASCII letters, digits, '.', '_' and '-'")]
    InvalidName {
        /// The rejected name.
        name: String,
    },
    /// An argument, description or environment variable cannot go into a service definition.
    #[error("{text:?} cannot go into a service definition")]
    InvalidText {
        /// The rejected text.
        text: String,
    },
    /// The platform has no supported service manager.
    #[error("{scope} services are not supported on this platform")]
    Unsupported {
        /// The scope that was asked for.
        scope: Scope,
    },
    /// The process lacks the rights the scope needs.
    #[error("{hint}")]
    NotPrivileged {
        /// What to do instead.
        hint: String,
    },
    /// A directory the layout needs is unknown, such as the home directory.
    #[error("cannot determine the {what} directory")]
    NoDirectory {
        /// The directory that is missing.
        what: &'static str,
    },
    /// The daemon is installed in both scopes, and the command needs one.
    #[error("{name} is installed as a system and a user service; pass --system or --user")]
    AmbiguousScope {
        /// The daemon's name.
        name: String,
    },
    /// A directory is not safe to install into.
    #[error("cannot install into {}: {reason}", path.display())]
    InsecureDirectory {
        /// The directory.
        path: PathBuf,
        /// Why it is not safe.
        reason: &'static str,
    },
    /// Nothing is installed in the scope.
    #[error("{name} is not installed as a {scope} service")]
    NotInstalled {
        /// The daemon's name.
        name: String,
        /// The scope that was asked for.
        scope: Scope,
    },
    /// The daemon already runs in this scope.
    #[error("{name} is already running")]
    AlreadyRunning {
        /// The daemon's name.
        name: String,
    },
    /// A file operation failed.
    #[error("cannot {action} {}", path.display())]
    Io {
        /// What was being done.
        action: &'static str,
        /// The file or directory.
        path: PathBuf,
        /// The cause.
        #[error(std_err)]
        source: io::Error,
    },
    /// An operating system call that is not about a file failed.
    #[error("cannot {action}")]
    Os {
        /// What was being done.
        action: &'static str,
        /// The cause.
        #[error(std_err)]
        source: io::Error,
    },
    /// A command of the service manager could not be run.
    #[error("cannot run `{command}`")]
    Spawn {
        /// The command line.
        command: String,
        /// The cause.
        #[error(std_err)]
        source: io::Error,
    },
    /// A command of the service manager failed.
    #[error("`{command}` failed: {output}")]
    Command {
        /// The command line.
        command: String,
        /// What the command printed.
        output: String,
    },
    /// The service did not reach a state in time.
    #[error("{name} did not {what} within {seconds}s")]
    Timeout {
        /// The daemon's name.
        name: String,
        /// The state change that was awaited, such as "stop".
        what: &'static str,
        /// How long was waited.
        seconds: u64,
    },
    /// The user declined the plan.
    #[error("cancelled")]
    Cancelled,
    /// Confirmation was needed, but standard input is not a terminal.
    #[error("cannot ask for confirmation without a terminal")]
    NoTerminal,
    /// The launchd property list could not be written.
    #[cfg(target_os = "macos")]
    #[error("cannot write the launchd property list")]
    Plist {
        /// The cause.
        #[error(std_err)]
        source: plist::Error,
    },
    /// A call to the Windows service control manager failed.
    #[cfg(windows)]
    #[error("cannot {action}")]
    Windows {
        /// What was being done.
        action: &'static str,
        /// The cause.
        #[error(std_err)]
        source: windows_service::Error,
    },
    /// The service control manager connected but never ran the service.
    #[cfg(windows)]
    #[error("the service control manager did not run the service")]
    NotDispatched,
}
