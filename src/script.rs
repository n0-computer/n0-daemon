//! Commands for the user to run, for a plan done by hand.

use std::path::Path;

use crate::{Scope, binary, privilege};

/// Characters a PowerShell argument may hold without quotes.
const POWERSHELL_PLAIN: &str = "-_./\\:=";

/// The shell a plan's commands are written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shell {
    /// A POSIX shell, with `sudo` before each command when `is_sudo` is set.
    Sh {
        /// Whether commands need sudo.
        is_sudo: bool,
    },
    /// Windows PowerShell.
    PowerShell,
}

impl Shell {
    /// Returns the shell of this platform for commands in `scope`.
    ///
    /// Commands for the system scope get sudo on Unix, unless this process runs as root.
    pub(crate) fn new(scope: Scope) -> Self {
        if cfg!(windows) {
            Shell::PowerShell
        } else {
            Shell::Sh {
                is_sudo: scope == Scope::System && !privilege::is_elevated(),
            }
        }
    }

    /// Returns where to run the commands, if the commands do not say.
    pub(crate) fn where_to_run(self, scope: Scope) -> Option<&'static str> {
        match (self, scope) {
            (Shell::Sh { .. }, _) => None,
            (Shell::PowerShell, Scope::System) => {
                Some("Run the commands in PowerShell opened with \"Run as administrator\".")
            }
            (Shell::PowerShell, Scope::User) => Some("Run the commands in PowerShell."),
        }
    }

    /// Returns `text` as a comment.
    #[allow(
        clippy::unused_self,
        reason = "sh and PowerShell share the comment syntax"
    )]
    pub(crate) fn comment(self, text: &str) -> String {
        format!("# {text}")
    }

    /// Returns `word` quoted where it needs quotes.
    pub(crate) fn quote(self, word: &str) -> String {
        match self {
            Shell::Sh { .. } => shell_escape::unix::escape(word.into()).into_owned(),
            Shell::PowerShell => {
                let is_plain = !word.is_empty()
                    && word
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || POWERSHELL_PLAIN.contains(c));
                if is_plain {
                    word.to_string()
                } else {
                    literal(word)
                }
            }
        }
    }

    /// Returns the command line of `program` and `args`, with sudo if the shell needs it.
    pub(crate) fn command<'a>(
        self,
        program: &str,
        args: impl IntoIterator<Item = &'a str>,
    ) -> String {
        let mut line = match self {
            Shell::Sh { is_sudo: true } => format!("sudo {program}"),
            Shell::Sh { is_sudo: false } | Shell::PowerShell => program.to_string(),
        };
        for arg in args {
            line.push(' ');
            line.push_str(&self.quote(arg));
        }
        line
    }

    /// Returns the command creating the directory `path` and its parents.
    pub(crate) fn make_dir(self, path: &Path) -> String {
        let path = path.to_string_lossy();
        match self {
            Shell::Sh { .. } => self.command("mkdir", ["-p", &path]),
            Shell::PowerShell => format!(
                "New-Item -ItemType Directory -Force -Path {} | Out-Null",
                self.quote(&path)
            ),
        }
    }

    /// Returns the commands copying the executable `from` to `to`.
    pub(crate) fn copy_binary(self, from: &Path, to: &Path) -> Vec<String> {
        if let Some(install) = self.install_with_dirs("0755", &from.to_string_lossy(), to) {
            return vec![install];
        }
        let mut commands = self.parent_dir(to);
        let old = binary::old_path(to);
        let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
        match self {
            Shell::Sh { .. } => commands.push(self.command("install", ["-m", "0755", &from, &to])),
            Shell::PowerShell => {
                let (from, to) = (self.quote(&from), self.quote(&to));
                let moved = self.quote(&old.to_string_lossy());
                // Windows can rename a running binary, but not overwrite it.
                commands.extend([
                    format!(
                        "if (Test-Path -LiteralPath {to}) \
                         {{ Move-Item -Force -LiteralPath {to} -Destination {moved} }}"
                    ),
                    format!("Copy-Item -Force -LiteralPath {from} -Destination {to}"),
                    format!("Unblock-File -LiteralPath {to}"),
                    self.remove_file(&old),
                ]);
            }
        }
        commands
    }

    /// Returns the commands removing the installed binary, and on Windows its directory too.
    pub(crate) fn remove_binary(self, path: &Path) -> Vec<String> {
        let Shell::PowerShell = self else {
            return vec![self.remove_file(path)];
        };
        let mut commands = vec![
            self.remove_file(&binary::old_path(path)),
            format!(
                "Remove-Item -Force -LiteralPath {}",
                self.quote(&path.to_string_lossy())
            ),
        ];
        // Directory.Delete fails on a directory that holds files.
        commands.extend(path.parent().map(|dir| {
            let dir = literal(&dir.to_string_lossy());
            format!("try {{ [System.IO.Directory]::Delete({dir}) }} catch {{}}")
        }));
        commands
    }

    /// Returns the commands writing what the command line `command` prints to the file `path`.
    ///
    /// A failing command writes nothing, because an empty unit masks a package's.
    pub(crate) fn write_output(self, command: &str, path: &Path) -> Vec<String> {
        let output = format!("definition=$({command}) && printf '%s\\n' \"$definition\"");
        if let Some(install) = self.install_with_dirs("0644", "/dev/stdin", path) {
            return vec![format!("{output} | {install}")];
        }
        let mut commands = self.parent_dir(path);
        let quoted = self.quote(&path.to_string_lossy());
        commands.push(match self {
            Shell::Sh { is_sudo: true } => format!("{output} | sudo tee {quoted} > /dev/null"),
            Shell::Sh { is_sudo: false } => format!("{output} > {quoted}"),
            Shell::PowerShell => format!("{command} > {quoted}"),
        });
        commands
    }

    /// Returns the `install` command creating `to` and its missing directories, if it can.
    ///
    /// GNU and busybox `install` can. The BSD one on macOS has no `-D`, and
    /// refuses to read a pipe.
    fn install_with_dirs(self, mode: &str, from: &str, to: &Path) -> Option<String> {
        let to = to.to_string_lossy();
        (cfg!(target_os = "linux") && self != Shell::PowerShell)
            .then(|| self.command("install", ["-D", "-m", mode, from, &to]))
    }

    /// Returns the commands writing `contents` to the file `path`.
    pub(crate) fn write_file(self, path: &Path, contents: &str) -> Vec<String> {
        let mut commands = self.parent_dir(path);
        let quoted = self.quote(&path.to_string_lossy());
        let contents = if contents.ends_with('\n') {
            contents.to_string()
        } else {
            format!("{contents}\n")
        };
        commands.push(match self {
            Shell::Sh { is_sudo } => {
                let delimiter = heredoc_delimiter(&contents);
                let writer = if is_sudo {
                    format!("sudo tee {quoted} > /dev/null")
                } else {
                    format!("cat > {quoted}")
                };
                format!("{writer} <<'{delimiter}'\n{contents}{delimiter}")
            }
            // A here-string ends at a line starting with `'@`, and drops the newline before it.
            Shell::PowerShell => {
                format!("[IO.File]::WriteAllText({quoted}, @'\n{contents}\n'@)")
            }
        });
        commands
    }

    /// Returns the command removing the file `path`, if it exists.
    pub(crate) fn remove_file(self, path: &Path) -> String {
        let path = path.to_string_lossy();
        match self {
            Shell::Sh { .. } => self.command("rm", ["-f", &path]),
            Shell::PowerShell => format!(
                "Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath {}",
                self.quote(&path)
            ),
        }
    }

    /// Returns the command removing the directory `path` and everything in it.
    pub(crate) fn remove_dir_all(self, path: &Path) -> String {
        let path = path.to_string_lossy();
        match self {
            Shell::Sh { .. } => self.command("rm", ["-rf", &path]),
            Shell::PowerShell => format!(
                "Remove-Item -Recurse -Force -ErrorAction SilentlyContinue -LiteralPath {}",
                self.quote(&path)
            ),
        }
    }

    /// Returns the command creating the directory of `path`, if it is missing.
    fn parent_dir(self, path: &Path) -> Vec<String> {
        match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() && !dir.is_dir() => vec![self.make_dir(dir)],
            _ => Vec::new(),
        }
    }
}

