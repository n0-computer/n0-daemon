//! A clap subcommand that installs and controls the daemon.

use std::{
    ffi::OsString,
    fmt,
    io::{self, BufRead as _, IsTerminal as _, Write as _},
    path::{Path, PathBuf},
};

use n0_error::e;

use crate::{
    Daemon, Error, Plan, RunState, Scope, Status, Step, elevate, files, manager, plan::Action,
    privilege,
};

/// A clap subcommand to install and control the daemon as a service.
///
/// `A` holds the app's own install arguments, for
/// [`DaemonCommand::install_args`] to return.
#[derive(Debug, Clone, clap::Subcommand)]
#[non_exhaustive]
pub enum DaemonCommand<A: clap::Args = NoArgs> {
    /// Copy this binary into place and install it as a service.
    ///
    /// Run this command from a newer binary to update the installed daemon.
    #[non_exhaustive]
    Install {
        /// The app's install arguments.
        #[command(flatten)]
        args: A,
        /// The scope the command acts on.
        #[command(flatten)]
        scope: ScopeArgs,
        /// Do not ask for confirmation.
        #[arg(short, long)]
        yes: bool,
        /// Print the install commands to run yourself, and change nothing.
        #[arg(long)]
        manual: bool,
        /// Run this binary where it is, and do not copy it.
        ///
        /// A system service needs a binary only root can change.
        #[arg(long)]
        in_place: bool,
        /// Replace a service of the same name from elsewhere, such as a package.
        #[arg(long = "override")]
        override_foreign: bool,
    },
    /// Stop and remove the service, and the binary an install copied. Data and config stay.
    #[non_exhaustive]
    Uninstall {
        /// The scope the command acts on.
        #[command(flatten)]
        scope: ScopeArgs,
        /// Do not ask for confirmation.
        #[arg(short, long)]
        yes: bool,
        /// Also remove the data and config directories, and the log file.
        #[arg(long)]
        purge: bool,
        /// Print the removal commands to run yourself, and change nothing.
        #[arg(long)]
        manual: bool,
        /// Do nothing and exit with 0 if the service is not installed.
        #[arg(long)]
        if_installed: bool,
    },
    /// Start the service.
    #[non_exhaustive]
    Start {
        /// The scope the command acts on.
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Stop the service until you start it again, or until the machine restarts.
    #[non_exhaustive]
    Stop {
        /// The scope the command acts on.
        #[command(flatten)]
        scope: ScopeArgs,
        /// Do nothing and exit with 0 if the service is not installed.
        #[arg(long)]
        if_installed: bool,
    },
    /// Restart the service.
    #[non_exhaustive]
    Restart {
        /// The scope the command acts on.
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Show whether the service is installed and running.
    ///
    /// Exits with 3 if the service does not run, and 4 if it is not installed.
    #[non_exhaustive]
    Status {
        /// The scope the command acts on.
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Print the service's log.
    #[command(alias = "log")]
    #[non_exhaustive]
    Logs {
        /// The scope the command acts on.
        #[command(flatten)]
        scope: ScopeArgs,
        /// Print only the last N lines.
        #[arg(short = 'n', long, value_name = "N")]
        lines: Option<usize>,
        /// Keep printing new lines.
        #[arg(short, long)]
        follow: bool,
    },
    /// Print the service definition, such as a systemd unit, or write it to a file.
    #[non_exhaustive]
    Definition {
        /// The app's install arguments.
        #[command(flatten)]
        args: A,
        /// The scope the command acts on.
        #[command(flatten)]
        scope: ScopeArgs,
        /// Run this binary where it is, and do not copy it.
        #[arg(long)]
        in_place: bool,
        /// Run the binary at PATH, such as a package's /usr/bin/NAME, without local checks.
        ///
        /// It needs --system or --user, and an absolute PATH.
        #[arg(
            long,
            value_name = "PATH",
            requires = "n0_daemon_scope",
            conflicts_with_all = ["in_place", "override_foreign"]
        )]
        binary: Option<PathBuf>,
        /// Print the definition even if a service of the same name comes from elsewhere.
        ///
        /// With -o, this can overwrite that service's file at PATH.
        #[arg(long = "override")]
        override_foreign: bool,
        /// Write the definition to PATH, and print nothing.
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Print what a package's build needs to know, one `key=value` line each.
    #[command(hide = true)]
    #[non_exhaustive]
    PackageInfo {},
}

impl<A: clap::Args> DaemonCommand<A> {
    /// Returns the app's install arguments, if this command installs or prints a definition.
    pub fn install_args(&self) -> Option<&A> {
        match self {
            DaemonCommand::Install { args, .. } | DaemonCommand::Definition { args, .. } => {
                Some(args)
            }
            _ => None,
        }
    }

    /// Returns whether the command changes nothing, as status, logs and --manual do.
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            DaemonCommand::Status { .. }
                | DaemonCommand::Logs { .. }
                | DaemonCommand::PackageInfo { .. }
                | DaemonCommand::Definition { output: None, .. }
                | DaemonCommand::Install { manual: true, .. }
                | DaemonCommand::Uninstall { manual: true, .. }
        )
    }

