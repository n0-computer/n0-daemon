//! The description of a daemon and the scope it is installed in.

use std::{
    future::Future,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use n0_error::e;
use tracing::debug;

use crate::{
    Dirs, Error, Paths, Plan, RunState, Status,
    manager::{self, ServiceManager},
    privilege,
    record::Record,
    script,
    serve::{self, DaemonCtx},
};

/// The environment variable that tells an installed daemon its scope.
pub(crate) const SCOPE_ENV: &str = "N0_DAEMON_SCOPE";

/// How long a service must keep running after a start for the start to count.
const START_CHECK_TIME: Duration = Duration::from_secs(2);

/// How often the start check asks the service manager for the state.
const START_CHECK_INTERVAL: Duration = Duration::from_millis(200);

/// Whether a distribution package built this binary, as `N0_DAEMON_PACKAGED` says.
pub(crate) const IS_PACKAGED: bool =
    matches!(option_env!("N0_DAEMON_PACKAGED"), Some(value) if matches!(value.as_bytes(), b"1"));

/// The users a daemon is installed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, derive_more::Display)]
pub enum Scope {
    /// All users, with the daemon started at boot and managed only by root or an administrator.
    #[display("system")]
    System,
    /// The current user, with the daemon started at login.
    #[display("user")]
    User,
}

impl Scope {
    /// Both scopes, system first.
    pub const ALL: [Scope; 2] = [Scope::System, Scope::User];

    /// Parses a value of [`SCOPE_ENV`], as `Display` writes it.
    pub(crate) fn from_env_value(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|scope| scope.to_string() == value)
    }

    /// Returns when a service in this scope starts: at `boot` or at `login`.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn starts_at(self) -> &'static str {
        match self {
            Scope::System => "boot",
            Scope::User => "login",
        }
    }
}

/// The scopes a daemon installs in.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(
    not(feature = "clap"),
    expect(dead_code, reason = "only the commands pick a default scope")
)]
pub(crate) enum Scopes {
    /// The daemon installs in both scopes, and a command without a flag uses this one.
    Both(Scope),
    /// The daemon installs only in this scope.
    Only(Scope),
}

/// A program that installs itself as a service, and runs as one.
///
/// Its name is also used for the installed binary, the service, the data
/// directory and the log file. A system service runs as root on Linux and
/// macOS, and as the account `NT SERVICE\<name>` on Windows. The install and
/// control methods block, so async code runs them in `spawn_blocking`.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each bool is a separate builder option"
)]
pub struct Daemon {
    pub(crate) name: String,
    pub(crate) label: Option<String>,
    pub(crate) bundle_identifier: Option<String>,
    pub(crate) display_name: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) scopes: Scopes,
    pub(crate) after: Vec<String>,
    pub(crate) windows_firewall: bool,
    pub(crate) sandbox: bool,
    pub(crate) dynamic_user: bool,
    pub(crate) has_cache: bool,
    pub(crate) start_record: bool,
    pub(crate) in_place: bool,
    pub(crate) override_foreign: bool,
    pub(crate) legacy_marker: Option<String>,
}

