//! Windows Firewall rules for the system service.

use std::{path::Path, process::Command};

use crate::{Error, platform, script::literal, windows};

/// Returns the display names of the rules for the daemon `name`.
fn rule_names(name: &str) -> [String; 3] {
    [
        format!("{name} (UDP in)"),
        format!("{name} (UDP out)"),
        format!("{name} (HTTPS out)"),
    ]
}

/// Allows `binary` UDP in and out, for QUIC and hole punching, and HTTPS out, for relays.
pub(crate) fn add(name: &str, binary: &Path) -> Result<(), Error> {
    let script = std::iter::once("$ErrorActionPreference = 'Stop'".to_string())
        .chain(add_commands(name, binary))
        .collect::<Vec<_>>()
        .join("\n");
    powershell(&script)
}

/// Returns the PowerShell commands of [`add`].
pub(crate) fn add_commands(name: &str, binary: &Path) -> Vec<String> {
    let program = literal(&binary.to_string_lossy());
    let [udp_in, udp_out, https_out] = rule_names(name).map(|rule| literal(&rule));
    vec![
        remove_command(name),
        format!(
            "New-NetFirewallRule -DisplayName {udp_in} -Direction Inbound -Action Allow \
             -Protocol UDP -Program {program} -Profile Any | Out-Null"
        ),
        format!(
            "New-NetFirewallRule -DisplayName {udp_out} -Direction Outbound -Action Allow \
             -Protocol UDP -Program {program} -Profile Any | Out-Null"
        ),
        format!(
            "New-NetFirewallRule -DisplayName {https_out} -Direction Outbound -Action Allow \
             -Protocol TCP -RemotePort 443 -Program {program} -Profile Any | Out-Null"
        ),
    ]
}

/// Removes the rules [`add`] created, and succeeds if they do not exist.
pub(crate) fn remove(name: &str) -> Result<(), Error> {
    // A missing rule fails the command even with its error silenced, so the script sets the code.
    powershell(&format!("{}\nexit 0", remove_command(name)))
}

/// Returns the PowerShell command removing the rules, silent when they do not exist.
pub(crate) fn remove_command(name: &str) -> String {
    let rules = rule_names(name).map(|rule| literal(&rule)).join(",");
    format!("Remove-NetFirewallRule -DisplayName {rules} -ErrorAction SilentlyContinue")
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
