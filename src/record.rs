//! The record of an install, kept in the data directory.

/// What an install recorded about the service.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Record {
    /// The installed version, if the daemon has one.
    pub(crate) version: Option<String>,
    /// The arguments the service runs with.
    pub(crate) args: Vec<String>,
}

impl Record {
    /// Encodes the record as `version=` and `arg=` lines.
    ///
    /// The daemon's validation rejects control characters, so a value never
    /// spans lines.
    pub(crate) fn encode(&self) -> String {
        let version = self
            .version
            .iter()
            .map(|version| format!("version={version}\n"));
        let args = self.args.iter().map(|arg| format!("arg={arg}\n"));
        version.chain(args).collect()
    }

    /// Decodes a record, and skips the lines it does not know.
    pub(crate) fn decode(text: &str) -> Self {
        let mut record = Record::default();
        for line in text.lines() {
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
    fn decode_skips_unknown_lines() {
        let record = Record::decode("format=2\nversion=1.0\nflag\narg=run\n");

        assert_eq!(record.version.as_deref(), Some("1.0"));
        assert_eq!(record.args, ["run"]);
    }
}
