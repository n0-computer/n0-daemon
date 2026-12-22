//! Copies the service's binary into place, and removes it.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::{fs, path::Path};
#[cfg(windows)]
use std::{
    os::windows::process::CommandExt as _,
    process::Stdio,
    thread,
    time::{Duration, Instant},
};

#[cfg(any(windows, target_os = "macos"))]
use tracing::debug;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::{Error, files};

/// How long a removal of a Windows binary retries while the binary is still in use.
#[cfg(windows)]
const REMOVE_RETRY_FOR: Duration = Duration::from_secs(5);

/// Returns whether `a` and `b` are the same file.
pub(crate) fn is_same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Copies the binary at `from` to `to`, and replaces the binary there even if it runs.
#[cfg(unix)]
pub(crate) fn install(from: &Path, to: &Path) -> Result<(), Error> {
    let dir = to.parent().unwrap_or(Path::new("/"));
    files::create_dir(dir)?;
    let file_name = to.file_name().unwrap_or_default().to_string_lossy();
    let temp = dir.join(format!(".{file_name}.n0-daemon.tmp"));
    let copied = files::create_new(&temp)
        .and_then(|mut file| {
            std::io::copy(&mut fs::File::open(from)?, &mut file)?;
            file.set_permissions(fs::Permissions::from_mode(0o755))
        })
        .map_err(files::io_error("copy the binary to", &temp));
    #[cfg(target_os = "macos")]
    if copied.is_ok() {
        unquarantine(&temp);
    }
    // A rename replaces the directory entry, so a running copy of the old
    // binary keeps its file.
    let installed =
        copied.and_then(|()| fs::rename(&temp, to).map_err(files::io_error("replace", to)));
    if installed.is_err() {
        files::remove_file(&temp).ok();
    }
    installed
}

/// Copies the binary at `from` to `to`, and replaces the binary there even if it runs.
///
/// Windows cannot overwrite a running binary, but it can rename it. The old
/// binary therefore moves aside first, and is removed once it no longer runs.
#[cfg(windows)]
pub(crate) fn install(from: &Path, to: &Path) -> Result<(), Error> {
    if let Some(dir) = to.parent() {
        files::create_dir(dir)?;
    }
    let old = old_path(to);
    files::remove_file(&old).ok();
    let moved_aside = to.exists();
    if moved_aside {
        fs::rename(to, &old).map_err(files::io_error("move aside", to))?;
    }
    if let Err(source) = fs::copy(from, to) {
        if moved_aside {
            fs::rename(&old, to).ok();
        }
        return Err(files::io_error("copy the binary to", to)(source));
    }
    files::remove_file(&old).ok();
    // A copy of a download keeps the mark of the web, and Windows can warn when a
    // marked program starts. On macOS, `unquarantine` does the same job.
    let mut mark = to.as_os_str().to_owned();
    mark.push(":Zone.Identifier");
    files::remove_file(Path::new(&mark)).ok();
    Ok(())
}

/// Returns where [`install`] moves a running binary aside on Windows.
pub(crate) fn old_path(binary: &Path) -> std::path::PathBuf {
    binary.with_extension("exe.old")
}

/// Removes the installed binary.
#[cfg(unix)]
pub(crate) fn remove(path: &Path) -> Result<(), Error> {
    files::remove_file(path)
}

/// Removes the installed binary and its directory.
///
/// Windows cannot remove a running binary, and the uninstall usually runs from
/// that binary. Then a PowerShell process in the background removes it once no
/// process runs it. A daemon that just stopped may still hold its binary for a
/// moment, so the removal retries.
#[cfg(windows)]
pub(crate) fn remove(path: &Path) -> Result<(), Error> {
    files::remove_file(&old_path(path)).ok();
    let dir = path.parent();
    let is_running_binary = is_same(path, &std::env::current_exe().unwrap_or_default());
    let start = Instant::now();
    let removed = loop {
        match files::remove_file(path) {
            Err(_) if !is_running_binary && start.elapsed() < REMOVE_RETRY_FOR => {
                thread::sleep(Duration::from_millis(200));
            }
            result => break result,
        }
    };
    match removed {
        Ok(()) => {
            if let Some(dir) = dir {
                fs::remove_dir(dir).ok();
            }
            Ok(())
        }
        Err(err) if is_running_binary => {
            debug!(path = %path.display(), %err, "removing the binary once no process runs it");
            let quote = |path: &Path| crate::script::literal(&path.to_string_lossy());
            let rmdir = dir
                .map(|dir| format!("; Remove-Item -LiteralPath {}", quote(dir)))
                .unwrap_or_default();
            // The first run of the command may run the binary too.
            let script = format!(
                "Get-Process | Where-Object Path -eq {binary} | Wait-Process -Timeout 60 \
                 -ErrorAction SilentlyContinue; Remove-Item -Force -LiteralPath {binary}{rmdir}",
                binary = quote(path)
            );
            let mut command = crate::windows::powershell(&script)?;
            command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            crate::windows::spawn_detached(&mut command)
                .map(drop)
                .map_err(crate::platform::spawn_error(format!(
                    "powershell.exe -Command {script}"
                )))
        }
        Err(err) => Err(err),
    }
}

/// Removes the quarantine attribute a download carries, so launchd may run the copy.
#[cfg(target_os = "macos")]
fn unquarantine(path: &Path) {
    let removed = std::process::Command::new("/usr/bin/xattr")
        .args(["-d", "com.apple.quarantine"])
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    debug!(?removed, "removed the quarantine attribute");
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn install_replaces_the_binary_and_makes_it_executable() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("new");
        let to = dir.path().join("bin/daemon");
        fs::write(&from, b"new").unwrap();
        fs::create_dir(dir.path().join("bin")).unwrap();
        fs::write(&to, b"old").unwrap();

        install(&from, &to).unwrap();

        assert_eq!(fs::read(&to).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&to).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(fs::read_dir(dir.path().join("bin")).unwrap().count(), 1);
    }

    #[test]
    fn install_leaves_nothing_behind_when_the_source_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("bin/daemon");

        install(&dir.path().join("missing"), &to).unwrap_err();

        assert_eq!(fs::read_dir(dir.path().join("bin")).unwrap().count(), 0);
    }

    #[test]
    fn is_same_follows_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        let link = dir.path().join("link");
        fs::write(&file, b"").unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();

        assert!(is_same(&file, &link));
        assert!(!is_same(&file, &dir.path().join("missing")));
    }
}