    /// Returns the command's `--system` and `--user` flags, if it has them.
    fn scope_args(&self) -> Option<&ScopeArgs> {
        let flags = match self {
            DaemonCommand::Install { scope, .. }
            | DaemonCommand::Uninstall { scope, .. }
            | DaemonCommand::Start { scope }
            | DaemonCommand::Stop { scope, .. }
            | DaemonCommand::Restart { scope }
            | DaemonCommand::Status { scope }
            | DaemonCommand::Logs { scope, .. }
            | DaemonCommand::Definition { scope, .. } => scope,
            DaemonCommand::PackageInfo {} => return None,
        };
        Some(flags)
    }

    /// Runs the command like [`DaemonCommand::run_with`], without hooks.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`DaemonCommand::run_with`].
    pub fn run(self, daemon: &Daemon) -> Result<Outcome, Error> {
        self.run_with(daemon, &())
    }

    /// Runs the command, and prints plans, questions and results to the terminal.
    ///
    /// Without the rights for the system scope, the command runs itself again
    /// with sudo or a UAC prompt. It blocks, so async code runs it in
    /// `spawn_blocking`. The process should exit with the outcome's code.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotPrivileged`], with the command to run again, if the
    /// process cannot get the rights, and [`Error::Cancelled`] if the user
    /// declines the plan.
    pub fn run_with(self, daemon: &Daemon, hooks: &impl Hooks) -> Result<Outcome, Error> {
        if let Some(flags) = self.scope_args() {
            send_output_to_first_run(flags)?;
            // A flag for the scope `Daemon::only_scope` excludes fails here, for
            // every command.
            if let Some(scope) = flags.scope() {
                daemon.paths(scope)?;
            }
        }
        match self {
            DaemonCommand::Install {
                scope: flags,
                manual: true,
                in_place,
                override_foreign,
                ..
            } => {
                let daemon = &apply_install_flags(daemon, in_place, override_foreign);
                print_manual_install(daemon, flags.resolve(daemon)?, hooks)
            }
            DaemonCommand::Install {
                scope: flags,
                yes,
                in_place,
                override_foreign,
                ..
            } => {
                let daemon = &apply_install_flags(daemon, in_place, override_foreign);
                let mut plan = daemon.install_plan(flags.resolve(daemon)?)?;
                plan.add_notes(hooks.plan_notes(&plan));
                run_plan(daemon, &plan, &flags, yes, hooks)
            }
            DaemonCommand::Uninstall {
                scope: flags,
                yes,
                purge,
                manual,
                if_installed,
            } => {
                let scope = flags.resolve(daemon)?;
                let Some(mut plan) = uninstall_plan(daemon, scope, purge, if_installed)? else {
                    return Ok(nothing_to_do(daemon, scope, manual));
                };
                plan.add_notes(hooks.plan_notes(&plan));
                if manual {
                    print!("{}", plan.script());
                    return Ok(Outcome::SUCCESS);
                }
                run_plan(daemon, &plan, &flags, yes, hooks)
            }
            DaemonCommand::Definition {
                scope,
                in_place,
                override_foreign,
                binary,
                output,
                ..
            } => {
                let daemon = &apply_install_flags(daemon, in_place, override_foreign);
                let scope = scope.resolve(daemon)?;
                write_definition(daemon, scope, binary.as_deref(), output.as_deref())
            }
            DaemonCommand::Start { scope } => control(daemon, &scope, false, hooks, Daemon::start),
            DaemonCommand::Stop {
                scope,
                if_installed,
            } => control(daemon, &scope, if_installed, hooks, Daemon::stop),
            DaemonCommand::Restart { scope } => {
                control(daemon, &scope, false, hooks, Daemon::restart)
            }
            DaemonCommand::Status { scope } => Ok(print_statuses(daemon, &scope, hooks)),
            DaemonCommand::Logs {
                scope,
                lines,
                follow,
            } => {
                daemon.print_logs(scope.resolve(daemon)?, lines, follow)?;
                Ok(Outcome::SUCCESS)
            }
            DaemonCommand::PackageInfo {} => print_package_info(daemon),
        }
    }
}