impl Daemon {
    /// Creates a daemon called `name`, of ASCII letters, digits, `.`, `_` and `-`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            label: None,
            bundle_identifier: None,
            display_name: None,
            description: None,
            version: None,
            args: Vec::new(),
            env: Vec::new(),
            scopes: Scopes::Both(Scope::User),
            after: Vec::new(),
            windows_firewall: false,
            sandbox: false,
            dynamic_user: false,
            has_cache: false,
            start_record: false,
            in_place: IS_PACKAGED,
            override_foreign: false,
            legacy_marker: None,
        }
    }

    /// Sets the launchd label, such as `computer.n0.pigeons`. Defaults to the name.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Sets the name Windows shows for the service, such as `Iroh Share`. Defaults to the name.
    ///
    /// An install replaces a sign-in entry of the same name, such as an older
    /// release's.
    #[must_use]
    pub fn display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    /// Ties the macOS service to the app bundle `id`, so Login Items show the app's name and icon.
    ///
    /// Defaults to the launchd label.
    #[must_use]
    pub fn bundle_identifier(mut self, id: impl Into<String>) -> Self {
        self.bundle_identifier = Some(id.into());
        self
    }

    /// Sets the version, for install plans and the [start record](Daemon::start_record).
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Sets the one-line description the service manager shows.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Adds an argument to the service's command line.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Adds arguments to the service's command line.
    #[must_use]
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets an environment variable for the service.
    ///
    /// Windows starts a user daemon at sign-in without the variable, and
    /// [`Daemon::serve`] then starts the daemon again with the variable set.
    #[must_use]
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Sets the scope a command uses when none is given. Defaults to [`Scope::User`].
    ///
    /// Root on Linux and macOS always defaults to [`Scope::System`].
    #[must_use]
    pub fn default_scope(mut self, scope: Scope) -> Self {
        self.scopes = Scopes::Both(scope);
        self
    }

    /// Installs the daemon only in `scope`, in place of [`Daemon::default_scope`].
    ///
    /// The other scope then fails with [`Error::WrongScope`], and `status` skips it.
    #[must_use]
    pub fn only_scope(mut self, scope: Scope) -> Self {
        self.scopes = Scopes::Only(scope);
        self
    }

    /// Starts the system service after the unit `name`, such as `sshd` or `time-sync.target`.
    ///
    /// A name without a suffix gets `.service`. Other platforms have no order.
    #[must_use]
    pub fn start_after(mut self, name: impl Into<String>) -> Self {
        self.after.push(name.into());
        self
    }

    /// Adds Windows Firewall rules for the system service's UDP and HTTPS traffic.
    #[must_use]
    pub fn windows_firewall(mut self, enabled: bool) -> Self {
        self.windows_firewall = enabled;
        self
    }

    /// Runs the Linux system service in a systemd sandbox.
    ///
    /// The file system is then read-only for it, except its data and cache
    /// directories and a private `/tmp`. It sees no home directories. A daemon
    /// reading files such as SSH keys must not use it. As root, unless
    /// [`Daemon::dynamic_user`] is set, it can still change the system through
    /// other services' sockets. Its only capability is to bind ports below 1024.
    #[must_use]
    pub fn sandbox(mut self, enabled: bool) -> Self {
        self.sandbox = enabled;
        self
    }

    /// Runs the Linux system service as a temporary user systemd creates, and not as root.
    ///
    /// Its binary and config files must be readable by every user. Only root
    /// and the service can read its data directory, in `/var/lib/private`.
    #[must_use]
    pub fn dynamic_user(mut self, enabled: bool) -> Self {
        self.dynamic_user = enabled;
        self
    }

    /// Gives the daemon a cache directory, in [`Dirs::cache`].
    ///
    /// Every uninstall deletes the cache.
    #[must_use]
    pub fn cache(mut self, enabled: bool) -> Self {
        self.has_cache = enabled;
        self
    }

    /// Lets the service record its version and arguments when it starts, for `status` to show.
    ///
    /// [`Daemon::serve`] writes the record.
    #[must_use]
    pub fn start_record(mut self, enabled: bool) -> Self {
        self.start_record = enabled;
        self
    }

    /// Runs the service from this binary where it is.
    ///
    /// A system service then needs a binary only root can change: on Windows,
    /// only [`Paths::binary`]. A build with `N0_DAEMON_PACKAGED=1` runs in
    /// place by default.
    #[must_use]
    pub fn in_place(mut self, enabled: bool) -> Self {
        self.in_place = enabled;
        self
    }

    /// Replaces a service of the daemon's name from elsewhere, such as a package's.
    ///
    /// On systemd, the unit in `/etc` then takes precedence over the package's
    /// until an uninstall.
    #[must_use]
    pub fn override_foreign(mut self, enabled: bool) -> Self {
        self.override_foreign = enabled;
        self
    }

    /// Treats a service as n0-daemon's if its definition contains `marker`.
    ///
    /// `install` then replaces such a service, for example an older release's,
    /// and `uninstall` removes it.
    #[must_use]
    pub fn legacy_marker(mut self, marker: impl Into<String>) -> Self {
        self.legacy_marker = Some(marker.into());
        self
    }

    /// Returns whether n0-daemon or the app's older install code wrote `definition`.
    pub(crate) fn is_own_definition(&self, definition: &str) -> bool {
        let marker = self.legacy_marker.as_deref();
        definition.contains(SCOPE_ENV) || marker.is_some_and(|marker| definition.contains(marker))
    }

    /// Returns the name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the directories for the daemon's data and configuration in `scope`.
    ///
    /// # Errors
    ///
    /// If the daemon fails [`Daemon::validate`] or a user directory is unknown.
    pub fn dirs(&self, scope: Scope) -> Result<Dirs, Error> {
        self.paths(scope).map(|paths| paths.dirs)
    }

    /// Returns the default user directories for the user with the home directory `home`.
    ///
    /// # Errors
    ///
    /// If the daemon fails [`Daemon::validate`].
    pub fn user_dirs_in(&self, home: &Path) -> Result<Dirs, Error> {
        self.validate()?;
        self.check_scope(Scope::User)?;
        Dirs::user_in(self, home)
    }

    /// Returns where the daemon's files go in `scope`.
    ///
    /// # Errors
    ///
    /// If the daemon fails [`Daemon::validate`], a user directory is unknown,
    /// or a path holds a control character.
    pub fn paths(&self, scope: Scope) -> Result<Paths, Error> {
        self.validate()?;
        self.check_scope(scope)?;
        let paths = Paths::new(self, scope)?;
        paths.check()?;
        Ok(paths)
    }

    /// Returns the plan to install this binary as a service in `scope`, or to update it.
    ///
    /// The service runs a copy in [`Paths::binary`] unless it runs
    /// [in place](Daemon::in_place), and an install over an existing one
    /// replaces the binary and definition and restarts the service. This needs
    /// no rights, and the plan changes nothing until [`Plan::apply`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::ManagerUnavailable`] without a running service manager.
    pub fn install_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::install(self.installable_target(scope)?, false)
    }

    /// Returns the plan to install the service in `scope` by hand, with [`Plan::script`].
    ///
    /// This needs neither rights nor a running service manager.
    #[cfg(feature = "clap")]
    pub(crate) fn manual_install_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::install(self.target(scope)?, true)
    }

    /// Returns the service definition of `scope` for a binary at `binary`, such as a package's.
    ///
    /// Its other paths are this machine's. The result is `None` where the scope
    /// has no definition file, as on Windows.
    ///
    /// # Errors
    ///
    /// If the daemon fails [`Daemon::validate`], or `binary` is not an absolute
    /// path or holds a control character.
    pub fn definition(&self, scope: Scope, binary: &Path) -> Result<Option<String>, Error> {
        if !binary.is_absolute() {
            return Err(e!(Error::RelativePath {
                path: binary.to_path_buf()
            }));
        }
        let mut target = self.target(scope)?;
        target.paths.binary = binary.to_path_buf();
        target.paths.check()?;
        target.manager.definition(&target)
    }

    /// Returns the plan to remove the service and its binary from `scope`, but not its data.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotInstalled`] if nothing is installed in `scope`.
    pub fn uninstall_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::uninstall(self.installable_target(scope)?, false)
    }

    /// Returns the plan to remove the service, its binary, data and log from `scope`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotInstalled`] if neither the service nor its data is
    /// in `scope`.
    pub fn purge_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::uninstall(self.installable_target(scope)?, true)
    }

    /// Starts the installed service.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotInstalled`], [`Error::NotPrivileged`], or
    /// [`Error::EarlyExit`] if the service stops right after it starts.
    pub fn start(&self, scope: Scope) -> Result<(), Error> {
        let target = self.controlled_target(scope)?;
        target.manager.start(&target)?;
        target.check_start()
    }

    /// Stops the installed service until the next start, or until the machine restarts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotInstalled`] or [`Error::NotPrivileged`].
    pub fn stop(&self, scope: Scope) -> Result<(), Error> {
        let target = self.controlled_target(scope)?;
        target.manager.stop(&target)
    }

    /// Restarts the installed service.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotInstalled`], [`Error::NotPrivileged`], or
    /// [`Error::EarlyExit`] if the service stops right after it starts.
    pub fn restart(&self, scope: Scope) -> Result<(), Error> {
        let target = self.controlled_target(scope)?;
        target.manager.restart(&target)?;
        target.check_start()
    }

    /// Asks the service manager about the service in `scope`.
    pub fn status(&self, scope: Scope) -> Status {
        let target = self.target(scope);
        let target = target
            .inspect_err(|err| debug!(%scope, %err, "cannot determine the paths"))
            .ok();
        let observation = target.as_ref().map_or(RunState::Unknown.into(), |target| {
            target.manager.observe(target)
        });
        let state = observation.install_state();
        let record = target.as_ref().and_then(Target::record);
        let mut paths = target.map(|target| target.paths);
        if let Some(paths) = &mut paths {
            if let Some(binary) = observation.binary {
                paths.binary = binary;
            }
            paths.definition = observation.definition.or(paths.definition.take());
        }
        Status {
            scope,
            state,
            pid: observation.pid,
            since: observation.since,
            version: record.as_ref().and_then(|record| record.version.clone()),
            args: record.map(|record| record.args),
            paths,
        }
    }

    /// Prints the service's log, the last `lines` lines if given, and with `follow` keeps printing.
    ///
    /// # Errors
    ///
    /// If the service manager does not run, or the log cannot be read.
    pub fn print_logs(
        &self,
        scope: Scope,
        lines: Option<usize>,
        follow: bool,
    ) -> Result<(), Error> {
        let target = self.target(scope)?;
        target.manager.check_reachable(&target)?;
        target.manager.print_logs(&target, lines, follow)
    }

    /// Checks that the service manager of `scope` runs, and that this process can reach it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ManagerUnavailable`] without a running service manager.
    pub fn check_reachable(&self, scope: Scope) -> Result<(), Error> {
        let target = self.target(scope)?;
        target.manager.check_reachable(&target)
    }

    /// Runs `main` as the daemon, and returns its result.
    ///
    /// The service's command runs this in a tokio runtime with IO and time. The
    /// shutdown token of the [`DaemonCtx`] is cancelled when the service stops,
    /// or on SIGTERM or Ctrl-C. A Windows service writes its standard output and
    /// error to the log file. A Windows user daemon started at sign-in starts
    /// itself again without a window, and this process exits.
    ///
    /// # Errors
    ///
    /// Returns the error of `main`, or an error if the daemon fails
    /// [`Daemon::validate`].
    pub async fn serve<F, Fut, T, E>(&self, main: F) -> Result<T, E>
    where
        F: FnOnce(DaemonCtx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>>,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        self.validate()?;
        serve::serve(self, main).await
    }

    /// Checks that the name, label, texts and environment fit into a service definition.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidName`] or [`Error::InvalidText`] for the first
    /// value a definition cannot hold.
    pub fn validate(&self) -> Result<(), Error> {
        let names = std::iter::once((&self.name, 64))
            .chain(self.label.iter().map(|label| (label, 128)))
            .chain(self.bundle_identifier.iter().map(|id| (id, 128)))
            .chain(self.after.iter().map(|name| (name, 128)));
        for (name, max_len) in names {
            let is_plain = name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
                && name.len() <= max_len
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
            if !is_plain {
                return Err(e!(Error::InvalidName { name: name.clone() }));
            }
        }
        // PowerShell's Remove-ItemProperty reads wildcards in a Run value's name.
        if let Some(name) = self.display_name.as_ref().filter(|name| {
            name.is_empty()
                || name.chars().count() > 256
                || name.contains(['*', '?', '[', ']', '`'])
        }) {
            return Err(e!(Error::InvalidText { text: name.clone() }));
        }
        // A trailing backslash would continue a systemd line onto the next.
        if let Some(text) = self.description.as_ref().filter(|d| d.ends_with('\\')) {
            return Err(e!(Error::InvalidText { text: text.clone() }));
        }
        let texts = self
            .args
            .iter()
            .chain(self.env.iter().flat_map(|(k, v)| [k, v]))
            .chain(&self.description)
            .chain(&self.version)
            .chain(&self.label)
            .chain(&self.display_name);
        for text in texts {
            if text.chars().any(char::is_control) {
                return Err(e!(Error::InvalidText { text: text.clone() }));
            }
        }
        for (key, _) in &self.env {
            let key_is_valid = key
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !key_is_valid {
                return Err(e!(Error::InvalidText { text: key.clone() }));
            }
        }
        Ok(())
    }

    /// Returns whether an install left its own files in `scope`: a definition or a copy record.
    #[cfg(feature = "clap")]
    pub(crate) fn has_install_files(&self, scope: Scope) -> bool {
        self.target(scope).is_ok_and(|target| {
            let definition = target.paths.definition.as_deref();
            definition.is_some_and(Path::exists) || target.copy_record_file().exists()
        })
    }

    /// Returns the launchd label.
    #[cfg(any(target_os = "macos", feature = "clap"))]
    pub(crate) fn launchd_label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.name)
    }

    /// Returns the bundle identifier, or the launchd label when none is set.
    #[cfg(any(target_os = "macos", feature = "clap"))]
    pub(crate) fn bundle_identifier_or_label(&self) -> &str {
        self.bundle_identifier
            .as_deref()
            .unwrap_or(self.launchd_label())
    }

    /// Returns the display name, or the name when none is set.
    #[cfg(any(windows, feature = "clap"))]
    pub(crate) fn display_name_or_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
    }

    /// Returns the description, or the name when none is set.
    #[cfg(any(target_os = "linux", windows, feature = "clap"))]
    pub(crate) fn description_or_name(&self) -> &str {
        self.description.as_deref().unwrap_or(&self.name)
    }

    /// Checks that the daemon installs in `scope`.
    pub(crate) fn check_scope(&self, scope: Scope) -> Result<(), Error> {
        match self.scopes {
            Scopes::Only(only) if only != scope => Err(e!(Error::WrongScope {
                name: self.name.clone(),
                scope: only
            })),
            _ => Ok(()),
        }
    }

    /// Returns this daemon in `scope`, with its paths and service manager there.
    pub(crate) fn target(&self, scope: Scope) -> Result<Target<'_>, Error> {
        Ok(Target {
            daemon: self,
            scope,
            paths: self.paths(scope)?,
            manager: manager::for_scope(scope)?,
        })
    }

    /// Returns the target of a plan, if its service manager can install the service.
    fn installable_target(&self, scope: Scope) -> Result<Target<'_>, Error> {
        // Root cannot plan a user service, and the service manager's error would not say why.
        if scope == Scope::User {
            privilege::check(scope)?;
        }
        let target = self.target(scope)?;
        target.manager.check_installable(&target)?;
        Ok(target)
    }

    /// Returns the target of a start, stop or restart, if this process has the rights.
    fn controlled_target(&self, scope: Scope) -> Result<Target<'_>, Error> {
        privilege::check(scope)?;
        let target = self.target(scope)?;
        target.manager.check_reachable(&target)?;
        if target.manager.state(&target) == RunState::NotInstalled {
            return Err(e!(Error::NotInstalled {
                name: self.name.clone(),
                scope
            }));
        }
        Ok(target)
    }
}

