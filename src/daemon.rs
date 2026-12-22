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
    Dirs, Error, Paths, Plan, RunState, Status, files,
    manager::{self, ServiceManager},
    privilege,
    record::Record,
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
    matches!(option_env!("N0_DAEMON_PACKAGED"), Some(value) if !value.is_empty());

/// The users a daemon is installed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, derive_more::Display)]
pub enum Scope {
    /// All users, with the daemon started at boot.
    ///
    /// Only root or an administrator can manage the daemon.
    #[display("system")]
    System,
    /// The current user, with the daemon started at login.
    #[display("user")]
    User,
}

impl Scope {
    /// Both scopes, system first.
    pub const ALL: [Scope; 2] = [Scope::System, Scope::User];

    /// Returns the value of [`SCOPE_ENV`] for this scope.
    pub(crate) fn as_env_value(self) -> &'static str {
        match self {
            Scope::System => "system",
            Scope::User => "user",
        }
    }

    /// Parses a value of [`SCOPE_ENV`].
    pub(crate) fn from_env_value(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_env_value() == value)
    }
}

/// A program that installs itself as a service, and runs as one.
///
/// The name is used for the installed binary, the service, its data directory
/// and its log file. The arguments are what the service manager passes to the
/// binary when it starts the service.
///
/// A system service runs as root on Linux and macOS, and as the virtual
/// account `NT SERVICE\<name>` on Windows. With [`Daemon::dynamic_user`], the
/// Linux system service runs as a temporary user. A user service runs as the
/// user.
///
/// The methods that install and control the service block while they wait for
/// the service manager, so async code calls them through
/// `tokio::task::spawn_blocking`.
///
/// # Examples
///
/// ```no_run
/// use n0_daemon::{Daemon, Scope};
///
/// let daemon = Daemon::new("pigeons")
///     .description("carrier pigeons for your SSH connections")
///     .args(["roost", "--ssh-port", "22"])
///     .env("RUST_LOG", "info");
/// let plan = daemon.install_plan(Scope::System)?;
/// println!("{plan}");
/// if n0_daemon::confirm("Continue?")? {
///     plan.apply()?;
/// }
/// # Ok::<(), n0_daemon::Error>(())
/// ```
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
    pub(crate) default_scope: Scope,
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
    /// Creates a daemon called `name`.
    ///
    /// The name may hold ASCII letters, digits, `.`, `_` and `-`.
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
            default_scope: Scope::User,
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
    /// The Services app shows it for the system service, and it names the user
    /// service's sign-in entry. An install replaces an entry of the same name,
    /// such as an older release's. Other platforms ignore it.
    #[must_use]
    pub fn display_name(mut self, name: impl Into<String>) -> Self {
        self.display_name = Some(name.into());
        self
    }

    /// Ties the macOS service to the app bundle with the identifier `id`.
    ///
    /// System Settings then shows the app's name and icon for the service in
    /// Login Items. Other platforms ignore it.
    #[must_use]
    pub fn bundle_identifier(mut self, id: impl Into<String>) -> Self {
        self.bundle_identifier = Some(id.into());
        self
    }

    /// Sets the version, for install plans and the [start record](Daemon::start_record).
    ///
    /// Pass `env!("CARGO_PKG_VERSION")`.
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
    /// Windows starts a user daemon at sign-in without the variable. The daemon
    /// then starts itself again with it, in [`Daemon::serve`].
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
        self.default_scope = scope;
        self
    }

    /// Starts the system service after the service `name`, such as `sshd`.
    ///
    /// systemd starts the unit after `<name>.service`, or after `name` if it
    /// has a suffix such as `.target`. launchd and Windows have no order, and
    /// user services ignore the setting. A Windows service starts after the
    /// other automatic services.
    #[must_use]
    pub fn after(mut self, name: impl Into<String>) -> Self {
        self.after.push(name.into());
        self
    }

    /// Adds Windows Firewall rules for the system service's UDP and HTTPS traffic.
    ///
    /// Without them, Windows blocks inbound UDP, and direct connections through
    /// hole punching need it.
    #[must_use]
    pub fn windows_firewall(mut self, enabled: bool) -> Self {
        self.windows_firewall = enabled;
        self
    }

    /// Runs the Linux system service in a systemd sandbox.
    ///
    /// The service can then write only its data directory, and its cache
    /// directory with [`Daemon::cache`]. It still runs as root, unless
    /// [`Daemon::dynamic_user`] is set. In the sandbox it:
    ///
    /// - cannot gain privileges
    /// - sees no home directories
    /// - has no capabilities except to bind low ports
    /// - cannot change the kernel or the rest of the system
    ///
    /// A daemon that reads files in `/root` or `/home`, such as SSH keys, must
    /// not enable the sandbox. Other platforms and user services ignore it.
    #[must_use]
    pub fn sandbox(mut self, enabled: bool) -> Self {
        self.sandbox = enabled;
        self
    }

    /// Runs the Linux system service as a temporary user, and not as root.
    ///
    /// systemd creates the user each time the service starts, as with
    /// `DynamicUser=yes`. The service can still bind ports below 1024. Its
    /// binary and config files must be readable by every user.
    ///
    /// The data directory is then in `/var/lib/private`, and `/var/lib/<name>`
    /// links to it. Only root and the service can read it, so `status` and
    /// plans without root rights do not see the files in it. Other platforms
    /// and user services ignore the setting.
    #[must_use]
    pub fn dynamic_user(mut self, enabled: bool) -> Self {
        self.dynamic_user = enabled;
        self
    }

    /// Gives the daemon a cache directory, in [`Dirs::cache`].
    ///
    /// Every uninstall deletes the cache. Keep the files the daemon needs in the
    /// data directory. systemd creates the cache for the Linux system service,
    /// and keeps it writable in the [sandbox](Daemon::sandbox).
    #[must_use]
    pub fn cache(mut self, enabled: bool) -> Self {
        self.has_cache = enabled;
        self
    }

    /// Lets the service record its version and arguments when it starts, for `status` to show.
    ///
    /// [`Daemon::serve`] writes the record to `<name>.record` in the data
    /// directory. An install plan then also names the version it replaces,
    /// and the arguments it changes.
    #[must_use]
    pub fn start_record(mut self, enabled: bool) -> Self {
        self.start_record = enabled;
        self
    }

    /// Runs the service from this binary where it is.
    ///
    /// A system service then needs a binary only root can change. On Windows
    /// that is only the binary in [`Paths::binary`]. A package builds with
    /// `N0_DAEMON_PACKAGED=1`, and such a build runs in place by default.
    #[must_use]
    pub fn in_place(mut self, enabled: bool) -> Self {
        self.in_place = enabled;
        self
    }

    /// Replaces a service of the daemon's name from elsewhere, such as a package's.
    ///
    /// A systemd unit in `/etc` then takes precedence over the package's unit,
    /// until an uninstall removes it. On Windows the service runs this binary
    /// from then on.
    #[must_use]
    pub fn override_foreign(mut self, enabled: bool) -> Self {
        self.override_foreign = enabled;
        self
    }

    /// Treats a service as n0-daemon's if its definition contains `marker`.
    ///
    /// Use it when an app moves to n0-daemon from its own install code. Pass a
    /// text all the old definitions contain. `install` then replaces the old
    /// service, and `uninstall` removes it.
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

    /// Returns the scope a command uses when none is given.
    #[must_use]
    pub fn scope_or_default(&self, scope: Option<Scope>) -> Scope {
        // Root cannot manage a user service, so a root login gets the system scope.
        let default = if cfg!(unix) && privilege::is_elevated() {
            Scope::System
        } else {
            self.default_scope
        };
        scope.unwrap_or(default)
    }

    /// Returns the directories for the daemon's data and configuration in `scope`.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon fails [`Daemon::validate`], or a user
    /// directory is unknown.
    pub fn dirs(&self, scope: Scope) -> Result<Dirs, Error> {
        self.paths(scope).map(|paths| paths.dirs)
    }

    /// Returns the user directories for the user with the home directory `home`.
    ///
    /// They are the defaults, because the environment of another user is
    /// unknown. Under sudo, a command can use this to find the config of the
    /// user who started it.
    ///
    /// # Errors
    ///
    /// If the daemon fails [`Daemon::validate`].
    pub fn user_dirs_in(&self, home: &Path) -> Result<Dirs, Error> {
        self.validate()?;
        Dirs::user_in(self, home)
    }

    /// Returns where the daemon's files go in `scope`.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon fails [`Daemon::validate`], a user
    /// directory is unknown, or a path holds a control character.
    pub fn paths(&self, scope: Scope) -> Result<Paths, Error> {
        self.validate()?;
        let paths = Paths::new(self, scope)?;
        for path in [paths.definition.as_ref(), paths.log_file.as_ref()]
            .into_iter()
            .flatten()
            .chain(paths.dirs.cache.as_ref())
            .chain([&paths.binary, &paths.dirs.data, &paths.dirs.config])
        {
            files::check_path(path)?;
        }
        Ok(paths)
    }

    /// Returns the plan to install this binary as a service in `scope`.
    ///
    /// The service runs a copy in [`Paths::binary`], unless the daemon runs
    /// [in place](Daemon::in_place). An install over an existing one replaces
    /// its binary and definition, and restarts the service. So `install` from a
    /// newer binary updates the daemon. The plan itself changes nothing and
    /// needs no rights, so an app can show it before it asks for them.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ManagerUnavailable`] if the service manager does not
    /// run, as on Linux without systemd.
    pub fn install_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::install(self.installable_target(scope)?, false)
    }

    /// Returns the plan to install the service in `scope` by hand.
    ///
    /// The service runs the same binary as with [`Daemon::install_plan`]. The
    /// plan itself changes nothing, and needs neither rights nor a running
    /// service manager. [`Plan::script`] returns its commands.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InsecureDirectory`] if a system service would run a
    /// binary a user other than root can replace.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use n0_daemon::{Daemon, Scope};
    ///
    /// let plan = Daemon::new("hello").manual_install_plan(Scope::User)?;
    /// print!("{}", plan.script());
    /// # Ok::<(), n0_daemon::Error>(())
    /// ```
    pub fn manual_install_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::install(self.target(scope)?, true)
    }

    /// Returns the service definition of `scope` for a binary at `binary`, such as a package's.
    ///
    /// The binary need not exist yet, and an installed service does not change
    /// the definition. The definition still holds this machine's paths, such as
    /// the home directory in the log path of a macOS user service. A sandboxed
    /// systemd unit allows the system calls of the running binary's
    /// architecture. The result is `None` if the scope has no definition file,
    /// as on Windows.
    ///
    /// # Errors
    ///
    /// Returns an error if the daemon fails [`Daemon::validate`], or if
    /// `binary` is not an absolute path or holds a control character.
    pub fn definition(&self, scope: Scope, binary: &Path) -> Result<Option<String>, Error> {
        files::check_path(binary)?;
        if !binary.is_absolute() {
            return Err(e!(Error::RelativePath {
                path: binary.to_path_buf()
            }));
        }
        let mut target = self.target(scope)?;
        target.paths.binary = binary.to_path_buf();
        target.manager.definition(&target)
    }

    /// Returns the plan to remove the service and its binary from `scope`.
    ///
    /// The data directory stays.
    ///
    /// # Errors
    ///
    /// Returns an error if nothing is installed in `scope`.
    pub fn uninstall_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::uninstall(self.installable_target(scope)?, false)
    }

    /// Returns the plan to remove the service, its binary, data and log from `scope`.
    ///
    /// # Errors
    ///
    /// Returns an error if neither the service nor its data is in `scope`.
    pub fn purge_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::uninstall(self.installable_target(scope)?, true)
    }

    /// Starts the installed service.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotInstalled`] if the service manager does not know the
    /// service, [`Error::NotPrivileged`] if this process lacks the rights for
    /// `scope`, and [`Error::EarlyExit`] if the service stops right after it
    /// starts.
    pub fn start(&self, scope: Scope) -> Result<(), Error> {
        let target = self.controlled_target(scope)?;
        target.manager.start(&target)?;
        target.check_start()
    }

    /// Stops the installed service until the next start, or until the machine restarts.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotInstalled`] if the service manager does not know the
    /// service, and [`Error::NotPrivileged`] if this process lacks the rights
    /// for `scope`.
    pub fn stop(&self, scope: Scope) -> Result<(), Error> {
        let target = self.controlled_target(scope)?;
        target.manager.stop(&target)
    }

    /// Restarts the installed service.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotInstalled`] if the service manager does not know the
    /// service, [`Error::NotPrivileged`] if this process lacks the rights for
    /// `scope`, and [`Error::EarlyExit`] if the service stops right after it
    /// starts.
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

    /// Writes the service's log to standard output.
    ///
    /// With `lines`, it starts at the last lines. With `follow`, it keeps
    /// writing new lines.
    ///
    /// # Errors
    ///
    /// Returns an error if the service manager does not run, or if the log
    /// cannot be read.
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
    /// Plans, start, stop, restart and logs check this too. An app can check
    /// first, to offer the service only where the service manager runs.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ManagerUnavailable`] if the service manager does not
    /// run, as on Linux without systemd.
    pub fn check_reachable(&self, scope: Scope) -> Result<(), Error> {
        let target = self.target(scope)?;
        target.manager.check_reachable(&target)
    }

    /// Runs `main` as the daemon, and returns its result.
    ///
    /// Call this from the command the service starts with. `main` gets a
    /// [`DaemonCtx`]. Its shutdown token is cancelled when the service manager
    /// stops the service, or on SIGTERM or Ctrl-C. In a terminal it behaves the
    /// same, so the daemon can also run in the foreground.
    ///
    /// It needs a tokio runtime with IO and time enabled. A Windows service has
    /// no console, so it sends standard output and error to the log file. At
    /// sign-in, Windows starts a user daemon without its environment, and in a
    /// console window unless the app's manifest turns that off. Then `serve`
    /// starts the daemon again without a window, and exits.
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
    /// Install plans and [`Daemon::serve`] check this too. A unit test of the
    /// app can call it to catch a mistake early.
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
    #[cfg(target_os = "macos")]
    pub(crate) fn launchd_label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.name)
    }

    /// Returns the display name, or the name when none is set.
    #[cfg(any(windows, feature = "clap"))]
    pub(crate) fn display_name_or_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
    }

    /// Returns the description, or the name when none is set.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn description_or_name(&self) -> &str {
        self.description.as_deref().unwrap_or(&self.name)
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
    ///
    /// A service manager counts a start once the process runs, so a crash at
    /// startup would pass for a start.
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
    ///
    /// An uninstall removes only a binary an install copied, and keeps one that
    /// an install script or package put there.
    pub(crate) fn copy_record_file(&self) -> PathBuf {
        self.paths
            .dirs
            .data
            .join(format!("{}.copied", self.daemon.name))
    }

    /// Returns the command the service runs, quoted for the user to read.
    pub(crate) fn command_text(&self) -> String {
        let binary = self.paths.binary.to_string_lossy();
        words_text(
            std::iter::once(binary.as_ref()).chain(self.daemon.args.iter().map(String::as_str)),
        )
    }

    /// Returns the copy of the binary an install made, as its copy record names it.
    pub(crate) fn binary_copy(&self) -> Option<PathBuf> {
        let text = std::fs::read_to_string(self.copy_record_file()).ok()?;
        let path = PathBuf::from(text.strip_suffix('\n').unwrap_or(&text));
        // A damaged record must not name another program to remove.
        (path.file_name() == self.paths.binary.file_name()).then_some(path)
    }

    /// Returns the start record, if the daemon keeps one.
    pub(crate) fn record(&self) -> Option<Record> {
        Record::read(self.daemon, &self.paths)
    }
}