/// Install arguments for an app without arguments of its own.
#[derive(Debug, Clone, Copy, Default, clap::Args)]
pub struct NoArgs {}

/// The `--system` and `--user` flags, and the hidden flag of the second run with sudo or UAC.
#[derive(Debug, Clone, Default, clap::Args)]
#[group(skip)]
pub struct ScopeArgs {
    /// Use the system-wide service. It runs as root, or as a Windows service account.
    #[arg(long, group = "n0_daemon_scope")]
    system: bool,
    /// Use the service of the current user.
    #[arg(long, group = "n0_daemon_scope")]
    user: bool,
    /// The command adds this flag when it runs itself again with sudo or a UAC prompt.
    #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "")]
    elevated: Option<OsString>,
}

impl ScopeArgs {
    /// Returns the scope the flags ask for, if any.
    pub(crate) fn scope(&self) -> Option<Scope> {
        match (self.system, self.user) {
            (true, _) => Some(Scope::System),
            (_, true) => Some(Scope::User),
            _ => None,
        }
    }

    /// Returns the scope the flags ask for, else the only installed scope, else the default.
    ///
    /// # Errors
    ///
    /// Returns [`Error::AmbiguousScope`] if no flag is set and the daemon is
    /// installed in both scopes.
    pub(crate) fn resolve(&self, daemon: &Daemon) -> Result<Scope, Error> {
        if let Some(scope) = self.scope() {
            return Ok(scope);
        }
        let installed: Vec<_> = Scope::ALL
            .into_iter()
            .filter(|&scope| daemon.status(scope).is_installed())
            .collect();
        match (installed.as_slice(), daemon.only_scope.as_ref()) {
            ([scope], _) | ([], Some(scope)) => Ok(*scope),
            // Root cannot manage a user service, so a root login gets the system scope.
            ([], None) if cfg!(unix) && privilege::is_elevated() => Ok(Scope::System),
            ([], None) => Ok(daemon.default_scope),
            _ => Err(e!(Error::AmbiguousScope {
                name: daemon.name().to_string()
            })),
        }
    }
}

/// What an app adds to the commands of a [`DaemonCommand`].
pub trait Hooks {
    /// Returns extra `(label, value)` lines for the status of an installed daemon.
    fn status_lines(&self, _status: &Status) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Returns extra notes for a plan, shown after the plan's own notes and in manual scripts.
    fn plan_notes(&self, _plan: &Plan) -> Vec<String> {
        Vec::new()
    }

    /// Runs before this process applies a plan, while the service still runs the old version.
    fn before_apply(&self, _plan: &Plan) {}

    /// Runs after this process applies a plan.
    fn after_apply(&self, _plan: &Plan) {}
}

impl Hooks for () {}

/// The result of a finished command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "the process should exit with the outcome's code"]
pub struct Outcome {
    exit_code: i32,
}

impl Outcome {
    /// The outcome of a successful command.
    const SUCCESS: Outcome = Outcome { exit_code: 0 };

    /// Returns the code the process should exit with.
    ///
    /// As with `systemctl status`, `status` exits with 3 for a service that
    /// does not run, and 4 for none installed. If the command ran itself again
    /// with sudo or UAC, the code comes from that second run.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }
}

