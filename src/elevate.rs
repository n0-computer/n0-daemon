//! Running the command again with the rights a system service needs.

use std::{env, ffi::OsString};

use n0_error::e;

use crate::Error;

/// Runs this process's command again as root through sudo, with `extra` arguments appended.
///
/// Returns the copy's exit code, or `None` if sudo is not installed.
#[cfg(unix)]
pub(crate) fn rerun(_name: &str, extra: Vec<OsString>) -> Result<Option<i32>, Error> {
    use std::{io, process::Command};

    let mut command = Command::new("sudo");
    command
        .arg("--")
        .arg(current_exe()?)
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

/// Runs this process's command again elevated, after a UAC prompt, with `extra` arguments and
/// the path of a file for its output appended.
///
/// The copy runs without a window and writes to that file, and this process
/// prints what it writes. Returns the copy's exit code.
#[cfg(windows)]
pub(crate) fn rerun(name: &str, extra: Vec<OsString>) -> Result<Option<i32>, Error> {
    use std::{
        io::{self, Write as _},
        mem,
    };

    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError, WAIT_FAILED, WAIT_OBJECT_0},
        System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject},
        UI::{
            Shell::{
                SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
            },
            WindowsAndMessaging::SW_HIDE,
        },
    };

    use crate::{files, windows::wide};

    let exe = current_exe()?;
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
    info.cbSize = mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.nShow = SW_HIDE;
    // SAFETY: The strings outlive the call, and the structure has its size set.
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        // SAFETY: GetLastError has no preconditions.
        let code = unsafe { GetLastError() };
        files::remove_file(&output)?;
        if code == ERROR_CANCELLED {
            return Err(e!(Error::Cancelled));
        }
        return Err(e!(Error::Os {
            action: "run the command as administrator",
            source: io::Error::from_raw_os_error(code as i32)
        }));
    }
    let process = info.hProcess;
    if process.is_null() {
        files::remove_file(&output)?;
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
    loop {
        print();
        // SAFETY: The process handle stays open until it is closed below.
        match unsafe { WaitForSingleObject(process, 200) } {
            WAIT_OBJECT_0 => break,
            WAIT_FAILED => {
                // SAFETY: As above.
                unsafe { WaitForSingleObject(process, INFINITE) };
                break;
            }
            _ => {}
        }
    }
    print();
    let mut code = 1u32;
    // SAFETY: The handle is open, and is closed once, here.
    unsafe {
        GetExitCodeProcess(process, &mut code);
        CloseHandle(process);
    }
    files::remove_file(&output)?;
    Ok(Some(code as i32))
}

/// Returns `None`, because this platform has no way to elevate.
#[cfg(not(any(unix, windows)))]
pub(crate) fn rerun(_name: &str, _extra: Vec<OsString>) -> Result<Option<i32>, Error> {
    Ok(None)
}

/// Sends standard output and error to the file the command's unelevated original prints.
#[cfg(windows)]
pub(crate) fn send_output_to(path: &std::path::Path) -> Result<(), Error> {
    use std::{
        fs::File,
        io,
        os::windows::{
            fs::{MetadataExt as _, OpenOptionsExt as _},
            io::IntoRawHandle as _,
        },
    };

    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT},
        System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle},
    };

    use crate::files;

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
    // The handle stays open for the rest of the process.
    let handle = file.into_raw_handle();
    // SAFETY: The handle is a valid file handle that is never closed.
    unsafe {
        SetStdHandle(STD_OUTPUT_HANDLE, handle);
        SetStdHandle(STD_ERROR_HANDLE, handle);
    }
    Ok(())
}

/// Returns the path of the running binary.
#[cfg(any(unix, windows))]
fn current_exe() -> Result<std::path::PathBuf, Error> {
    env::current_exe().map_err(|source| {
        e!(Error::Os {
            action: "find the running binary",
            source
        })
    })
}
