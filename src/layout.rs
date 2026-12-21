//! Where a daemon's files go on each platform.

use std::path::PathBuf;

#[cfg(windows)]
use windows_sys::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_ProgramFiles,
};

use crate::{Daemon, Error, Scope};

/// The files of a daemon in one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Layout {
    /// The installed binary.
    pub binary: PathBuf,
    /// The service definition, such as a systemd unit or a launchd property list.
    ///
    /// `None` on Windows, where the service lives in the registry.
    pub definition: Option<PathBuf>,
    /// The directory for the service's data, and its working directory.
    pub data_dir: PathBuf,
    /// The file the service logs to, or `None` where it logs to the systemd journal.
    pub log_file: Option<PathBuf>,
}

impl Layout {
    /// Returns the layout of `daemon` in `scope` on this platform.
    #[cfg(target_os = "linux")]
    pub(crate) fn new(daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        let name = &daemon.name;
        let unit = format!("{name}.service");
        let layout = match scope {
            Scope::System => Self {
                binary: PathBuf::from("/usr/local/bin").join(name),
                definition: Some(PathBuf::from("/etc/systemd/system").join(unit)),
                data_dir: PathBuf::from("/var/lib").join(name),
                log_file: None,
            },
            Scope::User => Self {
                binary: xdg_dir("XDG_BIN_HOME", ".local/bin")?.join(name),
                definition: Some(
                    xdg_dir("XDG_CONFIG_HOME", ".config")?
                        .join("systemd/user")
                        .join(unit),
                ),
                data_dir: xdg_dir("XDG_STATE_HOME", ".local/state")?.join(name),
                log_file: None,
            },
        };
        Ok(layout)
    }

    /// Returns the layout of `daemon` in `scope` on this platform.
    #[cfg(target_os = "macos")]
    pub(crate) fn new(daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        let name = &daemon.name;
        let plist = format!("{}.plist", daemon.launchd_label());
        let log = format!("{name}.log");
        let layout = match scope {
            Scope::System => Self {
                binary: PathBuf::from("/usr/local/bin").join(name),
                definition: Some(PathBuf::from("/Library/LaunchDaemons").join(plist)),
                data_dir: PathBuf::from("/Library/Application Support").join(name),
                log_file: Some(PathBuf::from("/Library/Logs").join(log)),
            },
            Scope::User => {
                let home = home_dir()?;
                Self {
                    binary: home.join(".local/bin").join(name),
                    definition: Some(home.join("Library/LaunchAgents").join(plist)),
                    data_dir: home.join("Library/Application Support").join(name),
                    log_file: Some(home.join("Library/Logs").join(log)),
                }
            }
        };
        Ok(layout)
    }

    /// Returns the layout of `daemon` in `scope` on this platform.
    #[cfg(windows)]
    pub(crate) fn new(daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        let name = &daemon.name;
        let exe = format!("{name}.exe");
        let (programs, data) = match scope {
            Scope::System => (
                known_dir(&FOLDERID_ProgramFiles, "program files")?,
                known_dir(&FOLDERID_ProgramData, "program data")?,
            ),
            Scope::User => {
                let local = known_dir(&FOLDERID_LocalAppData, "local app data")?;
                (local.join("Programs"), local)
            }
        };
        let data_dir = data.join(name);
        Ok(Self {
            binary: programs.join(name).join(exe),
            definition: None,
            log_file: Some(data_dir.join(format!("{name}.log"))),
            data_dir,
        })
    }

    /// Returns an error, because this platform has no supported service manager.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub(crate) fn new(_daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        Err(n0_error::e!(Error::Unsupported { scope }))
    }
}

/// Returns the home directory of the current user.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn home_dir() -> Result<PathBuf, Error> {
    std::env::home_dir()
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| n0_error::e!(Error::NoDirectory { what: "home" }))
}

/// Returns the XDG base directory `var` names, or else `default` in the home directory.
///
/// The XDG specification ignores a relative path.
#[cfg(target_os = "linux")]
fn xdg_dir(var: &str, default: &str) -> Result<PathBuf, Error> {
    match std::env::var_os(var).map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => Ok(dir),
        _ => Ok(home_dir()?.join(default)),
    }
}

/// Returns a system-wide Windows folder, such as `FOLDERID_ProgramData`.
///
/// Windows knows these, so a changed environment variable cannot move them.
#[cfg(windows)]
fn known_dir(id: &windows_sys::core::GUID, what: &'static str) -> Result<PathBuf, Error> {
    crate::windows::known_folder(id)
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| n0_error::e!(Error::NoDirectory { what }))
}