/// Quotes `text` as a PowerShell string literal.
///
/// PowerShell also ends a literal at the typographic single quotes, so this
/// doubles them as well.
pub(crate) fn literal(text: &str) -> String {
    let mut quoted = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201B}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// Returns a here-document delimiter unlike every line of `contents`.
fn heredoc_delimiter(contents: &str) -> String {
    let mut delimiter = String::from("EOF");
    while contents.lines().any(|line| line == delimiter) {
        delimiter.push('_');
    }
    delimiter
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn sh_commands_quote_words_and_add_sudo() {
        let user = Shell::Sh { is_sudo: false };
        let system = Shell::Sh { is_sudo: true };

        assert_eq!(
            user.command("systemctl", ["--user", "enable", "a b.service"]),
            "systemctl --user enable 'a b.service'"
        );
        assert_eq!(
            system.make_dir(Path::new("/Library/Application Support/x")),
            "sudo mkdir -p '/Library/Application Support/x'"
        );
    }

    #[test]
    fn sh_writes_a_file_through_a_here_document() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let path = dir.join("unit.service");

        let quoted = Shell::Sh { is_sudo: false }.quote(&path.to_string_lossy());

        let user = Shell::Sh { is_sudo: false }.write_file(&path, "[Unit]\nEOF\n");
        let system = Shell::Sh { is_sudo: true }.write_file(&path, "a");

        assert_eq!(
            user,
            [format!("cat > {quoted} <<'EOF_'\n[Unit]\nEOF\nEOF_")]
        );
        assert_eq!(
            system,
            [format!("sudo tee {quoted} > /dev/null <<'EOF'\na\nEOF")]
        );
    }

    #[test]
    fn sh_write_file_makes_the_parent_directory_first() {
        let path = Path::new("/nonexistent-n0-daemon-test/unit.service");

        let commands = Shell::Sh { is_sudo: false }.write_file(path, "a\n");

        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0], "mkdir -p /nonexistent-n0-daemon-test");
    }

    #[test]
    fn sh_writes_output_and_copies_into_a_new_directory() {
        let path = Path::new("/nonexistent-n0-daemon-test/x");
        let shell = Shell::Sh { is_sudo: true };

        let output = shell.write_output("x definition", path);
        let copy = shell.copy_binary(Path::new("/tmp/x"), path);

        if cfg!(target_os = "linux") {
            assert_eq!(
                output,
                [
                    "definition=$(x definition) && printf '%s\\n' \"$definition\" | sudo install -D \
                     -m 0644 /dev/stdin /nonexistent-n0-daemon-test/x"
                ]
            );
            assert_eq!(
                copy,
                ["sudo install -D -m 0755 /tmp/x /nonexistent-n0-daemon-test/x"]
            );
        } else {
            assert_eq!(output[0], "sudo mkdir -p /nonexistent-n0-daemon-test");
            assert_eq!(
                output[1],
                "definition=$(x definition) && printf '%s\\n' \"$definition\" | sudo tee \
                 /nonexistent-n0-daemon-test/x > /dev/null"
            );
            assert_eq!(copy[0], "sudo mkdir -p /nonexistent-n0-daemon-test");
        }
    }

    #[test]
    fn powershell_quotes_only_what_needs_it() {
        let shell = Shell::PowerShell;

        assert_eq!(
            shell.command(
                "sc.exe",
                ["config", "pigeons", "obj=", r"NT SERVICE\pigeons"]
            ),
            r"sc.exe config pigeons obj= 'NT SERVICE\pigeons'"
        );
        assert_eq!(
            shell.quote(r"C:\ProgramData\pigeons"),
            r"C:\ProgramData\pigeons"
        );
        assert_eq!(shell.quote("*S-1-5-18:(OI)(CI)F"), "'*S-1-5-18:(OI)(CI)F'");
        assert_eq!(shell.quote("it's"), "'it''s'");
        assert_eq!(shell.quote(""), "''");
    }

    #[test]
    fn powershell_removes_the_binary_directory_by_a_quoted_path() {
        let commands = Shell::PowerShell.remove_binary(Path::new("C:/Programs/hello/hello.exe"));

        assert_eq!(
            commands.last().map(String::as_str),
            Some("try { [System.IO.Directory]::Delete('C:/Programs/hello') } catch {}")
        );
    }

    #[test]
    fn powershell_writes_a_file_through_a_here_string() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("record");

        let commands = Shell::PowerShell.write_file(&path, "version=1\n");

        assert_eq!(
            commands,
            [format!(
                "[IO.File]::WriteAllText({}, @'\nversion=1\n\n'@)",
                Shell::PowerShell.quote(&path.to_string_lossy())
            )]
        );
    }
}