/// Shows a plan, asks for confirmation, and applies it, with sudo or UAC if the plan needs it.
fn run_plan(
    daemon: &Daemon,
    plan: &Plan,
    flags: &ScopeArgs,
    yes: bool,
    hooks: &impl Hooks,
) -> Result<Outcome, Error> {
    let is_second_run = flags.elevated.is_some();
    if !is_second_run {
        println!("{plan}");
        if !yes {
            println!("Pass --manual to print the commands instead.\n");
        }
    }
    let scope = plan.scope();
    if scope == Scope::System && !privilege::is_elevated() && !is_second_run {
        ask(yes)?;
        return rerun_elevated(daemon, flags);
    }
    plan.check_privileges()?;
    if !is_second_run {
        ask(yes)?;
    }
    #[cfg(unix)]
    survive_hangup();
    hooks.before_apply(plan);
    let total = plan.steps().len();
    plan.apply_with(|index, text| say(format_args!("[{}/{total}] {text}\n", index + 1)))?;
    hooks.after_apply(plan);
    let name = daemon.name();
    if plan.action() == Action::Uninstall {
        say(format_args!(
            "{name} is no longer installed as a {scope} service.\n"
        ));
    } else {
        say(format_args!("{name} is installed as a {scope} service.\n"));
        print_status(daemon, &daemon.status(scope), hooks);
    }
    Ok(Outcome::SUCCESS)
}

/// Keeps the process running when its terminal goes away, and sends its output to `/dev/null`.
#[cfg(unix)]
fn survive_hangup() {
    // Over SSH, the plan may stop the service the session runs through. Without
    // this, the hangup would end the plan and leave the service stopped.
    static WATCHED: std::sync::Once = std::sync::Once::new();
    WATCHED.call_once(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build();
        let watched = runtime.and_then(|runtime| {
            let hangup = {
                let _context = runtime.enter();
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?
            };
            Ok((runtime, hangup))
        });
        let (runtime, mut hangup) = match watched {
            Ok(watched) => watched,
            Err(err) => {
                tracing::warn!(%err, "cannot watch for the terminal going away");
                return;
            }
        };
        std::thread::spawn(move || {
            runtime.block_on(hangup.recv());
            if let Ok(null) = std::fs::File::options()
                .read(true)
                .write(true)
                .open("/dev/null")
            {
                rustix::stdio::dup2_stdin(&null).ok();
                rustix::stdio::dup2_stdout(&null).ok();
                rustix::stdio::dup2_stderr(&null).ok();
            }
        });
    });
}

/// Prints `text`, and ignores the error of a closed terminal.
fn say(text: fmt::Arguments<'_>) {
    io::stdout().write_fmt(text).ok();
}

/// Starts, stops or restarts the service, with sudo or UAC if the process lacks the rights.
///
/// With `if_installed`, it succeeds and changes nothing without an installed
/// service.
fn control(
    daemon: &Daemon,
    flags: &ScopeArgs,
    if_installed: bool,
    hooks: &impl Hooks,
    change: fn(&Daemon, Scope) -> Result<(), Error>,
) -> Result<Outcome, Error> {
    let is_second_run = flags.elevated.is_some();
    let scope = flags.resolve(daemon)?;
    if if_installed
        && has_nothing_to_control(manager::is_present(scope), || daemon.status(scope).state)
    {
        return Ok(nothing_to_do(daemon, scope, false));
    }
    if scope == Scope::System && !privilege::is_elevated() && !is_second_run {
        daemon.check_reachable(scope)?;
        return rerun_elevated(daemon, flags);
    }
    change(daemon, scope)?;
    print_status(daemon, &daemon.status(scope), hooks);
    Ok(Outcome::SUCCESS)
}

/// Sends the output of the second run to the first run, on Windows.
#[cfg_attr(
    not(windows),
    allow(
        clippy::unnecessary_wraps,
        reason = "only Windows sends the output to the first run"
    )
)]
fn send_output_to_first_run(flags: &ScopeArgs) -> Result<(), Error> {
    #[cfg(windows)]
    if let Some(output) = flags.elevated.as_ref().filter(|output| !output.is_empty()) {
        elevate::send_output_to(Path::new(output))?;
    }
    #[cfg(not(windows))]
    let _ = flags;
    Ok(())
}

