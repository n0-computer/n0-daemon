//! Where a daemon's files go on each platform.

use std::path::{Path, PathBuf};

#[cfg(windows)]
use windows_sys::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_RoamingAppData,
};

use crate::{Daemon, Error, Scope, files};

/// The files of a daemon in one scope.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Paths {
    /// Where an install copies the binary, unless an earlier install chose the fallback.
    pub binary: PathBuf,
    /// Where a system install copies the binary if a user other than root can change its directory.
    pub(crate) fallback_binary: Option<PathBuf>,
    /// The service definition, such as a systemd unit, or `None` on Windows.
    pub definition: Option<PathBuf>,
    /// The directories for the daemon's data and configuration.
    pub dirs: Dirs,
    /// The file the service logs to, or `None` where it logs to the systemd journal.
    pub log_file: Option<PathBuf>,
}

impl Paths {
    /// Checks that the paths fit into definitions, and that the cache holds no data or config.
    pub(crate) fn check(&self) -> Result<(), Error> {
        let dirs = &self.dirs;
        // Every uninstall removes the cache, so it must not hold the data or the config.
        if let Some(cache) = &dirs.cache
            && (dirs.data.starts_with(cache) || dirs.config.starts_with(cache))
        {
            let (path, reason) = (cache.clone(), "it holds the data or config directory");
            return Err(n0_error::e!(Error::InsecureDirectory { path, reason }));
        }
        let required = [&self.binary, &dirs.data, &dirs.config];
        let optional = [&self.fallback_binary, &self.definition, &self.log_file];
        let optional = optional.into_iter().chain([&dirs.cache]).flatten();
        let mut paths = required.into_iter().chain(optional);
        paths.try_for_each(|path| files::check_path(path))
    }

    /// Returns the paths of `daemon` in `scope` on this platform.
    #[cfg(target_os = "linux")]
    pub(crate) fn new(daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        let name = &daemon.name;
        let unit = format!("{name}.service");
        let paths = match scope {
            Scope::System => Self {
                binary: PathBuf::from("/usr/local/bin").join(name),
                fallback_binary: Some(Path::new("/opt").join(name).join("bin").join(name)),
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
                    fallback_binary: None,
                    definition: Some(config.join("systemd/user").join(unit)),
                    dirs: Dirs::user(daemon, xdg_dir)?,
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
                    fallback_binary: Some(Path::new("/opt").join(name).join("bin").join(name)),
                    definition: Some(PathBuf::from("/Library/LaunchDaemons").join(plist)),
                    dirs: Dirs::same(data.clone()).with_cache(daemon, data.join("Caches")),
                    log_file: Some(PathBuf::from("/var/log").join(log)),
                }
            }
            Scope::User => {
                let home = home_dir()?;
                Self {
                    binary: home.join(".local/bin").join(name),
                    fallback_binary: None,
                    definition: Some(home.join("Library/LaunchAgents").join(plist)),
                    dirs: Dirs::user(daemon, &home),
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
                (local.join("Programs"), Dirs::user(daemon, &local, &roaming))
            }
        };
        let dirs = dirs.with_cache_in_data(daemon);
        Ok(Self {
            binary: programs.join(name).join(exe),
            fallback_binary: None,
            definition: None,
            log_file: Some(dirs.data.join(format!("{name}.log"))),
            dirs,
        })
    }

    /// Returns an error, because this platform has no supported service manager.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub(crate) fn new(_daemon: &Daemon, scope: Scope) -> Result<Self, Error> {
        Err(n0_error::e!(Error::UnsupportedPlatform { scope }))
    }
}

/// The directories of a daemon in one scope.
///
/// On macOS, and for a Windows system service, the data and config directories
/// are the same.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Dirs {
    /// The directory for the daemon's data, such as keys, created before the service starts.
    pub data: PathBuf,
    /// The directory for the daemon's configuration, for the app to create before it writes there.
    pub config: PathBuf,
    /// The directory for the cache of [`Daemon::cache`], for the app to create before it writes.
    pub cache: Option<PathBuf>,
}

