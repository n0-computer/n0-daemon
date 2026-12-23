//! File operations the backends share.

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::{
    fs, io,
    io::Write as _,
    path::{Path, PathBuf},
};

use n0_error::e;

use crate::Error;

/// Creates a directory and its parents with mode 0755.
pub(crate) fn create_dir(path: &Path) -> Result<(), Error> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    // The umask of root may let others write a directory it creates.
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o755);
    builder.create(path).map_err(io_error("create", path))
}

/// Removes a file, and succeeds if it is already gone.
pub(crate) fn remove_file(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io_error("remove", path)(err)),
        _ => Ok(()),
    }
}

/// Removes a directory and its contents without following links, and succeeds if it is missing.
pub(crate) fn remove_dir_all(path: &Path) -> Result<(), Error> {
    match fs::remove_dir_all(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io_error("remove", path)(err)),
        _ => Ok(()),
    }
}

/// Writes a world-readable file through a temporary file, so no reader sees it half written.
pub(crate) fn write_file(path: &Path, contents: &str) -> Result<(), Error> {
    if let Some(parent) = path.parent() {
        create_dir(parent)?;
    }
    replace(path, |file| file.write_all(contents.as_bytes()))
}

/// Replaces `path` with a new file that `write` fills, through a hidden temporary file beside it.
pub(crate) fn replace(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> Result<(), Error> {
    let name = path.file_name().unwrap_or_default().display();
    let temp = path.with_file_name(format!(".{name}.n0-daemon.tmp"));
    let replaced = create_new(&temp)
        .and_then(|mut file| write(&mut file))
        .map_err(io_error("write", &temp))
        .and_then(|()| fs::rename(&temp, path).map_err(io_error("replace", path)));
    if replaced.is_err() {
        remove_file(&temp).ok();
    }
    replaced
}

/// Creates a new file, readable by everyone, after it removes an old one or a planted link.
pub(crate) fn create_new(path: &Path) -> io::Result<fs::File> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o644);
    options.open(path)
}

/// Checks that `path` holds no control character, because a newline would end a line of a script.
pub(crate) fn check_path(path: &Path) -> Result<(), Error> {
    let text = path.to_string_lossy();
    if text.chars().any(char::is_control) {
        return Err(e!(Error::InvalidText {
            text: text.into_owned()
        }));
    }
    Ok(())
}

/// Checks that only root can change `path` and the directories above it, also where links lead.
#[cfg(unix)]
pub(crate) fn check_root_only(path: &Path) -> Result<(), Error> {
    let resolved = path.ancestors().find_map(|path| path.canonicalize().ok());
    let resolved = resolved.iter().flat_map(|path| path.ancestors());
    for dir in path.ancestors().chain(resolved) {
        let metadata = match fs::metadata(dir) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(io_error("inspect", dir)(err)),
        };
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            return Err(e!(Error::InsecureDirectory {
                path: dir.into(),
                reason: "a user other than root can change it. Let only root change it, or \
                         install a user service"
            }));
        }
    }
    Ok(())
}

/// Returns a function that wraps an IO error about `path`.
pub(crate) fn io_error(action: &'static str, path: &Path) -> impl Fn(io::Error) -> Error {
    let path: PathBuf = path.into();
    move |source| {
        e!(Error::Io {
            action,
            path: path.clone(),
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

    #[test]
    fn check_path_rejects_a_newline() {
        let err = check_path(Path::new("/tmp/a\nb")).unwrap_err();

        assert!(matches!(err, Error::InvalidText { .. }), "{err}");
        assert!(check_path(Path::new("/tmp/a b")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn check_root_only_rejects_a_directory_the_user_owns() {
        let dir = tempfile::tempdir().unwrap();

        let err = check_root_only(&dir.path().join("bin")).unwrap_err();

        assert!(matches!(err, Error::InsecureDirectory { .. }), "{err}");
    }
}