/// Runs this command again with the rights of the system scope, and returns its outcome.
fn rerun_elevated(daemon: &Daemon, flags: &ScopeArgs) -> Result<Outcome, Error> {
    let mut extra: Vec<OsString> = Vec::new();
    if flags.scope().is_none() {
        extra.push("--system".into());
    }
    extra.push("--elevated".into());
    match elevate::rerun(daemon.name(), extra)? {
        Some(exit_code) => Ok(Outcome { exit_code }),
        // If sudo is not installed, the error gives the command to run as root.
        None => privilege::check(Scope::System).map(|()| Outcome::SUCCESS),
    }
}

/// Asks on the terminal whether to continue, unless `yes` is set, and fails on any answer but yes.
fn ask(yes: bool) -> Result<(), Error> {
    if yes {
        return Ok(());
    }
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        eprintln!("Pass --yes to skip the question.");
        return Err(e!(Error::NoTerminal));
    }
    let os_error = |source| {
        e!(Error::Os {
            action: "read the answer",
            source
        })
    };
    eprint!("Continue? [y/N] ");
    io::stderr().flush().map_err(os_error)?;
    let mut answer = String::new();
    stdin.lock().read_line(&mut answer).map_err(os_error)?;
    match answer.trim() {
        "y" | "Y" | "yes" | "Yes" | "YES" => Ok(()),
        _ => Err(e!(Error::Cancelled)),
    }
}

/// Returns the daemon with the options the flags of `install` add.
fn apply_install_flags(daemon: &Daemon, in_place: bool, override_foreign: bool) -> Daemon {
    daemon
        .clone()
        .in_place(daemon.in_place || in_place)
        .override_foreign(daemon.override_foreign || override_foreign)
}

/// Prints the commands of a manual install, with the notes `hooks` add.
fn print_manual_install(
    daemon: &Daemon,
    scope: Scope,
    hooks: &impl Hooks,
) -> Result<Outcome, Error> {
    let mut plan = daemon.manual_install_plan(scope)?;
    plan.add_notes(hooks.plan_notes(&plan));
    let args = std::env::args_os().skip(1);
    let paths = plan.paths();
    let definition = (paths.definition.as_deref())
        .and_then(|output| definition_command(args, scope, &paths.binary, output));
    print!("{}", plan.script_with(definition.as_deref()));
    Ok(Outcome::SUCCESS)
}

/// Prints the names and description of `daemon` and n0-daemon's version, one `key=value` line each.
///
/// The bundle identifier has a line only if the daemon sets one.
fn print_package_info(daemon: &Daemon) -> Result<Outcome, Error> {
    // A valid daemon's names hold no line break.
    daemon.validate()?;
    let lines = [
        ("name", Some(daemon.name())),
        ("display_name", Some(daemon.display_name_or_name())),
        ("description", Some(daemon.description_or_name())),
        ("bundle_identifier", daemon.bundle_identifier.as_deref()),
        ("n0_daemon_version", Some(env!("CARGO_PKG_VERSION"))),
    ];
    for (key, value) in lines {
        if let Some(value) = value {
            println!("{key}={value}");
        }
    }
    Ok(Outcome::SUCCESS)
}

/// Returns the `definition` command for `binary` to write to `output`, with `install`'s arguments.
fn definition_command(
    args: impl IntoIterator<Item = OsString>,
    scope: Scope,
    binary: &Path,
    output: &Path,
) -> Option<Vec<String>> {
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let install = args.iter().position(|arg| arg == "install")?;
    let mut line = vec![binary.to_string_lossy().into_owned()];
    line.extend(args.iter().take(install).cloned());
    line.extend([
        "definition".to_string(),
        format!("--{scope}"),
        "-o".to_string(),
    ]);
    line.push(output.to_string_lossy().into_owned());
    let rest = args.iter().skip(install + 1);
    line.extend(
        rest.filter(|arg| {
            !matches!(
                arg.as_str(),
                "--manual" | "-y" | "--yes" | "--system" | "--user"
            )
        })
        .cloned(),
    );
    Some(line)
}

/// Returns the uninstall or purge plan, or `None` with `if_installed` if nothing is installed.
fn uninstall_plan(
    daemon: &Daemon,
    scope: Scope,
    purge: bool,
    if_installed: bool,
) -> Result<Option<Plan>, Error> {
    let plan = if purge {
        daemon.purge_plan(scope)
    } else {
        daemon.uninstall_plan(scope)
    };
    match plan {
        Err(err)
            if if_installed
                && is_nothing_installed(&err, manager::is_present(scope), || {
                    daemon.has_install_files(scope)
                }) =>
        {
            Ok(None)
        }
        plan => plan.map(Some),
    }
}

