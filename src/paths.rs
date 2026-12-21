//! Where a daemon's files go on each platform.

use std::path::PathBuf;

#[cfg(windows)]
use windows_sys::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_RoamingAppData,
};

use crate::{Daemon, Error, Scope};

/// The files of a daemon in one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Paths {
    /// The installed binary.
    pub binary: PathBuf,
    /// The service definition, such as a systemd unit or a launchd property list.
    ///
    /// `None` on Windows, where the service lives in the registry.
    pub definition: Option<PathBuf>,
    /// The directories for the daemon's data and configuration.
    pub dirs: Dirs,
    /// The file the service logs to, or `None` where it logs to the systemd journal.
    pub log_file: Option<PathBuf>,
}

/// The directories of a daemon in one scope.
///
/// On macOS, and for a Windows system service, both are the same directory.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Dirs {
    /// The directory for the daemon's data, such as keys and databases.
    pub data: PathBuf,
    /// The directory for the daemon's configuration.
    pub config: PathBuf,
}

impl Paths {
    /// Returns the paths of `daemon` in `scope` on this platform.
    #[cfg(target_os = "linux")]
    pub(crate) fn new(daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        let name = &daemon.name;
        let unit = format!("{name}.service");
        let paths = match scope {
            Scope::System => Self {
                binary: PathBuf::from("/usr/local/bin").join(name),
                definition: Some(PathBuf::from("/etc/systemd/system").join(unit)),
                dirs: Dirs {
                    data: PathBuf::from("/var/lib").join(name),
                    config: PathBuf::from("/etc").join(name),
                },
                log_file: None,
            },
            Scope::User => {
                let config = xdg_dir("XDG_CONFIG_HOME", ".config")?;
                Self {
                    binary: xdg_dir("XDG_BIN_HOME", ".local/bin")?.join(name),
                    definition: Some(config.join("systemd/user").join(unit)),
                    dirs: Dirs {
                        data: xdg_dir("XDG_STATE_HOME", ".local/state")?.join(name),
                        config: config.join(name),
                    },
                    log_file: None,
                }
            }
        };
        Ok(paths)
    }

    /// Returns the paths of `daemon` in `scope` on this platform.
    #[cfg(target_os = "macos")]
    pub(crate) fn new(daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        let name = &daemon.name;
        let plist = format!("{}.plist", daemon.launchd_label());
        let log = format!("{name}.log");
        let paths = match scope {
            Scope::System => Self {
                binary: PathBuf::from("/usr/local/bin").join(name),
                definition: Some(PathBuf::from("/Library/LaunchDaemons").join(plist)),
                dirs: Dirs::same(PathBuf::from("/Library/Application Support").join(name)),
                log_file: Some(PathBuf::from("/Library/Logs").join(log)),
            },
            Scope::User => {
                let home = home_dir()?;
                Self {
                    binary: home.join(".local/bin").join(name),
                    definition: Some(home.join("Library/LaunchAgents").join(plist)),
                    dirs: Dirs::same(home.join("Library/Application Support").join(name)),
                    log_file: Some(home.join("Library/Logs").join(log)),
                }
            }
        };
        Ok(paths)
    }

    /// Returns the paths of `daemon` in `scope` on this platform.
    #[cfg(windows)]
    pub(crate) fn new(daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        let name = &daemon.name;
        let exe = format!("{name}.exe");
        let (programs, dirs) = match scope {
            Scope::System => (
                known_dir(&FOLDERID_ProgramFiles, "program files")?,
                Dirs::same(known_dir(&FOLDERID_ProgramData, "program data")?.join(name)),
            ),
            Scope::User => {
                let local = known_dir(&FOLDERID_LocalAppData, "local app data")?;
                let roaming = known_dir(&FOLDERID_RoamingAppData, "roaming app data")?;
                let dirs = Dirs {
                    data: local.join(name),
                    config: roaming.join(name),
                };
                (local.join("Programs"), dirs)
            }
        };
        Ok(Self {
            binary: programs.join(name).join(exe),
            definition: None,
            log_file: Some(dirs.data.join(format!("{name}.log"))),
            dirs,
        })
    }

    /// Returns an error, because this platform has no supported service manager.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub(crate) fn new(_daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        Err(n0_error::e!(Error::Unsupported { scope }))
    }
}

impl Dirs {
    /// Returns directories keeping the data and the configuration in `dir`.
    #[cfg(any(target_os = "macos", windows))]
    fn same(dir: PathBuf) -> Self {
        Self {
            config: dir.clone(),
            data: dir,
        }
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
