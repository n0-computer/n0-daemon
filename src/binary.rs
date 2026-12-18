//! Copying the binary into place and removing it.

use std::{fs, path::Path};

use crate::{Error, files};

/// Returns whether `a` and `b` are the same file.
pub(crate) fn is_same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Copies the binary at `from` to `to`, replacing a binary that may be running.
#[cfg(unix)]
pub(crate) fn install(from: &Path, to: &Path) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt as _;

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

/// Copies the binary at `from` to `to`, replacing a binary that may be running.
///
/// Windows cannot overwrite a running binary but can rename it, so the old
/// binary moves aside first and is removed once it is no longer running.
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
    Ok(())
}

/// Returns where [`install`] moves a running binary aside on Windows.
#[cfg(windows)]
fn old_path(binary: &Path) -> std::path::PathBuf {
    binary.with_extension("exe.old")
}

/// Removes the installed binary.
#[cfg(unix)]
pub(crate) fn remove(path: &Path) -> Result<(), Error> {
    files::remove_file(path)
}

/// Removes the installed binary and its directory.
///
/// Windows cannot delete a running binary, and uninstalling usually runs the
/// installed binary itself. Then a detached `cmd` deletes it once this
/// process has exited. A daemon that just stopped may still hold its binary
/// for a moment, so removal is retried.
#[cfg(windows)]
pub(crate) fn remove(path: &Path) -> Result<(), Error> {
    use std::{
        os::windows::process::CommandExt as _,
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use n0_error::e;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const RETRY_FOR: Duration = Duration::from_secs(5);

    files::remove_file(&old_path(path)).ok();
    let dir = path.parent();
    let is_running_binary = is_same(path, &std::env::current_exe().unwrap_or_default());
    let start = Instant::now();
    let removed = loop {
        match files::remove_file(path) {
            Err(_) if !is_running_binary && start.elapsed() < RETRY_FOR => {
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
            tracing::debug!("deleting {} after exit: {err}", path.display());
            let mut script = format!(
                "/C ping -n 3 127.0.0.1 >NUL & del /F /Q \"{}\"",
                path.display()
            );
            if let Some(dir) = dir {
                script.push_str(&format!(" & rmdir \"{}\"", dir.display()));
            }
            let mut command = Command::new(crate::windows::system_program("cmd.exe")?);
            command
                .raw_arg(&script)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            crate::windows::spawn_detached(&mut command)
                .map(drop)
                .map_err(|source| {
                    e!(Error::Spawn {
                        command: format!("cmd.exe {script}"),
                        source
                    })
                })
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
    tracing::debug!("removing the quarantine attribute: {removed:?}");
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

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
