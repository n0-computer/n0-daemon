//! Commands for the user to run, for a plan done by hand.

use std::path::Path;

use crate::{Scope, binary, privilege};

/// Characters a PowerShell argument may hold without quotes.
const POWERSHELL_PLAIN: &str = "-_./\\:=";

/// The shell a plan's commands are written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shell {
    /// A POSIX shell, with commands for the given runner.
    Sh(Runner),
    /// Windows PowerShell.
    PowerShell,
}

/// Who runs the commands of a POSIX shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Runner {
    /// The user of a user service.
    User,
    /// Root running the commands of a system service.
    Root,
    /// The user running the commands of a system service through sudo.
    Sudo,
}

impl Shell {
    /// Returns the shell of this platform for commands in `scope`, with sudo for the system scope.
    pub(crate) fn new(scope: Scope) -> Self {
        match scope {
            _ if cfg!(windows) => Shell::PowerShell,
            Scope::User => Shell::Sh(Runner::User),
            Scope::System if privilege::is_elevated() => Shell::Sh(Runner::Root),
            Scope::System => Shell::Sh(Runner::Sudo),
        }
    }

    /// Returns where to run the commands, if the commands do not say.
    pub(crate) fn where_to_run(self, scope: Scope) -> Option<&'static str> {
        match (self, scope) {
            (Shell::Sh(_), _) => None,
            (Shell::PowerShell, Scope::System) => {
                Some("Run the commands in PowerShell opened with \"Run as administrator\".")
            }
            (Shell::PowerShell, Scope::User) => Some("Run the commands in PowerShell."),
        }
    }

    /// Returns `text` as a comment of sh and PowerShell, with each of its lines commented.
    pub(crate) fn comment(text: &str) -> String {
        // PowerShell also ends a line at a carriage return.
        let lines = text.split(['\n', '\r']).map(|line| format!("# {line}"));
        lines.collect::<Vec<_>>().join("\n")
    }

    /// Returns `word` quoted where it needs quotes.
    pub(crate) fn quote(self, word: &str) -> String {
        match self {
            Shell::Sh(_) => shell_escape::unix::escape(word.into()).into_owned(),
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
            Shell::Sh(Runner::Sudo) => format!("sudo {program}"),
            Shell::Sh(_) | Shell::PowerShell => program.to_string(),
        };
        for arg in args {
            line.push(' ');
            line.push_str(&self.quote(arg));
        }
        // PowerShell 5 goes on after a program fails, whatever $ErrorActionPreference says.
        if self == Shell::PowerShell {
            line.push_str("; if ($LASTEXITCODE) { throw \"exit code $LASTEXITCODE\" }");
        }
        line
    }

    /// Returns the command to create the directory `path` and its parents, if it is missing.
    pub(crate) fn make_dir(self, path: &Path) -> Option<String> {
        let missing = path
            .ancestors()
            .take_while(|dir| !dir.as_os_str().is_empty() && !dir.is_dir());
        let mut missing: Vec<_> = missing.map(Path::to_string_lossy).collect();
        missing.reverse();
        let command = match self {
            Shell::Sh(Runner::User) => self.command("mkdir", ["-p", &path.to_string_lossy()]),
            // Each missing directory gets mode 0755 under any umask, as a system binary's
            // directory needs. Some `install -d` give the parents of the last directory the
            // umask's mode, so the command names every missing directory.
            Shell::Sh(_) => {
                let args = ["-d", "-m", "0755"]
                    .into_iter()
                    .chain(missing.iter().map(AsRef::as_ref));
                self.command("install", args)
            }
            Shell::PowerShell => format!(
                "New-Item -ItemType Directory -Force -Path {} | Out-Null",
                self.quote(&path.to_string_lossy())
            ),
        };
        (!missing.is_empty()).then_some(command)
    }

    /// Returns the commands to copy the executable `from` to `to`.
    pub(crate) fn copy_binary(self, from: &Path, to: &Path) -> Vec<String> {
        // A binary already in place only gets root as its owner.
        if from == to && self != Shell::PowerShell {
            let path = to.to_string_lossy();
            return vec![
                self.command("chown", ["root", &path]),
                self.command("chmod", ["0755", &path]),
            ];
        }
        let mut commands = self.parent_dir(to);
        let old = binary::old_path(to);
        let (from, to) = (from.to_string_lossy(), to.to_string_lossy());
        match self {
            Shell::Sh(_) => commands.push(self.command("install", ["-m", "0755", &from, &to])),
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

    /// Returns the commands to remove the installed binary, and on Windows its directory too.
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

    /// Returns the commands to write `contents` to the file `path`.
    pub(crate) fn write_file(self, path: &Path, contents: &str) -> Vec<String> {
        let mut commands = self.parent_dir(path);
        let quoted = self.quote(&path.to_string_lossy());
        let contents = if contents.ends_with('\n') {
            contents.to_string()
        } else {
            format!("{contents}\n")
        };
        commands.push(match self {
            Shell::Sh(runner) => {
                let delimiter = heredoc_delimiter(&contents);
                let writer = if runner == Runner::Sudo {
                    format!("sudo tee {quoted} > /dev/null")
                } else {
                    format!("cat > {quoted}")
                };
                format!("{writer} <<'{delimiter}'\n{contents}{delimiter}")
            }
            // A method reads its argument as an expression, so the path is a string literal.
            // A here-string ends at a line starting with `'@`, and drops the newline before it.
            Shell::PowerShell => {
                let path = literal(&path.to_string_lossy());
                format!("[IO.File]::WriteAllText({path}, @'\n{contents}\n'@)")
            }
        });
        commands
    }

    /// Returns the command to remove the file `path`, if it exists.
    pub(crate) fn remove_file(self, path: &Path) -> String {
        let path = path.to_string_lossy();
        match self {
            Shell::Sh(_) => self.command("rm", ["-f", &path]),
            Shell::PowerShell => format!(
                "Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath {}",
                self.quote(&path)
            ),
        }
    }

    /// Returns the command to remove the directory `path` and everything in it.
    pub(crate) fn remove_dir_all(self, path: &Path) -> String {
        let path = path.to_string_lossy();
        match self {
            Shell::Sh(_) => self.command("rm", ["-rf", &path]),
            Shell::PowerShell => format!(
                "Remove-Item -Recurse -Force -ErrorAction SilentlyContinue -LiteralPath {}",
                self.quote(&path)
            ),
        }
    }

    /// Returns the command to create the directory of `path`, if it is missing.
    fn parent_dir(self, path: &Path) -> Vec<String> {
        path.parent()
            .and_then(|dir| self.make_dir(dir))
            .into_iter()
            .collect()
    }
}

/// Returns `words` quoted for a command line of this platform, and joined.
pub(crate) fn command_line(words: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let quote = if cfg!(windows) {
        shell_escape::windows::escape
    } else {
        shell_escape::unix::escape
    };
    let words: Vec<_> = (words.into_iter())
        .map(|word| quote(word.as_ref().into()).into_owned())
        .collect();
    words.join(" ")
}

/// Quotes `text` as a PowerShell string literal.
pub(crate) fn literal(text: &str) -> String {
    // PowerShell also ends a literal at the typographic single quotes.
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
    fn comment_comments_every_line() {
        assert_eq!(Shell::comment("a\nb\rc"), "# a\n# b\n# c");
    }

    #[test]
    fn sh_commands_quote_words_and_add_sudo() {
        let user = Shell::Sh(Runner::User);
        let system = Shell::Sh(Runner::Sudo);

        assert_eq!(
            user.command("systemctl", ["--user", "enable", "a b.service"]),
            "systemctl --user enable 'a b.service'"
        );
        assert_eq!(
            system
                .make_dir(Path::new("/nonexistent-n0-daemon-test/a b"))
                .unwrap(),
            "sudo install -d -m 0755 /nonexistent-n0-daemon-test '/nonexistent-n0-daemon-test/a b'"
        );
    }

    #[test]
    fn sh_writes_a_file_through_a_here_document() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let path = dir.join("unit.service");

        let quoted = Shell::Sh(Runner::User).quote(&path.to_string_lossy());

        let user = Shell::Sh(Runner::User).write_file(&path, "[Unit]\nEOF\n");
        let system = Shell::Sh(Runner::Sudo).write_file(&path, "a");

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

        let commands = Shell::Sh(Runner::User).write_file(path, "a\n");

        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0], "mkdir -p /nonexistent-n0-daemon-test");
    }

    #[test]
    fn sh_copies_into_a_new_directory() {
        let path = Path::new("/nonexistent-n0-daemon-test/x");

        let copy = Shell::Sh(Runner::Sudo).copy_binary(Path::new("/tmp/x"), path);

        assert_eq!(
            copy,
            [
                "sudo install -d -m 0755 /nonexistent-n0-daemon-test",
                "sudo install -m 0755 /tmp/x /nonexistent-n0-daemon-test/x"
            ]
        );
    }

    #[test]
    fn sh_gives_a_binary_in_place_to_root() {
        let path = Path::new("/usr/local/bin/x");

        let commands = Shell::Sh(Runner::Sudo).copy_binary(path, path);

        assert_eq!(
            commands,
            [
                "sudo chown root /usr/local/bin/x",
                "sudo chmod 0755 /usr/local/bin/x"
            ]
        );
    }

    #[test]
    fn powershell_quotes_only_what_needs_it() {
        let shell = Shell::PowerShell;

        assert_eq!(
            shell.command(
                "sc.exe",
                ["config", "pigeons", "obj=", r"NT SERVICE\pigeons"]
            ),
            r#"sc.exe config pigeons obj= 'NT SERVICE\pigeons'; if ($LASTEXITCODE) { throw "exit code $LASTEXITCODE" }"#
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
                literal(&path.to_string_lossy())
            )]
        );
    }
}
