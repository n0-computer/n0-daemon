//! User daemons on Windows, started at sign-in from the registry's Run key.

use std::{
    fs::{self, File, TryLockError},
    os::windows::process::CommandExt as _,
    path::PathBuf,
    process::{Command, Stdio},
    ptr,
    time::Duration,
};

use n0_error::e;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use tracing::warn;
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
    System::{
        Console::GetConsoleProcessList,
        Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ,
            RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
        },
        Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW},
    },
};

use crate::{
    Daemon, Error, Layout, RunState, Scope,
    daemon::{SCOPE_ENV, Target},
    files,
    manager::{ServiceManager, ServiceStep},
    platform, privilege,
    script::Shell,
    status::Observation,
    windows::{self, redirect_output, wide},
};

/// The registry key of the programs Windows starts at sign-in.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// How long a start or a graceful stop may take.
const TIMEOUT: Duration = Duration::from_secs(15);
/// How often a running daemon looks for the stop file.
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// How often a starting daemon retries a busy lock.
const LOCK_ATTEMPTS: u32 = 20;
/// How long a starting daemon waits before retrying a busy lock.
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Returns the lock file a running daemon holds.
fn lock_path(daemon: &Daemon, layout: &Layout) -> PathBuf {
    layout.data_dir.join(format!("{}.lock", daemon.name))
}

/// Returns the file holding the running daemon's process id.
fn pid_path(daemon: &Daemon, layout: &Layout) -> PathBuf {
    layout.data_dir.join(format!("{}.pid", daemon.name))
}

/// Returns the file whose creation asks the daemon to stop.
fn stop_path(daemon: &Daemon, layout: &Layout) -> PathBuf {
    layout.data_dir.join(format!("{}.stop", daemon.name))
}

/// The registry's Run key, as the service manager of user daemons on Windows.
#[derive(Debug)]
pub(crate) struct RunKey;

impl ServiceManager for RunKey {
    fn definition(&self, _target: &Target<'_>) -> Result<Option<String>, Error> {
        Ok(None)
    }

    fn install_notes(&self, target: &Target<'_>) -> Vec<String> {
        let name = &target.daemon.name;
        let mut notes = vec![format!(
            "Windows may ask whether to let {name} through the firewall the first time it runs."
        )];
        if privilege::is_elevated() {
            notes.push(format!(
                "This terminal runs as administrator, so {name} does too until you sign in again."
            ));
        }
        notes
    }

    fn step_text(&self, step: ServiceStep, target: &Target<'_>) -> String {
        let name = &target.daemon.name;
        match step {
            ServiceStep::Stop => format!("Stop the running {name}"),
            ServiceStep::Register => format!(
                "Run `{}` at sign-in, through the registry's Run key",
                target.command_text()
            ),
            ServiceStep::Start => format!("Start {name} in the background"),
            ServiceStep::Unregister => format!("Stop starting {name} at sign-in"),
            ServiceStep::AddFirewallRules | ServiceStep::RemoveFirewallRules => step.text(),
        }
    }

