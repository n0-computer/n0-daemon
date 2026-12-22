//! Helpers the service managers share.

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::process::Command;
#[cfg(any(target_os = "macos", windows))]
use std::time::Instant;
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use n0_error::e;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use tracing::debug;

use crate::{Error, files};

/// The size above which [`rotate_log`] moves a log file's contents aside.
const MAX_LOG_SIZE: u64 = 5 * 1024 * 1024;
/// How much of a log file [`tail_start`] reads at a time.
const TAIL_CHUNK: u64 = 64 * 1024;

/// Runs a command of the service manager, and returns what it printed.
///
/// # Errors
///
/// Returns an error if the command cannot run or fails. The error holds what the
/// command printed to standard error.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn run(command: &mut Command) -> Result<String, Error> {
    let line = command_line(command);
    debug!(command = %line, "running a command");
    let output = command.output().map_err(spawn_error(line.clone()))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let printed = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    Err(e!(Error::Command {
        command: line,
        output: if printed.is_empty() {
            output.status.to_string()
        } else {
            printed.to_string()
        }
    }))
}

/// Runs a command with the terminal's standard streams, such as a log viewer.
#[cfg(target_os = "linux")]
pub(crate) fn run_attached(command: &mut Command) -> Result<(), Error> {
    let line = command_line(command);
    let status = command.status().map_err(spawn_error(line.clone()))?;
    if status.success() {
        Ok(())
    } else {
        Err(e!(Error::Command {
            command: line,
            output: status.to_string()
        }))
    }
}

/// Returns a function to turn the start failure of `command` into an error.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn spawn_error(command: impl Into<String>) -> impl FnOnce(io::Error) -> Error {
    let command = command.into();
    move |source| e!(Error::Spawn { command, source })
}

/// Returns a command line for messages.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn command_line(command: &Command) -> String {
    std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns the path of the running binary.
pub(crate) fn current_exe() -> Result<PathBuf, Error> {
    let exe = std::env::current_exe().map_err(|source| {
        e!(Error::Os {
            action: "find the running binary",
            source
        })
    })?;
    files::check_path(&exe)?;
    Ok(exe)
}

/// Waits until `done` returns true, and checks every 100 milliseconds.
///
/// # Errors
///
/// Returns an error if `done` is still false after `timeout`.
#[cfg(any(target_os = "macos", windows))]
pub(crate) fn wait_until(
    name: &str,
    what: &'static str,
    timeout: Duration,
    mut done: impl FnMut() -> bool,
) -> Result<(), Error> {
    let start = Instant::now();
    while !done() {
        if start.elapsed() >= timeout {
            return Err(e!(Error::Timeout {
                name: name.to_string(),
                what,
                seconds: timeout.as_secs()
            }));
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Writes a log file to standard output.
///
/// With `lines`, it starts at the last lines. With `follow`, it keeps writing
/// what is appended.
pub(crate) fn print_log_file(path: &Path, lines: Option<usize>, follow: bool) -> Result<(), Error> {
    let io_error = files::io_error("read", path);
    let mut file = File::open(path).map_err(&io_error)?;
    if let Some(lines) = lines {
        let start = tail_start(&mut file, lines).map_err(&io_error)?;
        file.seek(SeekFrom::Start(start)).map_err(&io_error)?;
    }
    let mut stdout = io::stdout();
    io::copy(&mut file, &mut stdout).map_err(&io_error)?;
    if !follow {
        return Ok(());
    }
    loop {
        thread::sleep(Duration::from_millis(250));
        let position = file.stream_position().map_err(&io_error)?;
        let length = file.metadata().map_err(&io_error)?.len();
        if length < position {
            file.seek(SeekFrom::Start(0)).map_err(&io_error)?;
        }
        io::copy(&mut file, &mut stdout).map_err(&io_error)?;
        stdout.flush().map_err(&io_error)?;
    }
}

/// Returns the offset where the last `lines` lines of `file` start.
fn tail_start(file: &mut File, lines: usize) -> io::Result<u64> {
    let len = file.metadata()?.len();
    if lines == 0 {
        return Ok(len);
    }
    let mut newlines = 0;
    let mut end = len;
    let mut chunk = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(TAIL_CHUNK);
        file.seek(SeekFrom::Start(start))?;
        chunk.clear();
        (&mut *file).take(end - start).read_to_end(&mut chunk)?;
        for (position, &byte) in chunk.iter().enumerate().rev() {
            let offset = start + position as u64;
            // The newline that ends the last line starts no line after it.
            if byte == b'\n' && offset + 1 < len {
                newlines += 1;
                if newlines == lines {
                    return Ok(offset + 1);
                }
            }
        }
        end = start;
    }
    Ok(0)
}

/// Returns where [`rotate_log`] moves the contents of the log at `path`.
pub(crate) fn previous_log(path: &Path) -> PathBuf {
    path.with_extension("previous.log")
}

/// Moves a large log file's contents to `<name>.previous.log` and empties it.
///
/// It copies and truncates the file in place, because launchd keeps the file
/// open for the daemon's output.
pub(crate) fn rotate_log(path: &Path) -> Result<(), Error> {
    if !path.metadata().is_ok_and(|m| m.len() > MAX_LOG_SIZE) {
        return Ok(());
    }
    let previous = previous_log(path);
    File::open(path)
        .and_then(|mut log| std::io::copy(&mut log, &mut files::create_new(&previous)?))
        .map_err(files::io_error("rotate", path))?;
    File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_len(0))
        .map_err(files::io_error("truncate", path))
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write};

    use super::*;

    #[test]
    fn tail_start_finds_the_last_lines() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("d.log");
        let tail = |contents: &str, lines| {
            fs::write(&log, contents).unwrap();
            tail_start(&mut File::open(&log).unwrap(), lines).unwrap()
        };

        assert_eq!(tail("a\nb\nc\n", 2), 2);
        assert_eq!(tail("a\nb\nc", 2), 2);
        assert_eq!(tail("a\nb\nc\n", 5), 0);
        assert_eq!(tail("a\nb\nc\n", 0), 6);
    }

    #[test]
    fn rotate_log_keeps_small_logs() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("d.log");
        fs::write(&log, b"small").unwrap();

        rotate_log(&log).unwrap();

        assert_eq!(fs::read(&log).unwrap(), b"small");
        assert!(!dir.path().join("d.previous.log").exists());
    }

    #[test]
    fn rotate_log_keeps_the_open_handle_writing_to_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("d.log");
        let mut output = File::options()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        let contents = vec![b'x'; usize::try_from(MAX_LOG_SIZE).unwrap() + 1];
        output.write_all(&contents).unwrap();

        rotate_log(&log).unwrap();
        output.write_all(b"new\n").unwrap();

        assert_eq!(
            fs::read(dir.path().join("d.previous.log")).unwrap(),
            contents
        );
        assert_eq!(fs::read(&log).unwrap(), b"new\n");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn run_reports_what_a_failing_command_printed() {
        let err = run(Command::new("sh").args(["-c", "echo oops >&2; exit 3"])).unwrap_err();

        assert!(err.to_string().contains("oops"), "{err}");
    }
}