/// Returns whether `err` from an uninstall plan leaves `--if-installed` nothing to remove.
fn is_nothing_installed(
    err: &Error,
    has_service_manager: bool,
    has_install_files: impl FnOnce() -> bool,
) -> bool {
    match err {
        Error::NotInstalled { .. } => true,
        // A service manager this process cannot reach, as after `su`, may still run the service.
        Error::ManagerUnavailable { .. } => !has_service_manager && !has_install_files(),
        _ => false,
    }
}

/// Returns whether `stop --if-installed` has nothing to stop.
fn has_nothing_to_control(has_service_manager: bool, state: impl FnOnce() -> RunState) -> bool {
    !has_service_manager || state() == RunState::NotInstalled
}

/// Writes the service definition of `scope` to `output`, or to standard output without one.
fn write_definition(
    daemon: &Daemon,
    scope: Scope,
    binary: Option<&Path>,
    output: Option<&Path>,
) -> Result<Outcome, Error> {
    if let Some(binary) = binary {
        return match daemon.definition(scope, binary)? {
            Some(definition) => write_text(&definition, output),
            None => Err(e!(Error::NoDefinition { scope })),
        };
    }
    let plan = daemon.manual_install_plan(scope)?;
    let Some(definition) = plan.service_definition()? else {
        return Err(e!(Error::NoDefinition { scope }));
    };
    for step in plan.steps() {
        if let Step::CopyBinary { from, to } = step
            && from != to
        {
            eprintln!(
                "Note: the service runs {}, so copy {} there first.",
                to.display(),
                from.display()
            );
        }
    }
    write_text(&definition, output)
}

/// Writes `text` to `output`, or to standard output without one.
fn write_text(text: &str, output: Option<&Path>) -> Result<Outcome, Error> {
    match output {
        Some(path) => files::write_file(path, text)?,
        None => print!("{text}"),
    }
    Ok(Outcome::SUCCESS)
}

/// Prints the state of the daemon in the scope of `flags`, or in every scope it is installed in.
fn print_statuses(daemon: &Daemon, flags: &ScopeArgs, hooks: &impl Hooks) -> Outcome {
    let name = daemon.name();
    let statuses: Vec<_> = match flags.scope() {
        Some(scope) => vec![daemon.status(scope)],
        None => Scope::ALL
            .into_iter()
            .map(|scope| daemon.status(scope))
            .filter(Status::is_installed)
            .collect(),
    };
    match statuses.as_slice() {
        [] => println!("{name} is not installed."),
        [status] if !status.is_installed() => {
            println!("{name} is not installed as a {} service.", status.scope);
        }
        statuses => {
            for (index, status) in statuses.iter().enumerate() {
                if index > 0 {
                    println!();
                }
                print_status(daemon, status, hooks);
            }
        }
    }
    let exit_code = if !statuses.iter().any(Status::is_installed) {
        4
    } else if statuses
        .iter()
        .any(|status| status.state != RunState::Running)
    {
        3
    } else {
        0
    };
    Outcome { exit_code }
}

/// Prints a status block, with the lines `hooks` add.
fn print_status(daemon: &Daemon, status: &Status, hooks: &impl Hooks) {
    let lines = hooks.status_lines(status);
    say(format_args!(
        "{}",
        status_text(daemon, status, is_color_enabled(), &lines)
    ));
}

