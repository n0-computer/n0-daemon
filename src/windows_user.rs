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
            HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
            RegSetKeyValueW,
        },
        Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW},
    },
};

use crate::{
    Daemon, Error, Paths, RunState, Scope,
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
fn lock_path(daemon: &Daemon, paths: &Paths) -> PathBuf {
    paths.dirs.data.join(format!("{}.lock", daemon.name))
}

/// Returns the file holding the running daemon's process id.
fn pid_path(daemon: &Daemon, paths: &Paths) -> PathBuf {
    paths.dirs.data.join(format!("{}.pid", daemon.name))
}

/// Returns the file `stop` creates to ask the daemon to stop.
fn stop_path(daemon: &Daemon, paths: &Paths) -> PathBuf {
    paths.dirs.data.join(format!("{}.stop", daemon.name))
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
        let (daemon, paths) = (target.daemon, &target.paths);
        let run_key = shell.quote(&format!(r"HKCU:\{RUN_KEY}"));
        let remove = |name: &str| {
            format!(
                "Remove-ItemProperty -Path {run_key} -Name {} -ErrorAction SilentlyContinue",
                shell.quote(name)
            )
        };
        let display_name = daemon.display_name_or_name();
        match step {
            ServiceStep::Stop if is_running(daemon, paths) => {
                let stop_file = shell.quote(&stop_path(daemon, paths).to_string_lossy());
                let pid_file = shell.quote(&pid_path(daemon, paths).to_string_lossy());
                // The process object stays bound to the daemon, even once Windows reuses its id.
                vec![
                    format!(
                        "$process = Get-Content -LiteralPath {pid_file} \
                         -ErrorAction SilentlyContinue | ForEach-Object \
                         {{ Get-Process -Id $_ -ErrorAction SilentlyContinue }}"
                    ),
                    format!("New-Item -ItemType File -Force -Path {stop_file} | Out-Null"),
                    format!(
                        "if ($process -and -not $process.WaitForExit({})) \
                         {{ $process | Stop-Process -Force }}",
                        TIMEOUT.as_millis()
                    ),
                ]
            }
            // A new profile may not have the Run key yet.
            ServiceStep::Register => std::iter::once(format!(
                "if (-not (Test-Path -Path {run_key})) \
                 {{ New-Item -Path {run_key} -Force | Out-Null }}"
            ))
            .chain([format!(
                "Set-ItemProperty -Path {run_key} -Name {} -Value {}",
                shell.quote(display_name),
                shell.quote(&windows::command_line(target))
            )])
            .chain(run_value_names(daemon).skip(1).map(remove))
            .collect(),
            // The new process gets a console of its own, so it starts itself again
            // without a window and with the daemon's environment, as at sign-in.
            ServiceStep::Start => {
                let arguments = if daemon.args.is_empty() {
                    String::new()
                } else {
                    let args = windows::join_words(daemon.args.iter().map(String::as_str));
                    format!(" -ArgumentList {}", shell.quote(&args))
                };
                let binary = shell.quote(&paths.binary.to_string_lossy());
                vec![format!(
                    "Start-Process -WindowStyle Hidden -FilePath {binary}{arguments}"
                )]
            }
            ServiceStep::Unregister => run_value_names(daemon).map(remove).collect(),
            ServiceStep::Stop
            | ServiceStep::AddFirewallRules
            | ServiceStep::RemoveFirewallRules => Vec::new(),
        }
    }

    // An install before the display name used the plain name, so that value goes.
    fn register(&self, target: &Target<'_>) -> Result<(), Error> {
        let daemon = target.daemon;
        // At sign-in the program starts again without a window, in `relaunch_hidden`.
        set_run_value(
            daemon.display_name_or_name(),
            &windows::command_line(target),
        )?;
        run_value_names(daemon)
            .skip(1)
            .try_for_each(delete_run_value)
    }

    fn unregister(&self, target: &Target<'_>) -> Result<(), Error> {
        run_value_names(target.daemon).try_for_each(delete_run_value)
    }

    /// Starts the daemon in the background, and waits until it holds its lock.
    ///
    /// It runs the command line the install wrote to the Run key, so it gets the
    /// installed arguments whatever the caller's [`Daemon`] holds.
    fn start(&self, target: &Target<'_>) -> Result<(), Error> {
        let (daemon, paths) = (target.daemon, &target.paths);
        if is_running(daemon, paths) {
            return Ok(());
        }
        files::remove_file(&stop_path(daemon, paths))?;
        let registered = registered_command(daemon).ok_or_else(|| {
            e!(Error::NotInstalled {
                name: daemon.name.clone(),
                scope: Scope::User
            })
        })?;
        // After an install in place, the Run value names a binary other than paths.binary.
        let command = if let Some((program, args)) = windows::split_command(&registered) {
            let mut command = Command::new(program);
            command.raw_arg(args);
            command
        } else {
            let mut command = Command::new(&paths.binary);
            command.args(&daemon.args);
            command
        };
        spawn_hidden(daemon, paths, command)?;
        platform::wait_until(&daemon.name, "start", TIMEOUT, || is_running(daemon, paths))
    }

    /// Asks the daemon to stop, and ends its process if it does not.
    fn stop(&self, target: &Target<'_>) -> Result<(), Error> {
        let (daemon, paths) = (target.daemon, &target.paths);
        if !is_running(daemon, paths) {
            return Ok(());
        }
        let stop_file = stop_path(daemon, paths);
        fs::write(&stop_file, b"").map_err(files::io_error("write", &stop_file))?;
        let stopped =
            platform::wait_until(&daemon.name, "stop", TIMEOUT, || !is_running(daemon, paths));
        if stopped.is_err()
            && let Ok(pid) = fs::read_to_string(pid_path(daemon, paths))
        {
            warn!(
                name = %daemon.name,
                pid = pid.trim(),
                "the daemon did not stop, so its process is ended"
            );
            let taskkill = windows::system_program("taskkill.exe")?;
            platform::run(Command::new(taskkill).args(["/F", "/PID", pid.trim()]))?;
            platform::wait_until(&daemon.name, "stop", TIMEOUT, || !is_running(daemon, paths))?;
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
        let (daemon, paths) = (target.daemon, &target.paths);
        let command = registered_command(daemon);
        let binary = command.as_deref().and_then(windows::command_binary);
        if is_running(daemon, paths) {
            Observation {
                state: RunState::Running,
                pid: fs::read_to_string(pid_path(daemon, paths))
                    .ok()
                    .and_then(|pid| pid.trim().parse().ok()),
                since: None,
                binary,
                args: None,
                definition: None,
                is_unused_package_unit: false,
            }
        } else if command.is_some() {
            Observation {
                binary,
                ..RunState::Stopped.into()
            }
        } else {
            RunState::NotInstalled.into()
        }
    }
}

/// Runs `command` with the daemon's environment, without a console window.
///
/// The output goes to the log, so errors before the daemon opens the log itself
/// are kept.
fn spawn_hidden(daemon: &Daemon, paths: &Paths, mut command: Command) -> Result<(), Error> {
    let (stdout, stderr) = match &paths.log_file {
        Some(log) => {
            if let Some(dir) = log.parent() {
                files::create_dir(dir)?;
            }
            let open = files::io_error("open", log);
            let file = File::options()
                .create(true)
                .append(true)
                .open(log)
                .map_err(&open)?;
            let copy = file.try_clone().map_err(open)?;
            (Stdio::from(file), Stdio::from(copy))
        }
        None => (Stdio::null(), Stdio::null()),
    };
    command
        .envs(daemon.env.iter().map(|(key, value)| (key, value)))
        .env(SCOPE_ENV, Scope::User.as_env_value())
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    windows::spawn_outside_job(&mut command, CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .map(drop)
        .map_err(platform::spawn_error(
            command.get_program().to_string_lossy(),
        ))
}

/// Starts the daemon again without a window and with its environment, if Windows started it.
///
/// Returns whether it did, and so whether this process should exit. A process
/// from `start` has the scope variable set, and a process in a terminal shares
/// the terminal's console. Neither starts again.
pub(crate) fn relaunch_hidden(daemon: &Daemon, paths: &Paths) -> Result<bool, Error> {
    if !needs_relaunch(std::env::var_os(SCOPE_ENV).is_some(), console_processes()) {
        return Ok(false);
    }
    let mut command = Command::new(platform::current_exe()?);
    command.args(std::env::args_os().skip(1));
    spawn_hidden(daemon, paths, command)?;
    Ok(true)
}

/// Returns whether a process must start again to get the daemon's environment.
///
/// At sign-in Windows gives the process a console window of its own, or no
/// console under the `detached` console allocation policy.
fn needs_relaunch(has_scope_env: bool, console_processes: u32) -> bool {
    !has_scope_env && console_processes <= 1
}

/// Returns the number of processes attached to this process's console, or 0 without one.
fn console_processes() -> u32 {
    let mut processes = [0u32; 2];
    // SAFETY: The buffer holds the number of entries passed.
    unsafe {
        GetConsoleProcessList(
            processes.as_mut_ptr(),
            windows::saturating_u32(processes.len()),
        )
    }
}

/// Returns whether a daemon process holds the lock file.
fn is_running(daemon: &Daemon, paths: &Paths) -> bool {
    let Ok(file) = File::options()
        .read(true)
        .write(true)
        .open(lock_path(daemon, paths))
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
    /// Returns an error if another process of the daemon holds the lock.
    pub(crate) fn hold(
        daemon: &Daemon,
        paths: &Paths,
        token: CancellationToken,
    ) -> Result<Self, Error> {
        files::create_dir(&paths.dirs.data)?;
        let lock_file = lock_path(daemon, paths);
        let io_error = files::io_error;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_file)
            .map_err(io_error("open", &lock_file))?;
        // A check for a running daemon takes the lock for a moment, so a busy lock
        // gets a few more tries before it counts as another running daemon.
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
        // start. A second process failing to take the lock leaves the request alone.
        let stop_file = stop_path(daemon, paths);
        files::remove_file(&stop_file)?;
        if let Some(log) = &paths.log_file {
            redirect_output(log)?;
        }
        let pid_file = pid_path(daemon, paths);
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

/// Sets the Run value `name` to `command`.
fn set_run_value(name: &str, command: &str) -> Result<(), Error> {
    let data = wide(command);
    // SAFETY: The strings are null-terminated, and the data has the length passed.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            wide(name).as_ptr(),
            REG_SZ,
            data.as_ptr().cast(),
            windows::saturating_u32(data.len() * 2),
        )
    };
    windows::check_status(status, "write the registry's Run key")
}

/// Deletes the Run value `name`, and succeeds if it does not exist.
fn delete_run_value(name: &str) -> Result<(), Error> {
    let (key, name) = (wide(RUN_KEY), wide(name));
    // SAFETY: The strings are null-terminated.
    let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        return Err(windows::os_error("write the registry's Run key", status));
    }
    Ok(())
}

