//! Windows Firewall rules for the system service.

use std::path::Path;

use crate::{Error, platform, script::literal, windows};

/// The rules, by the suffix of their display name, with their direction and traffic.
const RULES: [(&str, &str, &str); 3] = [
    ("UDP in", "Inbound", "-Protocol UDP"),
    ("UDP out", "Outbound", "-Protocol UDP"),
    ("HTTPS out", "Outbound", "-Protocol TCP -RemotePort 443"),
];

/// Returns the display names of the rules for the daemon `name`.
fn rule_names(name: &str) -> [String; 3] {
    RULES.map(|(suffix, ..)| format!("{name} ({suffix})"))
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
    let rules = rule_names(name).into_iter().zip(RULES).map(|(rule, (_, direction, traffic))| {
        format!(
            "New-NetFirewallRule -DisplayName {} -Direction {direction} -Action Allow {traffic} \
             -Program {program} -Profile Any | Out-Null",
            literal(&rule)
        )
    });
    std::iter::once(remove_command(name)).chain(rules).collect()
}

/// Removes the rules [`add`] created, and succeeds if they do not exist.
pub(crate) fn remove(name: &str) -> Result<(), Error> {
    // A missing rule fails the command even with SilentlyContinue, so the script ends with exit 0.
    powershell(&format!("{}\nexit 0", remove_command(name)))
}

/// Returns the PowerShell command to remove the rules, silent when they do not exist.
pub(crate) fn remove_command(name: &str) -> String {
    let rules = rule_names(name).map(|rule| literal(&rule)).join(",");
    format!("Remove-NetFirewallRule -DisplayName {rules} -ErrorAction SilentlyContinue")
}

/// Runs a PowerShell script.
fn powershell(script: &str) -> Result<(), Error> {
    platform::run(&mut windows::powershell(script)?).map(drop)
}
