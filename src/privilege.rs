//! The rights each scope needs.

#[cfg(windows)]
use std::{ffi::c_void, mem, ptr};

use n0_error::e;
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

use crate::{Error, Scope};

/// Checks that the process may install and control services in `scope`.
///
/// A system service needs root or an elevated Windows terminal. Root must not
/// manage a user service on Linux or macOS, because the service would then go
/// into root's home.
pub(crate) fn check(scope: Scope) -> Result<(), Error> {
    let elevated = is_elevated();
    match scope {
        Scope::System if !elevated => {
            let hint = if cfg!(windows) {
                format!(
                    "a system service needs administrator rights. Run the command again in a \
                     terminal opened with \"Run as administrator\": {}",
                    rerun_command()
                )
            } else {
                format!(
                    "a system service needs root. Run the command again with sudo: sudo {}",
                    rerun_command()
                )
            };
            Err(e!(Error::NotPrivileged { hint }))
        }
        Scope::User if elevated && cfg!(unix) => Err(e!(Error::NotPrivileged {
            hint: "a user service belongs to your own user. Run the command again without sudo."
                .into()
        })),
        _ => Ok(()),
    }
}

/// Returns whether the process runs as root, or elevated on Windows.
#[cfg(unix)]
#[must_use]
pub fn is_elevated() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Returns whether the process runs as root, or elevated on Windows.
#[cfg(windows)]
#[must_use]
pub fn is_elevated() -> bool {
    // SAFETY: The token handle is checked before use and closed once. The
    // buffer is a TOKEN_ELEVATION of the size passed.
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) == 0 {
            return false;
        }
        let mut elevation: TOKEN_ELEVATION = mem::zeroed();
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            (&raw mut elevation).cast::<c_void>(),
            crate::windows::saturating_u32(mem::size_of::<TOKEN_ELEVATION>()),
            &raw mut returned,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// Returns whether the process runs as root, or elevated on Windows.
#[cfg(not(any(unix, windows)))]
pub fn is_elevated() -> bool {
    false
}

/// Returns the command line of this process, for the user to run again.
///
/// It names the running binary by its path, because a bare name might find
/// another, such as an older installed copy, in root's search path.
fn rerun_command() -> String {
    let exe = std::env::current_exe()
        .map(std::path::PathBuf::into_os_string)
        .unwrap_or_default();
    std::iter::once(exe)
        .chain(std::env::args_os().skip(1))
        .map(|arg| shell_escape::escape(arg.to_string_lossy().into_owned().into()).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}