/// Returns a status block in the style of `systemctl status`.
fn status_text(
    daemon: &Daemon,
    status: &Status,
    color: bool,
    extra: &[(String, String)],
) -> String {
    let paint = |text: &str, code: &str| {
        if color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    };
    let (bullet, code) = match status.state {
        RunState::Running => ("\u{25cf}", "1;32"),
        RunState::Failed => ("\u{25cf}", "1;31"),
        RunState::Unknown => ("\u{25cf}", "1;33"),
        RunState::Stopped | RunState::NotInstalled => ("\u{25cb}", "1"),
    };
    let name = daemon.name();
    let mut lines = vec![match &daemon.description {
        Some(description) => format!("{} {name} - {description}", paint(bullet, code)),
        None => format!("{} {name}", paint(bullet, code)),
    }];
    let mut line = |label: &str, value: &str| lines.push(format!("{label:>9}: {value}"));
    line("Scope", &status.scope.to_string());
    match (&status.version, &daemon.version) {
        (Some(installed), Some(own)) if installed != own => {
            line("Version", &format!("{installed} (this binary is {own})"));
        }
        (Some(installed), _) => line("Version", installed),
        (None, _) => {}
    }
    let state = paint(&status.state.to_string(), code);
    match &status.since {
        Some(since) => line("State", &format!("{state} since {since}")),
        None => line("State", &state),
    }
    if let Some(pid) = status.pid {
        line("PID", &pid.to_string());
    }
    // The service manager does not report every path, so show only files that exist.
    let shown = |path: &Path| path.exists().then(|| path.display().to_string());
    if let Some(paths) = &status.paths {
        if let Some(binary) = shown(&paths.binary) {
            line("Binary", &binary);
        }
        let service = match &paths.definition {
            Some(definition) => shown(definition),
            None if cfg!(windows) && status.scope == Scope::System => {
                Some(format!("Windows service {name}"))
            }
            None if cfg!(windows) => Some(format!(
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run\{}",
                daemon.display_name_or_name()
            )),
            None => None,
        };
        if let Some(service) = service {
            line("Service", &service);
        }
        if let Some(data) = shown(&paths.dirs.data) {
            line("Data", &data);
        }
        if let Some(log) = &paths.log_file {
            if let Some(log) = shown(log) {
                line("Log", &log);
            }
        } else {
            let unit = match status.scope {
                Scope::System => format!("-u {name}.service"),
                Scope::User => format!("--user-unit {name}.service"),
            };
            line("Log", &format!("journalctl {unit}"));
        }
    }
    for (label, value) in extra {
        line(label, value);
    }
    lines.push(String::new());
    lines.join("\n")
}

/// Prints that the daemon is not installed in `scope`, as a script comment if `is_manual`.
fn nothing_to_do(daemon: &Daemon, scope: Scope, is_manual: bool) -> Outcome {
    let comment = if is_manual { "# " } else { "" };
    say(format_args!(
        "{comment}{} is not installed as a {scope} service.\n",
        daemon.name()
    ));
    Outcome::SUCCESS
}

