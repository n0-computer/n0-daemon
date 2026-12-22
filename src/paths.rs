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
    /// Where an install copies the binary, unless an earlier install chose another place.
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

impl Paths {
    /// Returns where a system service's binary goes if another user can change the usual place.
    pub(crate) fn opt_binary(name: &str) -> PathBuf {
        PathBuf::from("/opt").join(name).join("bin").join(name)
    }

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
                    cache: daemon
                        .has_cache
                        .then(|| PathBuf::from("/var/cache").join(name)),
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
                        cache: daemon
                            .has_cache
                            .then(|| xdg_dir("XDG_CACHE_HOME", ".cache"))
                            .transpose()?
                            .map(|dir| dir.join(name)),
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
            // Users of the admin group can write /Library/Caches and /Library/Logs, and
            // replace a file root writes there with a link.
            Scope::System => {
                let data = PathBuf::from("/Library/Application Support").join(name);
                Self {
                    binary: PathBuf::from("/usr/local/bin").join(name),
                    definition: Some(PathBuf::from("/Library/LaunchDaemons").join(plist)),
                    dirs: Dirs::same(data.clone()).with_cache(daemon, data.join("Caches")),
                    log_file: Some(PathBuf::from("/var/log").join(log)),
                }
            }
            Scope::User => {
                let home = home_dir()?;
                Self {
                    binary: home.join(".local/bin").join(name),
                    definition: Some(home.join("Library/LaunchAgents").join(plist)),
                    dirs: Dirs::same(home.join("Library/Application Support").join(name))
                        .with_cache(daemon, home.join("Library/Caches").join(name)),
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
                    cache: None,
                };
                (local.join("Programs"), dirs)
            }
        };
        // Windows has no separate folder for caches.
        let cache = dirs.data.join("cache");
        let dirs = dirs.with_cache(daemon, cache);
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

/// The directories of a daemon in one scope.
///
/// On macOS, and for a Windows system service, the data and config directories
/// are the same.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Dirs {
    /// The directory for the daemon's data, such as keys and databases.
    ///
    /// It exists when the service starts.
    pub data: PathBuf,
    /// The directory for the daemon's configuration.
    ///
    /// It may not exist, and the app needs to create it before writing there.
    pub config: PathBuf,
    /// The directory for the daemon's cache, if [`Daemon::cache`] is set.
    ///
    /// It may not exist, and the app needs to create it before writing there.
    /// systemd creates it for a system service.
    pub cache: Option<PathBuf>,
}

impl Dirs {
    /// Returns directories keeping the data and the configuration in `dir`.
    #[cfg(any(target_os = "macos", windows))]
    fn same(dir: PathBuf) -> Self {
        Self {
            config: dir.clone(),
            data: dir,
            cache: None,
        }
    }

    /// Returns these directories, with `cache` if `daemon` keeps a cache.
    #[cfg(any(target_os = "macos", windows))]
    fn with_cache(self, daemon: &Daemon, cache: PathBuf) -> Self {
        Self {
            cache: daemon.has_cache.then_some(cache),
            ..self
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
