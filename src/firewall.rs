//! Windows Firewall rules for the system service.

use std::{path::Path, process::Command};

use crate::{Error, platform, windows};

/// Returns the display names of the rules for the daemon `name`.
fn rule_names(name: &str) -> [String; 3] {
    [
        format!("{name} (UDP in)"),
        format!("{name} (UDP out)"),
        format!("{name} (HTTPS out)"),
    ]
}

/// Quotes `text` as a PowerShell string literal.
///
/// PowerShell also ends a literal at the typographic single quotes, so they
/// are doubled as well.
fn literal(text: &str) -> String {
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

/// Allows `binary` UDP in and out, for QUIC and hole punching, and HTTPS out, for relays.
pub(crate) fn add(name: &str, binary: &Path) -> Result<(), Error> {
    let program = literal(&binary.to_string_lossy());
    let [udp_in, udp_out, https_out] = rule_names(name).map(|rule| literal(&rule));
    let script = format!(
        "$ErrorActionPreference = 'Stop'\n\
         Remove-NetFirewallRule -DisplayName {udp_in},{udp_out},{https_out} -ErrorAction SilentlyContinue\n\
         New-NetFirewallRule -DisplayName {udp_in} -Direction Inbound -Action Allow -Protocol UDP -Program {program} -Profile Any | Out-Null\n\
         New-NetFirewallRule -DisplayName {udp_out} -Direction Outbound -Action Allow -Protocol UDP -Program {program} -Profile Any | Out-Null\n\
         New-NetFirewallRule -DisplayName {https_out} -Direction Outbound -Action Allow -Protocol TCP -RemotePort 443 -Program {program} -Profile Any | Out-Null\n"
    );
    powershell(&script)
}

/// Removes the rules [`add`] created, and succeeds if they do not exist.
pub(crate) fn remove(name: &str) -> Result<(), Error> {
    let rules = rule_names(name).map(|rule| literal(&rule)).join(",");
    // A missing rule fails the command even when its error is silenced, so the exit code is fixed.
    powershell(&format!(
        "Remove-NetFirewallRule -DisplayName {rules} -ErrorAction SilentlyContinue\nexit 0"
    ))
}

/// Runs a PowerShell script.
fn powershell(script: &str) -> Result<(), Error> {
    let powershell = windows::system_program(r"WindowsPowerShell\v1.0\powershell.exe")?;
    platform::run(Command::new(powershell).args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        script,
    ]))
    .map(drop)
}
