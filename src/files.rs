//! File operations the backends share.

use std::{
    fs, io,
    io::Write as _,
    path::{Path, PathBuf},
};

use n0_error::e;

use crate::Error;

/// Creates a directory and its parents.
pub(crate) fn create_dir(path: &Path) -> Result<(), Error> {
    fs::create_dir_all(path).map_err(io_error("create", path))
}

/// Removes a file, and succeeds if it is already gone.
pub(crate) fn remove_file(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io_error("remove", path)(err)),
        _ => Ok(()),
    }
}

/// Removes a directory and everything in it, and succeeds if it is already gone.
///
/// Links inside are removed, and what they point to is kept.
pub(crate) fn remove_dir_all(path: &Path) -> Result<(), Error> {
    match fs::remove_dir_all(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io_error("remove", path)(err)),
        _ => Ok(()),
    }
}

/// Writes a world-readable file through a temporary file, so it is never seen half written.
pub(crate) fn write_file(path: &Path, contents: &str) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        create_dir(parent)?;
    }
    let temp = path.with_extension("n0-daemon.tmp");
    let written = create_new(&temp)
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .map_err(io_error("write", &temp))
        .and_then(|()| fs::rename(&temp, path).map_err(io_error("replace", path)));
    if written.is_err() {
        remove_file(&temp).ok();
    }
    written
}

/// Creates a file that did not exist, readable by everyone, after removing a stale one.
///
/// Creating it new means a link planted at `path` is never followed.
pub(crate) fn create_new(path: &Path) -> io::Result<fs::File> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o644);
    }
    options.open(path)
}

/// Checks that only root can change `dir` and the directories above it.
///
/// A root service must not run a binary that another user can replace.
///
/// # Errors
///
/// With [`Error::InsecureDirectory`] for the first directory another user can change.
#[cfg(unix)]
pub(crate) fn check_root_only(dir: &Path) -> Result<(), Error> {
    use std::os::unix::fs::MetadataExt as _;

    for dir in dir.ancestors() {
        let metadata = match fs::metadata(dir) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error("inspect", dir)(err)),
        };
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(e!(Error::InsecureDirectory {
                path: dir.into(),
                reason: "a user other than root can change it"
            }));
        }
    }
    Ok(())
}

/// Returns a function that wraps an IO error about `path`.
pub(crate) fn io_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Error {
    let path: PathBuf = path.into();
    move |source| {
        e!(Error::Io {
            action,
            path,
            source
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_file_replaces_the_file_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unit");
        fs::write(&path, "old").unwrap();

        write_file(&path, "new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn create_new_does_not_follow_a_planted_link() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        let temp = dir.path().join("temp");
        fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, &temp).unwrap();

        create_new(&temp).unwrap().write_all(b"x").unwrap();

        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn check_root_only_rejects_a_directory_the_user_owns() {
        let dir = tempfile::tempdir().unwrap();

        let err = check_root_only(&dir.path().join("bin")).unwrap_err();

        assert!(matches!(err, Error::InsecureDirectory { .. }), "{err}");
    }
}