/// Returns whether to color the output.
fn is_color_enabled() -> bool {
    // Windows consoles show escape codes only in Windows Terminal, unless the
    // program enables them.
    std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none()
        && (!cfg!(windows) || std::env::var_os("WT_SESSION").is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Dirs, Paths};

    #[derive(Debug, clap::Parser)]
    struct Cli {
        #[command(subcommand)]
        command: DaemonCommand,
    }

    fn parse(line: &[&str]) -> Result<Cli, clap::Error> {
        <Cli as clap::Parser>::try_parse_from(line)
    }

    #[test]
    fn if_installed_removes_nothing_only_without_a_service_or_its_manager() {
        let missing = e!(Error::NotInstalled {
            name: "hello".into(),
            scope: Scope::User
        });
        let unreachable = e!(Error::ManagerUnavailable {
            hint: "no systemd".into()
        });
        let invalid = e!(Error::InvalidName { name: "a/b".into() });

        assert!(is_nothing_installed(&missing, true, || true));
        assert!(is_nothing_installed(&unreachable, false, || false));
        assert!(!is_nothing_installed(&unreachable, true, || false));
        assert!(!is_nothing_installed(&unreachable, false, || true));
        assert!(!is_nothing_installed(&invalid, false, || false));
    }

    #[test]
    fn if_installed_stops_nothing_only_without_a_service_or_its_manager() {
        assert!(has_nothing_to_control(false, || unreachable!()));
        assert!(has_nothing_to_control(true, || RunState::NotInstalled));
        assert!(!has_nothing_to_control(true, || RunState::Stopped));
        assert!(!has_nothing_to_control(true, || RunState::Unknown));
    }

    #[test]
    fn definition_with_a_binary_needs_exactly_one_scope() {
        let without = parse(&["x", "definition", "--binary", "/usr/bin/x"]);
        let elevated = parse(&["x", "definition", "--elevated", "--binary", "/usr/bin/x"]);
        let both = parse(&["x", "definition", "--system", "--user", "--binary", "/x"]);
        let with = parse(&["x", "definition", "--system", "--binary", "/usr/bin/x"]);

        assert!(without.is_err());
        assert!(elevated.is_err());
        assert!(both.is_err());
        assert!(with.is_ok(), "{with:?}");
    }

    #[test]
    fn package_info_takes_no_scope_and_changes_nothing() {
        let cli = parse(&["x", "package-info"]).unwrap();
        let with_scope = parse(&["x", "package-info", "--system"]);

        assert!(cli.command.is_read_only());
        assert!(with_scope.is_err());
    }

    #[test]
    fn only_scope_refuses_the_other_scope_in_status() {
        let daemon = Daemon::new("x").only_scope(Scope::User);
        let cli = parse(&["x", "status", "--system"]).unwrap();

        let status = cli.command.run(&daemon);

        assert!(matches!(status, Err(Error::WrongScope { .. })));
    }

    #[test]
    fn second_run_parses_without_an_output_file() {
        let cli = parse(&["x", "restart", "--system", "--elevated"]).unwrap();

        assert!(matches!(
            cli.command,
            DaemonCommand::Restart { scope: ScopeArgs { elevated: Some(output), .. } } if output.is_empty()
        ));
    }

    #[test]
    fn definition_command_keeps_the_app_arguments() {
        let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
        let line = |args, scope| {
            definition_command(args, scope, Path::new("/opt/x"), Path::new("/u/x.service"))
                .map(|words| words.join(" "))
        };

        let user = args("daemon install --manual --port 22 --in-place --override -y");
        let system = args("--config c daemon install --manual --user");

        assert_eq!(
            line(user, Scope::User).as_deref(),
            Some("/opt/x daemon definition --user -o /u/x.service --port 22 --in-place --override")
        );
        assert_eq!(
            line(system, Scope::System).as_deref(),
            Some("/opt/x --config c daemon definition --system -o /u/x.service")
        );
        assert_eq!(line(args("daemon run"), Scope::User), None);
    }

    #[test]
    fn status_text_lists_what_systemctl_would() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        let paths = |name: &str| Paths {
            binary: path(name),
            fallback_binary: None,
            definition: Some(path(&format!("{name}.service"))),
            dirs: Dirs {
                data: path(&format!("{name}-data")),
                config: path(&format!("{name}-config")),
                cache: None,
            },
            log_file: Some(path(&format!("{name}.log"))),
        };
        for file in ["pigeons", "pigeons.service", "pigeons.log"] {
            std::fs::write(path(file), "").unwrap();
        }
        std::fs::create_dir(path("pigeons-data")).unwrap();
        let daemon = Daemon::new("pigeons")
            .description("carrier pigeons")
            .version("0.3.0");
        let status = Status {
            scope: Scope::User,
            state: RunState::Running,
            pid: Some(1234),
            since: Some("Fri 2026-12-18 10:00:00 CET".into()),
            version: Some("0.2.6".into()),
            args: Some(vec!["run".into()]),
            paths: Some(paths("pigeons")),
        };
        let missing = Status {
            paths: Some(paths("missing")),
            ..status.clone()
        };

        let plain = status_text(&daemon, &status, false, &[]);
        let colored = status_text(&daemon, &status, true, &[]);
        let without_files = status_text(&daemon, &missing, false, &[]);

        let shown = |name: &str| path(name).display().to_string();
        let (binary, unit, data, log) = (
            shown("pigeons"),
            shown("pigeons.service"),
            shown("pigeons-data"),
            shown("pigeons.log"),
        );
        assert_eq!(
            plain,
            format!(
                "\u{25cf} pigeons - carrier pigeons\n\
                 \x20   Scope: user\n\
                 \x20 Version: 0.2.6 (this binary is 0.3.0)\n\
                 \x20   State: running since Fri 2026-12-18 10:00:00 CET\n\
                 \x20     PID: 1234\n\
                 \x20  Binary: {binary}\n\
                 \x20 Service: {unit}\n\
                 \x20    Data: {data}\n\
                 \x20     Log: {log}\n"
            )
        );
        assert!(colored.contains("\x1b[1;32mrunning\x1b[0m"), "{colored}");
        assert!(!without_files.contains("missing"), "{without_files}");
    }
}
