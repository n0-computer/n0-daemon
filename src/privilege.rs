//! The rights each scope needs.

use n0_error::e;
#[cfg(windows)]
use windows_sys::Win32::Security::{TOKEN_ELEVATION, TokenElevation};

use crate::{Error, Scope, script::Shell};

/// Checks that the process may install and control services in `scope`.
///
/// A system service needs root, or administrator rights on Windows. Root must
/// not manage a user service on Linux or macOS, because the service would then
/// go into root's home.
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

/// Returns whether the process runs as root, or with administrator rights on Windows.
#[cfg(unix)]
#[must_use]
pub fn is_elevated() -> bool {
    rustix::process::geteuid().is_root()
}

/// Returns whether the process runs as root, or with administrator rights on Windows.
#[cfg(windows)]
#[must_use]
pub fn is_elevated() -> bool {
    crate::windows::token_information(TokenElevation).is_ok_and(|buffer| {
        // SAFETY: The buffer holds a TOKEN_ELEVATION.
        unsafe { (*buffer.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated != 0 }
    })
}

/// Returns the command line of this process, for the user to run again in sh or PowerShell.
///
/// It names the running binary by its path, because a bare name might find
/// another, such as an older installed copy, in root's search path.
fn rerun_command() -> String {
    let exe = std::env::current_exe()
        .map(std::path::PathBuf::into_os_string)
        .unwrap_or_default();
    let shell = Shell::new(Scope::User);
    let line = std::iter::once(exe)
        .chain(std::env::args_os().skip(1))
        .map(|arg| shell.quote(&arg.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ");
    // PowerShell runs a quoted program only after the call operator.
    if shell == Shell::PowerShell {
        format!("& {line}")
    } else {
        line
    }
}