/// A daemon in a scope, with the paths of its files there and the service manager it uses.
#[derive(Debug, Clone)]
pub(crate) struct Target<'a> {
    pub(crate) daemon: &'a Daemon,
    pub(crate) scope: Scope,
    pub(crate) paths: Paths,
    pub(crate) manager: &'static dyn ServiceManager,
}

impl Target<'_> {
    /// Checks that the service keeps running for a moment after a start.
    pub(crate) fn check_start(&self) -> Result<(), Error> {
        let started = Instant::now();
        loop {
            if let RunState::Failed | RunState::Stopped = self.manager.state(self) {
                return Err(e!(Error::EarlyExit {
                    name: self.daemon.name.clone()
                }));
            }
            if started.elapsed() >= START_CHECK_TIME {
                return Ok(());
            }
            thread::sleep(START_CHECK_INTERVAL);
        }
    }

    /// Returns the file holding the start record.
    pub(crate) fn record_file(&self) -> PathBuf {
        Record::path(self.daemon, &self.paths)
    }

    /// Returns the file an install writes when it copies the binary into place.
    pub(crate) fn copy_record_file(&self) -> PathBuf {
        self.paths
            .dirs
            .data
            .join(format!("{}.copied", self.daemon.name))
    }

    /// Returns the command the service runs, quoted for the user to read.
    pub(crate) fn command_text(&self) -> String {
        let binary = self.paths.binary.to_string_lossy();
        let args = self.daemon.args.iter().map(String::as_str);
        script::command_line(std::iter::once(binary.as_ref()).chain(args))
    }

    /// Returns where an install copied the binary, from its copy record.
    pub(crate) fn binary_copy(&self) -> Option<&Path> {
        let text = std::fs::read_to_string(self.copy_record_file()).ok()?;
        let recorded = Path::new(text.trim_end());
        // The service can write the record, so it only picks a place an install copies to.
        let places = std::iter::once(&self.paths.binary).chain(&self.paths.fallback_binary);
        places
            .map(PathBuf::as_path)
            .find(|place| *place == recorded)
    }

    /// Returns the start record, if the daemon keeps one.
    pub(crate) fn record(&self) -> Option<Record> {
        Record::read(self.daemon, &self.paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn definition_runs_the_given_binary() {
        let daemon = Daemon::new("hello").arg("run");

        let unit = daemon
            .definition(Scope::System, Path::new("/usr/bin/hello"))
            .unwrap()
            .unwrap();

        assert!(unit.contains("ExecStart=/usr/bin/hello run\n"), "{unit}");
        let newline = daemon.definition(Scope::System, Path::new("/usr/bin/a\nb"));
        assert!(matches!(newline, Err(Error::InvalidText { .. })));
        let relative = daemon.definition(Scope::System, Path::new("bin/hello"));
        assert!(matches!(relative, Err(Error::RelativePath { .. })));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn user_dirs_in_a_home_are_the_defaults() {
        let home = Path::new("/home/pigeon");

        let dirs = Daemon::new("hello").cache(true).user_dirs_in(home).unwrap();

        let (data, config, cache) = if cfg!(target_os = "macos") {
            let data = "Library/Application Support/hello";
            (data, data, "Library/Caches/hello")
        } else if cfg!(windows) {
            (
                r"AppData\Local\hello",
                r"AppData\Roaming\hello",
                r"AppData\Local\hello\cache",
            )
        } else {
            (".local/state/hello", ".config/hello", ".cache/hello")
        };
        let expected = Dirs {
            data: home.join(data),
            config: home.join(config),
            cache: Some(home.join(cache)),
        };
        assert_eq!(dirs, expected);
    }

    #[test]
    fn only_scope_refuses_the_other_scope() {
        let daemon = Daemon::new("hello").only_scope(Scope::User);

        let system = daemon.paths(Scope::System);

        assert!(matches!(
            system,
            Err(Error::WrongScope {
                scope: Scope::User,
                ..
            })
        ));
        assert!(daemon.check_scope(Scope::User).is_ok());
    }

    #[test]
    fn scope_round_trips_through_its_variable_value() {
        for scope in Scope::ALL {
            assert_eq!(Scope::from_env_value(&scope.to_string()), Some(scope));
        }
        assert_eq!(Scope::from_env_value("root"), None);
    }

    #[test]
    fn validate_accepts_a_plain_daemon() {
        Daemon::new("pigeons")
            .args(["roost", "--relay-url", "https://relay.example.com/?a=1&b=2"])
            .env("RUST_LOG", "info,iroh=warn")
            .display_name("Iroh Share's app (beta)")
            .validate()
            .unwrap();
    }

    #[test]
    fn validate_rejects_names_that_cannot_name_a_file() {
        let names = [
            "",
            "-flag",
            "a/b",
            "a b",
            "pigeons\n",
            "..",
            &"a".repeat(65),
        ]
        .map(Daemon::new);
        let labels = [
            Daemon::new("a").label("../../etc/x"),
            Daemon::new("a").bundle_identifier("computer.n0.a/b"),
        ];

        for daemon in names.into_iter().chain(labels) {
            let err = daemon.validate().unwrap_err();
            assert!(
                matches!(err, Error::InvalidName { .. }),
                "{daemon:?}: {err}"
            );
        }
    }

    #[test]
    fn validate_rejects_text_a_definition_cannot_hold() {
        let display_names =
            ["", "A*", "a\nb", &"a".repeat(257)].map(|name| Daemon::new("a").display_name(name));
        let texts = [
            Daemon::new("a").arg("x\ny"),
            Daemon::new("a").env("A=B", "c"),
            Daemon::new("a").description("ends in \\"),
        ];

        for daemon in display_names.into_iter().chain(texts) {
            let err = daemon.validate().unwrap_err();
            assert!(
                matches!(err, Error::InvalidText { .. }),
                "{daemon:?}: {err}"
            );
        }
    }
}
