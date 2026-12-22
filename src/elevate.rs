//! Running the command again with the rights a system service needs.

#[cfg(unix)]
use std::process::Command;
use std::{env, ffi::OsString, io};
#[cfg(windows)]
use std::{
    fs::File,
    io::Write as _,
    mem,
    os::windows::{
        fs::{MetadataExt as _, OpenOptionsExt as _},
        io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    },
    path::Path,
};

use n0_error::e;
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{ERROR_CANCELLED, GetLastError, WAIT_TIMEOUT},
    Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT},
    System::Threading::{GetExitCodeProcess, WaitForSingleObject},
    UI::{
        Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
        WindowsAndMessaging::SW_HIDE,
    },
};

use crate::Error;
#[cfg(windows)]
use crate::{files, windows::wide};

/// Runs this process's command again as root through sudo, with `extra` arguments appended.
///
/// Returns the exit code of the second run, or `None` if sudo is not installed.
#[cfg(unix)]
pub(crate) fn rerun(_name: &str, extra: Vec<OsString>) -> Result<Option<i32>, Error> {
    let mut command = Command::new("sudo");
    command
        .arg("--")
        .arg(crate::platform::current_exe()?)
        .args(env::args_os().skip(1))
        .args(extra);
    match command.status() {
        Ok(status) => Ok(Some(status.code().unwrap_or(1))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(e!(Error::Spawn {
            command: "sudo".into(),
            source
        })),
    }
}

/// Runs this process's command again with admin rights, after a UAC prompt.
///
/// The second run gets `extra` arguments, and then the path of a file for its
/// output. It runs without a window and writes to that file, and this process
/// prints the file. Returns the exit code of the second run.
#[cfg(windows)]
pub(crate) fn rerun(name: &str, extra: Vec<OsString>) -> Result<Option<i32>, Error> {
    let exe = crate::platform::current_exe()?;
    let output = env::temp_dir().join(format!("{name}.{}.elevated.log", std::process::id()));
    files::create_new(&output).map_err(files::io_error("create", &output))?;
    let mut reader = std::fs::File::open(&output).map_err(files::io_error("open", &output))?;
    let parameters = env::args_os()
        .skip(1)
        .chain(extra)
        .chain([output.clone().into_os_string()])
        .map(|arg| shell_escape::windows::escape(arg.to_string_lossy()).into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let (verb, file, parameters) = (wide("runas"), wide(&exe), wide(&parameters));
    // SAFETY: The structure is plain data, for which zero is a valid value.
    let mut info: SHELLEXECUTEINFOW = unsafe { mem::zeroed() };
    info.cbSize = crate::windows::saturating_u32(mem::size_of::<SHELLEXECUTEINFOW>());
    // The process handle gives the second run's exit code. With NOASYNC the call returns
    // once the second run starts, as a thread without a message loop needs.
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.nShow = SW_HIDE;
    // SAFETY: The strings outlive the call, and the structure has its size set.
    if unsafe { ShellExecuteExW(&raw mut info) } == 0 {
        // SAFETY: GetLastError has no preconditions.
        let code = unsafe { GetLastError() };
        files::remove_file(&output).ok();
        if code == ERROR_CANCELLED {
            return Err(e!(Error::Cancelled));
        }
        return Err(crate::windows::os_error(
            "run the command as administrator",
            code,
        ));
    }
    if info.hProcess.is_null() {
        files::remove_file(&output).ok();
        return Err(e!(Error::Os {
            action: "run the command as administrator",
            source: io::Error::other("Windows started no process")
        }));
    }
    let mut stdout = io::stdout();
    let mut print = || {
        // The output is only shown, so a failure to show it is not an error.
        io::copy(&mut reader, &mut stdout).ok();
        stdout.flush().ok();
    };
    // SAFETY: ShellExecuteExW opened the handle for this process to close.
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    // SAFETY: The handle is open.
    while unsafe { WaitForSingleObject(process.as_raw_handle(), 200) } == WAIT_TIMEOUT {
        print();
    }
    print();
    let mut code = 1u32;
    // SAFETY: The handle is open.
    unsafe { GetExitCodeProcess(process.as_raw_handle(), &raw mut code) };
    // The command is done, so a temporary file left behind is no error.
    files::remove_file(&output).ok();
    Ok(Some(code.cast_signed()))
}

/// Sends standard output and error to `path`, for the first run to print.
#[cfg(windows)]
pub(crate) fn send_output_to(path: &Path) -> Result<(), Error> {
    let file = File::options()
        .append(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(files::io_error("open", path))?;
    let metadata = file.metadata().map_err(files::io_error("open", path))?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(files::io_error("open", path)(io::Error::other(
            "it is not a plain file",
        )));
    }
    crate::windows::set_output(file);
    Ok(())
}