    fn step_commands(&self, step: ServiceStep, target: &Target<'_>, shell: Shell) -> Vec<String> {
        let (daemon, layout) = (target.daemon, &target.layout);
        let run_key = shell.quote(&format!(r"HKCU:\{RUN_KEY}"));
        let name = shell.quote(&daemon.name);
        match step {
            ServiceStep::Stop if is_running(daemon, layout) => {
                let stop_file = shell.quote(&stop_path(daemon, layout).to_string_lossy());
                let pid_file = shell.quote(&pid_path(daemon, layout).to_string_lossy());
                vec![
                    format!("New-Item -ItemType File -Force -Path {stop_file} | Out-Null"),
                    format!(
                        "Wait-Process -Id (Get-Content -LiteralPath {pid_file}) -Timeout {} \
                         -ErrorAction SilentlyContinue",
                        TIMEOUT.as_secs()
                    ),
                ]
            }
            ServiceStep::Register => vec![format!(
                "Set-ItemProperty -Path {run_key} -Name {name} -Value {}",
                shell.quote(&windows::command_line(target))
            )],
            // The process finds a console of its own and starts a hidden copy with the
            // daemon's environment, as at sign-in.
            ServiceStep::Start => {
                let arguments = if daemon.args.is_empty() {
                    String::new()
                } else {
                    let args = windows::join_words(daemon.args.iter().map(String::as_str));
                    format!(" -ArgumentList {}", shell.quote(&args))
                };
                let binary = shell.quote(&layout.binary.to_string_lossy());
                let data_dir = shell.quote(&layout.data_dir.to_string_lossy());
                vec![format!(
                    "Start-Process -WindowStyle Hidden -FilePath {binary} -WorkingDirectory \
                     {data_dir}{arguments}"
                )]
            }
            ServiceStep::Unregister => vec![format!(
                "Remove-ItemProperty -Path {run_key} -Name {name} -ErrorAction SilentlyContinue"
            )],
            ServiceStep::Stop
            | ServiceStep::AddFirewallRules
            | ServiceStep::RemoveFirewallRules => Vec::new(),
        }
    }

    fn register(&self, target: &Target<'_>) -> Result<(), Error> {
        // Windows gives the program a console window, and `relaunch_hidden` closes it.
        set_run_value(&target.daemon.name, &windows::command_line(target))
    }

    fn unregister(&self, target: &Target<'_>) -> Result<(), Error> {
        delete_run_value(&target.daemon.name)
    }

    /// Starts the daemon in the background, and waits until it holds its lock.
    ///
    /// It runs the command line the install wrote to the Run key, so it gets the
    /// installed arguments whatever the caller's [`Daemon`] holds.
    fn start(&self, target: &Target<'_>) -> Result<(), Error> {
        let (daemon, layout) = (target.daemon, &target.layout);
        if is_running(daemon, layout) {
            return Ok(());
        }
        files::remove_file(&stop_path(daemon, layout))?;
        let registered = run_value(&daemon.name).ok_or_else(|| {
            e!(Error::NotInstalled {
                name: daemon.name.clone(),
                scope: Scope::User
            })
        })?;
        let binary = windows::join_words([layout.binary.to_string_lossy().as_ref()]);
        let mut command = Command::new(&layout.binary);
        match registered.strip_prefix(&binary) {
            Some(args) => command.raw_arg(args.trim_start()),
            None => command.args(&daemon.args),
        };
        spawn_hidden(daemon, layout, command)?;
        platform::wait_until(&daemon.name, "start", TIMEOUT, || {
            is_running(daemon, layout)
        })
    }

    /// Asks the daemon to stop, and ends its process if it does not.
    fn stop(&self, target: &Target<'_>) -> Result<(), Error> {
        let (daemon, layout) = (target.daemon, &target.layout);
        if !is_running(daemon, layout) {
            return Ok(());
        }
        let stop_file = stop_path(daemon, layout);
        fs::write(&stop_file, b"").map_err(files::io_error("write", &stop_file))?;
        let stopped = platform::wait_until(&daemon.name, "stop", TIMEOUT, || {
            !is_running(daemon, layout)
        });
        if stopped.is_err()
            && let Ok(pid) = fs::read_to_string(pid_path(daemon, layout))
        {
            warn!(
                name = %daemon.name,
                pid = pid.trim(),
                "the daemon did not stop, so its process is ended"
            );
            let taskkill = windows::system_program("taskkill.exe")?;
            platform::run(Command::new(taskkill).args(["/F", "/PID", pid.trim()]))?;
            platform::wait_until(&daemon.name, "stop", TIMEOUT, || {
                !is_running(daemon, layout)
            })?;
        } else {
            stopped?;
        }
        files::remove_file(&stop_file)
    }

    fn restart(&self, target: &Target<'_>) -> Result<(), Error> {
        self.stop(target)?;
        self.start(target)
    }

