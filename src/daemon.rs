//! The description of a daemon and the scope it is installed in.

use std::{fs, future::Future, path::PathBuf};

use n0_error::e;

use crate::{
    Error, Layout, Plan, RunState, Status,
    manager::{self, ServiceManager},
    privilege,
    record::Record,
    serve::{self, DaemonCtx},
};

/// The environment variable that tells an installed daemon its scope.
pub(crate) const SCOPE_ENV: &str = "N0_DAEMON_SCOPE";

/// Who a daemon is installed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, derive_more::Display)]
pub enum Scope {
    /// Installed for all users and started at boot. Managing it needs root or administrator rights.
    #[display("system")]
    System,
    /// Installed for the current user and started at login.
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
/// account `NT SERVICE\<name>` on Windows. A user service runs as the user.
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
pub struct Daemon {
    pub(crate) name: String,
    pub(crate) label: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) version: Option<String>,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) default_scope: Scope,
    pub(crate) after: Vec<String>,
    pub(crate) windows_firewall: bool,
    pub(crate) sandbox: bool,
}

impl Daemon {
    /// Creates a daemon called `name`.
    ///
    /// The name may hold ASCII letters, digits, `.`, `_` and `-`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            label: None,
            description: None,
            version: None,
            args: Vec::new(),
            env: Vec::new(),
            default_scope: Scope::User,
            after: Vec::new(),
            windows_firewall: false,
            sandbox: false,
        }
    }

    /// Sets the launchd label, such as `computer.n0.pigeons`. Defaults to the name.
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Sets the version that `install` records and `status` shows.
    ///
    /// Pass `env!("CARGO_PKG_VERSION")`.
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Sets the one-line description the service manager shows.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Adds an argument the service is started with.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Adds arguments the service is started with.
    pub fn args(mut self, args: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets an environment variable for the service.
    ///
    /// A Windows user daemon gets it only when started hidden, so not at
    /// sign-in when its manifest sets the `detached` console allocation policy.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Sets the scope a command uses when none is given. Defaults to [`Scope::User`].
    pub fn default_scope(mut self, scope: Scope) -> Self {
        self.default_scope = scope;
        self
    }

    /// Starts the system service after the service `name`, such as `sshd`, where the
    /// service manager can.
    ///
    /// systemd starts the unit after `<name>.service`, or after `name` if it
    /// has a suffix such as `.target`. On Windows the service depends on
    /// `name` if it is installed. launchd has no order, and user services
    /// ignore it.
    pub fn after(mut self, name: impl Into<String>) -> Self {
        self.after.push(name.into());
        self
    }

    /// Adds Windows Firewall rules for the system service's UDP and HTTPS traffic.
    ///
    /// Without them, Windows blocks the inbound UDP that direct connections
    /// through hole punching need.
    pub fn windows_firewall(mut self, enabled: bool) -> Self {
        self.windows_firewall = enabled;
        self
    }

    /// Runs the Linux system service in a systemd sandbox, where it can only write its data
    /// directory.
    ///
    /// The service still runs as root, but it cannot gain privileges, sees no
    /// home directories, has no capabilities but binding low ports, and cannot
    /// change the kernel or the rest of the system. A daemon that reads files
    /// in `/root` or `/home`, such as SSH keys, must not enable it. Other
    /// platforms and user services ignore it.
    pub fn sandbox(mut self, enabled: bool) -> Self {
        self.sandbox = enabled;
        self
    }

    /// Returns the name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the scope a command uses when none is given.
    pub fn scope_or_default(&self, scope: Option<Scope>) -> Scope {
        scope.unwrap_or(self.default_scope)
    }

    /// Returns where the daemon's files go in `scope`.
    pub fn layout(&self, scope: Scope) -> Result<Layout, Error> {
        self.validate()?;
        Layout::new(self, scope)
    }

    /// Returns the steps that install this binary as a service in `scope`.
    ///
    /// Installing over an existing installation replaces its binary and
    /// definition and restarts it, so running `install` from a newer binary
    /// updates the daemon. Building the plan changes nothing and needs no
    /// rights, so it can be shown before asking for them.
    pub fn install_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::install(self.target(scope)?)
    }

    /// Returns the steps that remove the service and its binary from `scope`.
    ///
    /// The data directory is kept.
    ///
    /// # Errors
    ///
    /// If nothing is installed in `scope`.
    pub fn uninstall_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::uninstall(self.target(scope)?, false)
    }

    /// Returns the steps that remove the service, its binary, its data directory and its log
    /// file from `scope`.
    ///
    /// # Errors
    ///
    /// If neither the service nor its data is in `scope`.
    pub fn purge_plan(&self, scope: Scope) -> Result<Plan, Error> {
        Plan::uninstall(self.target(scope)?, true)
    }

    /// Starts the installed service.
    pub fn start(&self, scope: Scope) -> Result<(), Error> {
        let target = self.controlled_target(scope)?;
        target.manager.start(&target)
    }

    /// Stops the installed service until it is started again or the machine restarts.
    pub fn stop(&self, scope: Scope) -> Result<(), Error> {
        let target = self.controlled_target(scope)?;
        target.manager.stop(&target)
    }

    /// Restarts the installed service.
    pub fn restart(&self, scope: Scope) -> Result<(), Error> {
        let target = self.controlled_target(scope)?;
        target.manager.restart(&target)
    }

    /// Asks the service manager about the service in `scope`.
    pub fn status(&self, scope: Scope) -> Status {
        match self.target(scope) {
            Ok(target) => {
                let observation = target.manager.observe(&target);
                let record = target.record();
                Status {
                    scope,
                    state: observation.state,
                    pid: observation.pid,
                    since: observation.since,
                    version: record.as_ref().and_then(|record| record.version.clone()),
                    args: record.map(|record| record.args),
                    layout: Some(target.layout),
                }
            }
            Err(err) => {
                tracing::debug!("cannot determine the {scope} layout: {err}");
                Status {
                    scope,
                    state: RunState::Unknown,
                    pid: None,
                    since: None,
                    version: None,
                    args: None,
                    layout: None,
                }
            }
        }
    }

    /// Writes the service's log to standard output, from its last `lines` lines if set, and
    /// with `follow` keeps writing new lines.
    pub fn print_logs(
        &self,
        scope: Scope,
        lines: Option<usize>,
        follow: bool,
    ) -> Result<(), Error> {
        let target = self.target(scope)?;
        target.manager.print_logs(&target, lines, follow)
    }

    /// Runs `main` as the daemon, and returns its result.
    ///
    /// Call this from the command the service is started with. `main` gets a
    /// [`DaemonCtx`] whose shutdown token is cancelled when the service
    /// manager stops the service, or on SIGTERM or Ctrl-C. Run in a terminal,
    /// it behaves the same, so the daemon can also run in the foreground.
    ///
    /// It needs a tokio runtime with IO and time enabled. On Windows it
    /// connects to the service control manager when it started the process,
    /// and sends standard output and error to the log file, because a service
    /// has no console. A Windows user daemon that Windows started at sign-in
    /// starts a hidden copy of itself and exits the process, to close the
    /// console window Windows opened.
    pub async fn serve<F, Fut, T, E>(&self, main: F) -> Result<T, E>
    where
        F: FnOnce(DaemonCtx) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>>,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        serve::serve(self, main).await
    }

    /// Checks that the name, label, texts and environment fit into a service definition.
    ///
    /// Installing and serving check this too, so a unit test of the app can
    /// catch a mistake early.
    pub fn validate(&self) -> Result<(), Error> {
        let names = std::iter::once((&self.name, 64))
            .chain(self.label.iter().map(|label| (label, 128)))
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
            .chain(&self.label);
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

    /// Returns the launchd label.
    #[cfg(target_os = "macos")]
    pub(crate) fn launchd_label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.name)
    }

    /// Returns the description, or the name when none is set.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn description_or_name(&self) -> &str {
        self.description.as_deref().unwrap_or(&self.name)
    }

    /// Returns this daemon in `scope`, with its layout and service manager there.
    pub(crate) fn target(&self, scope: Scope) -> Result<Target<'_>, Error> {
        Ok(Target {
            daemon: self,
            scope,
            layout: self.layout(scope)?,
            manager: manager::for_scope(scope),
        })
    }

    /// Returns the target of a start, stop or restart, after checking rights.
    fn controlled_target(&self, scope: Scope) -> Result<Target<'_>, Error> {
        privilege::check(scope)?;
        let target = self.target(scope)?;
        if target.manager.state(&target) == RunState::NotInstalled {
            return Err(e!(Error::NotInstalled {
                name: self.name.clone(),
                scope
            }));
        }
        Ok(target)
    }
}

/// A daemon in a scope, with the layout of its files there and the service manager it uses.
#[derive(Debug, Clone)]
pub(crate) struct Target<'a> {
    pub(crate) daemon: &'a Daemon,
    pub(crate) scope: Scope,
    pub(crate) layout: Layout,
    pub(crate) manager: &'static dyn ServiceManager,
}

impl Target<'_> {
    /// Returns the file that records the installed version and arguments.
    pub(crate) fn record_file(&self) -> PathBuf {
        self.layout
            .data_dir
            .join(format!("{}.installed", self.daemon.name))
    }

    /// Returns the command the service runs, quoted for the user to read.
    pub(crate) fn command_text(&self) -> String {
        let binary = self.layout.binary.to_string_lossy();
        words_text(
            std::iter::once(binary.as_ref()).chain(self.daemon.args.iter().map(String::as_str)),
        )
    }

    /// Returns what the last install recorded, if anything.
    pub(crate) fn record(&self) -> Option<Record> {
        fs::read_to_string(self.record_file())
            .ok()
            .map(|text| Record::decode(&text))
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
        let description = Daemon::new("a")
            .description("ends in \\")
            .validate()
            .unwrap_err();

        assert!(matches!(label, Error::InvalidName { .. }));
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