/// Returns the names the daemon's Run value may have: its display name, then its name.
fn run_value_names(daemon: &Daemon) -> impl Iterator<Item = &str> {
    let display_name = daemon.display_name_or_name();
    std::iter::once(display_name).chain((display_name != daemon.name).then_some(&*daemon.name))
}

/// Returns the command line the Run key starts for the daemon at sign-in.
fn registered_command(daemon: &Daemon) -> Option<String> {
    run_value_names(daemon).find_map(run_value)
}

/// Returns the binary the Run key starts for the daemon at sign-in.
pub(crate) fn registered_binary(daemon: &Daemon) -> Option<PathBuf> {
    registered_command(daemon)
        .as_deref()
        .and_then(windows::command_binary)
}

/// Returns the command line of the Run value `name`, if it exists as a string.
fn run_value(name: &str) -> Option<String> {
    let (key, name) = (wide(RUN_KEY), wide(name));
    let read = |data: *mut u16, len: &mut u32| {
        // SAFETY: The strings are null-terminated, and `data` is null or holds `len` bytes.
        unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                data.cast(),
                len,
            )
        }
    };
    // The first call asks for the size in bytes.
    let mut len = 0u32;
    if read(ptr::null_mut(), &mut len) != ERROR_SUCCESS {
        return None;
    }
    let mut data = vec![0u16; (len as usize).div_ceil(2)];
    if read(data.as_mut_ptr(), &mut len) != ERROR_SUCCESS {
        return None;
    }
    // RegGetValueW ends the string with a null.
    let end = data.iter().position(|&unit| unit == 0);
    data.truncate(end.unwrap_or(data.len()));
    Some(String::from_utf16_lossy(&data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_value_has_the_display_name_and_replaces_the_plain_name() {
        let daemon = Daemon::new("iroh-share").display_name("Iroh Share");
        let target = Target {
            daemon: &daemon,
            scope: Scope::User,
            paths: Paths {
                binary: PathBuf::from(r"C:\Users\a\AppData\Local\Programs\x\iroh-share.exe"),
                definition: None,
                dirs: crate::Dirs {
                    data: PathBuf::from(r"C:\Users\a\AppData\Local\iroh-share"),
                    config: PathBuf::from(r"C:\Users\a\AppData\Roaming\iroh-share"),
                    cache: None,
                },
                log_file: None,
            },
            manager: &RunKey,
        };
        let commands = |step| RunKey.step_commands(step, &target, Shell::PowerShell);

        let register = commands(ServiceStep::Register);
        let unregister = commands(ServiceStep::Unregister);

        assert!(register[1].starts_with("Set-ItemProperty"), "{register:?}");
        assert!(register[1].contains(" -Name 'Iroh Share' "), "{register:?}");
        assert!(register[2].contains(" -Name iroh-share "), "{register:?}");
        assert_eq!(unregister.len(), 2, "{unregister:?}");
        assert!(
            unregister[0].contains(" -Name 'Iroh Share' "),
            "{unregister:?}"
        );
        let plain = Daemon::new("x");
        assert_eq!(run_value_names(&plain).collect::<Vec<_>>(), ["x"]);
    }

    #[test]
    fn only_a_process_windows_started_runs_again() {
        assert!(needs_relaunch(false, 1));
        assert!(needs_relaunch(false, 0));
        assert!(!needs_relaunch(false, 2));
        assert!(!needs_relaunch(true, 1));
        assert!(!needs_relaunch(true, 0));
    }
}