    /// Returns whether the daemon runs, is registered, or neither.
    fn observe(&self, target: &Target<'_>) -> Observation {
        let (daemon, layout) = (target.daemon, &target.layout);
        if is_running(daemon, layout) {
            Observation {
                state: RunState::Running,
                pid: fs::read_to_string(pid_path(daemon, layout))
                    .ok()
                    .and_then(|pid| pid.trim().parse().ok()),
                since: None,
            }
        } else if run_value(&daemon.name).is_some() {
            RunState::Stopped.into()
        } else {
            RunState::NotInstalled.into()
        }
    }
}

/// Runs `command` with the daemon's environment, in its data directory, without a console window.
fn spawn_hidden(daemon: &Daemon, layout: &Layout, mut command: Command) -> Result<(), Error> {
    files::create_dir(&layout.data_dir)?;
    command
        .envs(daemon.env.iter().map(|(key, value)| (key, value)))
        .env(SCOPE_ENV, Scope::User.as_env_value())
        .current_dir(&layout.data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // A process group of its own keeps a Ctrl-C in the caller's terminal from the daemon.
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    windows::spawn_detached(&mut command)
        .map(drop)
        .map_err(|source| {
            e!(Error::Spawn {
                command: command.get_program().to_string_lossy().into_owned(),
                source
            })
        })
}

/// Starts a hidden copy of the daemon if Windows opened a console window for this process.
///
/// Windows opens a console window for a console program started at sign-in.
/// Returns whether a copy was started. If so, this process should exit.
/// A process that `start` spawned, or that runs in a terminal, shares no new
/// window, so it carries on.
pub(crate) fn relaunch_hidden(daemon: &Daemon, layout: &Layout) -> Result<bool, Error> {
    if std::env::var_os(SCOPE_ENV).is_some() || !owns_its_console() {
        return Ok(false);
    }
    let mut command = Command::new(platform::current_exe()?);
    command.args(std::env::args_os().skip(1));
    spawn_hidden(daemon, layout, command)?;
    Ok(true)
}

/// Returns whether this process is the only one attached to its console.
///
/// That is the case when Windows created the console for this process. It is
/// not the case in a terminal, or without a console because the manifest sets
/// the `detached` console allocation policy.
fn owns_its_console() -> bool {
    let mut processes = [0u32; 2];
    // SAFETY: The buffer holds the number of entries passed.
    let attached = unsafe {
        GetConsoleProcessList(
            processes.as_mut_ptr(),
            windows::saturating_u32(processes.len()),
        )
    };
    attached == 1
}

/// Returns whether a daemon process holds the lock file.
fn is_running(daemon: &Daemon, layout: &Layout) -> bool {
    let Ok(file) = File::options()
        .read(true)
        .write(true)
        .open(lock_path(daemon, layout))
    else {
        return false;
    };
    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
}

/// The lock of a running user daemon, held until it is dropped.
///
/// Windows has no service manager for a single user. The lock tells `status`
/// and `stop` that the daemon runs, and a stop file asks the daemon to exit.
pub(crate) struct Instance {
    _lock: File,
    pid_file: PathBuf,
    stop_file: PathBuf,
    _watcher: AbortOnDropHandle<()>,
}

impl Instance {
    /// Takes the daemon's lock and sends its output to its log file.
    ///
    /// The returned instance cancels `token` when `stop` creates the stop file.
    ///
    /// # Errors
    ///
    /// If another process of the daemon holds the lock.
    pub(crate) fn hold(
        daemon: &Daemon,
        layout: &Layout,
        token: CancellationToken,
    ) -> Result<Self, Error> {
        files::create_dir(&layout.data_dir)?;
        let lock_file = lock_path(daemon, layout);
        let io_error = files::io_error;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_file)
            .map_err(io_error("open", &lock_file))?;
        // Checking whether the daemon runs takes the lock for a moment, so a
        // busy lock is retried before it counts as another running daemon.
        let mut attempts = 0;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if attempts < LOCK_ATTEMPTS => {
                    attempts += 1;
                    std::thread::sleep(LOCK_RETRY_INTERVAL);
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(e!(Error::AlreadyRunning {
                        name: daemon.name.clone()
                    }));
                }
                Err(TryLockError::Error(source)) => {
                    return Err(io_error("lock", &lock_file)(source));
                }
            }
        }
        // Once this process holds the lock, a stop request is from before its
        // start. A second copy failing to take the lock leaves the request alone.
        let stop_file = stop_path(daemon, layout);
        files::remove_file(&stop_file)?;
        if let Some(log) = &layout.log_file {
            redirect_output(log)?;
        }
        let pid_file = pid_path(daemon, layout);
        fs::write(&pid_file, std::process::id().to_string())
            .map_err(io_error("write", &pid_file))?;
        let watcher = AbortOnDropHandle::new(tokio::spawn({
            let stop_file = stop_file.clone();
            async move {
                while !stop_file.exists() {
                    tokio::time::sleep(STOP_POLL_INTERVAL).await;
                }
                token.cancel();
            }
        }));
        Ok(Self {
            _lock: lock,
            pid_file,
            stop_file,
            _watcher: watcher,
        })
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        files::remove_file(&self.pid_file).ok();
        files::remove_file(&self.stop_file).ok();
    }
}