impl Dirs {
    /// Returns the default user directories of `daemon` in the home directory `home`.
    #[cfg(target_os = "linux")]
    pub(crate) fn user_in(daemon: &Daemon, home: &Path) -> Result<Self, Error> {
        Self::user(daemon, |_, default| Ok(home.join(default)))
    }

    /// Returns the default user directories of `daemon` in the home directory `home`.
    #[cfg(target_os = "macos")]
    #[allow(
        clippy::unnecessary_wraps,
        reason = "an unsupported platform fails here"
    )]
    pub(crate) fn user_in(daemon: &Daemon, home: &Path) -> Result<Self, Error> {
        Ok(Self::user(daemon, home))
    }

    /// Returns the default user directories of `daemon` in the home directory `home`.
    #[cfg(windows)]
    #[allow(
        clippy::unnecessary_wraps,
        reason = "an unsupported platform fails here"
    )]
    pub(crate) fn user_in(daemon: &Daemon, home: &Path) -> Result<Self, Error> {
        let local = home.join(r"AppData\Local");
        let roaming = home.join(r"AppData\Roaming");
        Ok(Self::user(daemon, &local, &roaming).with_cache_in_data(daemon))
    }

    /// Returns an error, because this platform has no supported service manager.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    pub(crate) fn user_in(_daemon: &Daemon, _home: &Path) -> Result<Self, Error> {
        Err(n0_error::e!(Error::UnsupportedPlatform {
            scope: Scope::User
        }))
    }

    /// Returns the user directories of `daemon` in the XDG base directories `base` returns.
    #[cfg(target_os = "linux")]
    fn user(
        daemon: &Daemon,
        base: impl Fn(&str, &str) -> Result<PathBuf, Error>,
    ) -> Result<Self, Error> {
        let name = &daemon.name;
        let cache = (daemon.has_cache)
            .then(|| base("XDG_CACHE_HOME", ".cache"))
            .transpose()?;
        Ok(Self {
            data: base("XDG_STATE_HOME", ".local/state")?.join(name),
            config: base("XDG_CONFIG_HOME", ".config")?.join(name),
            cache: cache.map(|dir| dir.join(name)),
        })
    }

    /// Returns the user directories of `daemon` in the home directory `home`.
    #[cfg(target_os = "macos")]
    fn user(daemon: &Daemon, home: &Path) -> Self {
        let name = &daemon.name;
        Self::same(home.join("Library/Application Support").join(name))
            .with_cache(daemon, home.join("Library/Caches").join(name))
    }

    /// Returns the user directories of `daemon` in the local and roaming app data folders.
    #[cfg(windows)]
    fn user(daemon: &Daemon, local: &Path, roaming: &Path) -> Self {
        Self {
            data: local.join(&daemon.name),
            config: roaming.join(&daemon.name),
            cache: None,
        }
    }

    /// Returns these directories, with a cache in the data directory if `daemon` keeps one.
    #[cfg(windows)]
    fn with_cache_in_data(self, daemon: &Daemon) -> Self {
        let cache = self.data.join("cache");
        self.with_cache(daemon, cache)
    }

    /// Returns directories with both the data and the configuration in `dir`.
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

/// Returns the absolute XDG directory in `var`, or else `default` in the home directory.
#[cfg(target_os = "linux")]
fn xdg_dir(var: &str, default: &str) -> Result<PathBuf, Error> {
    match std::env::var_os(var).map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => Ok(dir),
        _ => Ok(home_dir()?.join(default)),
    }
}

/// Returns a system-wide Windows folder, such as `FOLDERID_ProgramData`.
#[cfg(windows)]
fn known_dir(id: &windows_sys::core::GUID, what: &'static str) -> Result<PathBuf, Error> {
    // Windows knows these folders, so a changed environment variable cannot move them.
    crate::windows::known_folder(id)
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| n0_error::e!(Error::NoDirectory { what }))
}