/// Returns words quoted and joined for the user to read.
pub(crate) fn words_text<'a>(words: impl IntoIterator<Item = &'a str>) -> String {
    words
        .into_iter()
        .map(|word| shell_escape::escape(word.into()).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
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
    fn validate_accepts_a_plain_daemon() {
        Daemon::new("pigeons")
            .args(["roost", "--relay-url", "https://relay.example.com/?a=1&b=2"])
            .env("RUST_LOG", "info,iroh=warn")
            .validate()
            .unwrap();
    }

    #[test]
    fn validate_rejects_names_that_cannot_name_a_file() {
        for name in [
            "",
            "-flag",
            "a/b",
            "a b",
            "pigeons\n",
            "..",
            &"a".repeat(65),
        ] {
            let err = Daemon::new(name).validate().unwrap_err();
            assert!(matches!(err, Error::InvalidName { .. }), "{name:?}: {err}");
        }
    }

    #[test]
    fn validate_rejects_control_characters_and_bad_keys() {
        let newline = Daemon::new("a").arg("x\ny").validate().unwrap_err();
        let key = Daemon::new("a").env("A=B", "c").validate().unwrap_err();

        assert!(matches!(newline, Error::InvalidText { .. }));
        assert!(matches!(key, Error::InvalidText { .. }));
    }

    #[test]
    fn validate_rejects_a_label_that_leaves_its_directory_and_a_trailing_backslash() {
        let label = Daemon::new("a")
            .label("../../etc/x")
            .validate()
            .unwrap_err();
        let bundle = Daemon::new("a")
            .bundle_identifier("computer.n0.a/b")
            .validate()
            .unwrap_err();
        let display_names = ["", "A*", "a\nb", &"a".repeat(257)]
            .map(|name| Daemon::new("a").display_name(name).validate());
        let description = Daemon::new("a")
            .description("ends in \\")
            .validate()
            .unwrap_err();

        assert!(matches!(label, Error::InvalidName { .. }));
        assert!(matches!(bundle, Error::InvalidName { .. }));
        for result in display_names {
            assert!(
                matches!(result, Err(Error::InvalidText { .. })),
                "{result:?}"
            );
        }
        Daemon::new("a")
            .display_name("Iroh Share's app (beta)")
            .validate()
            .unwrap();
        assert!(matches!(description, Error::InvalidText { .. }));
    }

    #[test]
    fn scope_env_value_round_trips() {
        for scope in Scope::ALL {
            assert_eq!(Scope::from_env_value(scope.as_env_value()), Some(scope));
        }
        assert_eq!(Scope::from_env_value("root"), None);
    }
}
