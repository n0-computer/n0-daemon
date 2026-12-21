//! The record of the version and arguments a service last started with.

use std::{env, fs, path::PathBuf};

use crate::{Daemon, Error, Paths, files};

/// The version and arguments a service started with, kept in its data directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Record {
    /// The version, if the daemon has one.
    pub(crate) version: Option<String>,
    /// The arguments the service runs with.
    pub(crate) args: Vec<String>,
}

impl Record {
    /// Returns the record of this process, or `None` if an argument holds a control character.
    pub(crate) fn of_this_process(daemon: &Daemon) -> Option<Self> {
        let args = env::args_os()
            .skip(1)
            .map(|arg| {
                arg.into_string()
                    .ok()
                    .filter(|arg| !arg.chars().any(char::is_control))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            version: daemon.version.clone(),
            args,
        })
    }

    /// Returns the file holding the record of `daemon` with files in `paths`.
    pub(crate) fn path(daemon: &Daemon, paths: &Paths) -> PathBuf {
        paths.dirs.data.join(format!("{}.record", daemon.name))
    }

    /// Reads the record of `daemon` with files in `paths`, if the daemon keeps one.
    pub(crate) fn read(daemon: &Daemon, paths: &Paths) -> Option<Self> {
        if !daemon.start_record {
            return None;
        }
        fs::read_to_string(Self::path(daemon, paths))
            .ok()
            .map(|text| Self::decode(&text))
    }

    /// Writes the record of `daemon` with files in `paths`.
    pub(crate) fn write(&self, daemon: &Daemon, paths: &Paths) -> Result<(), Error> {
        files::write_file(&Self::path(daemon, paths), &self.encode())
    }

    /// Encodes the record as `version=` and `arg=` lines.
    ///
    /// A record holds no control characters, so a value never spans lines.
    pub(crate) fn encode(&self) -> String {
        let version = self
            .version
            .iter()
            .map(|version| format!("version={version}\n"));
        let args = self.args.iter().map(|arg| format!("arg={arg}\n"));
        version.chain(args).collect()
    }

    /// Decodes a record, and skips unknown lines and lines with control characters.
    pub(crate) fn decode(text: &str) -> Self {
        let mut record = Record::default();
        for line in text.lines() {
            // The service writes the record, and the user's terminal shows it.
            if line.chars().any(char::is_control) {
                continue;
            }
            match line.split_once('=') {
                Some(("version", version)) if !version.is_empty() => {
                    record.version = Some(version.to_string());
                }
                Some(("arg", arg)) => record.args.push(arg.to_string()),
                _ => {}
            }
        }
        record
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_reads_what_encode_wrote() {
        let record = Record {
            version: Some("0.3.0".into()),
            args: vec![
                "roost".into(),
                "--relay-url=https://r.example/?a=b".into(),
                String::new(),
            ],
        };

        assert_eq!(Record::decode(&record.encode()), record);
    }

    #[test]
    fn decode_skips_unknown_lines_and_control_characters() {
        let record = Record::decode("format=2\nversion=1.0\nflag\narg=run\narg=\x1b[2J\n");

        assert_eq!(record.version.as_deref(), Some("1.0"));
        assert_eq!(record.args, ["run"]);
    }
}