/// The current user's Run key, open until dropped.
struct OpenRunKey(HKEY);

impl OpenRunKey {
    /// Opens the current user's Run key with `access`.
    fn open(access: REG_SAM_FLAGS) -> Result<Self, Error> {
        let mut key: HKEY = ptr::null_mut();
        // SAFETY: The path is null-terminated and `key` receives the handle.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                0,
                access,
                &raw mut key,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(windows::os_error("open the registry's Run key", status));
        }
        Ok(Self(key))
    }
}

impl Drop for OpenRunKey {
    fn drop(&mut self) {
        // SAFETY: The handle came from RegOpenKeyExW and is closed only here.
        unsafe { RegCloseKey(self.0) };
    }
}

/// Sets the Run value `name` to `command`.
fn set_run_value(name: &str, command: &str) -> Result<(), Error> {
    let key = OpenRunKey::open(KEY_SET_VALUE)?;
    let data = wide(command);
    // SAFETY: The data is a null-terminated UTF-16 string of the length passed.
    let status = unsafe {
        RegSetValueExW(
            key.0,
            wide(name).as_ptr(),
            0,
            REG_SZ,
            data.as_ptr().cast(),
            windows::saturating_u32(data.len() * 2),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(windows::os_error("write the registry's Run key", status));
    }
    Ok(())
}

/// Deletes the Run value `name`, and succeeds if it does not exist.
fn delete_run_value(name: &str) -> Result<(), Error> {
    let key = OpenRunKey::open(KEY_SET_VALUE)?;
    // SAFETY: The name is null-terminated.
    let status = unsafe { RegDeleteValueW(key.0, wide(name).as_ptr()) };
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        return Err(windows::os_error("write the registry's Run key", status));
    }
    Ok(())
}

/// Returns the command line of the Run value `name`, if it exists.
fn run_value(name: &str) -> Option<String> {
    let key = OpenRunKey::open(KEY_QUERY_VALUE).ok()?;
    let name = wide(name);
    let mut len = 0u32;
    // SAFETY: The name is null-terminated. The first call only asks for the
    // size in bytes, and the second gets a buffer of at least that size.
    unsafe {
        let status = RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut len,
        );
        if status != ERROR_SUCCESS {
            return None;
        }
        let mut data = vec![0u16; (len as usize).div_ceil(2)];
        let status = RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null(),
            ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &raw mut len,
        );
        if status != ERROR_SUCCESS {
            return None;
        }
        data.truncate((len as usize) / 2);
        while data.last() == Some(&0) {
            data.pop();
        }
        Some(String::from_utf16_lossy(&data))
    }
}
