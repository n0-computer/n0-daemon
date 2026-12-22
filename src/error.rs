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
    /// A service definition needs the absolute path of its binary.
    #[error("{} is not an absolute path, and the service needs one for its binary", path.display())]
    RelativePath {
        /// The relative path.
        path: PathBuf,
    },
    /// The platform has no supported service manager.
    #[error("{scope} services are not supported on this platform")]
    Unsupported {
        /// The scope asked for.
        scope: Scope,
    },
    /// The service manager does not run, or this process cannot reach it or change its services.
    #[error("{hint}")]
    ManagerUnavailable {
        /// The reason and what to do instead.
        hint: String,
    },
    /// Services in the scope have no definition file on this platform.
    #[error(
        "a {scope} service on this platform has no definition file. install --manual prints the \
         commands that register it."
    )]
    NoDefinition {
        /// The scope asked for.
        scope: Scope,
    },
    /// The process lacks the rights the scope needs.
    #[error("{hint}")]
    NotPrivileged {
        /// What to do instead.
        hint: String,
    },
    /// A directory a path needs is unknown, such as the home directory.
    #[error("cannot determine the {what} directory")]
    NoDirectory {
        /// The kind of directory, such as "home".
        what: &'static str,
    },
    /// The daemon is installed in both scopes, and the command needs one.
    #[error("{name} is installed as a system and a user service. Pass --system or --user.")]
    AmbiguousScope {
        /// The daemon's name.
        name: String,
    },
    /// A directory is not safe to install into.
    #[error("cannot install into {}: {reason}", path.display())]
    InsecureDirectory {
        /// The directory.
        path: PathBuf,
        /// The reason the directory is not safe.
        reason: &'static str,
    },
    /// The binary is in the Nix store, and no Nix profile links to it.
    #[error(
        "{} is in the Nix store, and no Nix profile links to it, so garbage collection can \
         remove it. Install it into a profile, and run it from there.",
        binary.display()
    )]
    NixStore {
        /// The binary.
        binary: PathBuf,
    },
    /// A service of the daemon's name is installed, and n0-daemon did not install it.
    #[error(
        "{name} is installed as a service from {origin}, by a package manager or by hand. {hint}"
    )]
    ForeignService {
        /// The daemon's name.
        name: String,
        /// Where the service comes from, such as its definition file.
        origin: String,
        /// What the user can do about it.
        hint: &'static str,
    },
    /// A package installed the daemon's service, and the command cannot change it as asked.
    #[error("{name} is installed as a service from {}, by a package. {hint}", path.display())]
    PackageService {
        /// The daemon's name.
        name: String,
        /// The package's definition file.
        path: PathBuf,
        /// What the user can do instead.
        hint: &'static str,
    },
    /// Nothing is installed in the scope.
    #[error("{name} is not installed as a {scope} service")]
    NotInstalled {
        /// The daemon's name.
        name: String,
        /// The scope asked for.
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
        /// The failed action.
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
        /// The failed action.
        action: &'static str,
        /// The cause.
        #[error(std_err)]
        source: io::Error,
    },
    /// A command of the service manager did not start.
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
    /// The service stopped right after it started.
    #[error("{name} stopped right after it started. Its log shows why.")]
    EarlyExit {
        /// The daemon's name.
        name: String,
    },
    /// The service did not reach a state in time.
    #[error("{name} did not {what} within {seconds}s")]
    Timeout {
        /// The daemon's name.
        name: String,
        /// The state change awaited, such as "stop".
        what: &'static str,
        /// The time waited, in seconds.
        seconds: u64,
    },
    /// The user declined the plan.
    #[error("cancelled")]
    Cancelled,
    /// Confirmation was needed, but standard input is not a terminal.
    #[error("cannot ask for confirmation without a terminal")]
    NoTerminal,
    /// A write of the launchd property list failed.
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
        /// The failed action.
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
