# n0-daemon

n0-daemon lets a single binary install itself as a service on Linux, macOS and
Windows, and run as one.

A user can let the binary install itself:

```sh
$ ./pigeons daemon install --system
This installs pigeons 0.3.0 as a system service:

  1. Copy /home/me/Downloads/pigeons to /usr/local/bin/pigeons
  2. Write the service definition /etc/systemd/system/pigeons.service to run `/usr/local/bin/pigeons roost --ssh-port 22`
  3. Enable pigeons.service to start at boot
  4. Start pigeons.service

Pass --manual to get the commands instead, and run them yourself.

Continue? [y/N]
```

Or print the same steps as commands, and run them by hand:

```sh
$ ./pigeons daemon install --manual --system
# This script installs pigeons 0.3.0 as a system service.
# Nothing has run yet. Read the commands, then run them yourself.

# 1. Copy /home/me/Downloads/pigeons to /usr/local/bin/pigeons
sudo install -m 0755 /home/me/Downloads/pigeons /usr/local/bin/pigeons

# 2. Write the service definition /etc/systemd/system/pigeons.service to run `/usr/local/bin/pigeons roost --ssh-port 22`
sudo tee /etc/systemd/system/pigeons.service > /dev/null <<'EOF'
[Unit]
Description=carrier pigeons for your SSH connections
...
EOF

# 3. Enable pigeons.service to start at boot
sudo systemctl daemon-reload
sudo systemctl enable pigeons.service

# 4. Start pigeons.service
sudo systemctl restart pigeons.service

# Note: The system service runs a copy of the binary, so that only root can change what it runs. Pass --binary with a path only root can change to run another binary.
```

## Usage

Describe the daemon once, add `DaemonCommand` to the CLI (feature `clap`), and
run the service through `Daemon::serve`:

```rust
use n0_daemon::{Daemon, DaemonCommand, Scope};

fn daemon() -> Daemon {
    Daemon::new("pigeons")
        .label("computer.n0.pigeons")
        .description("carrier pigeons for your SSH connections")
        .version(env!("CARGO_PKG_VERSION"))
        .start_record(true)
        .args(["roost", "--ssh-port", "22"])
        .env("RUST_LOG", "info")
        .default_scope(Scope::System)
}

#[derive(clap::Subcommand)]
enum Command {
    /// What the service runs.
    Roost,
    /// `pigeons daemon install`, `pigeons daemon status` and so on.
    #[command(subcommand)]
    Daemon(DaemonCommand),
}

match command {
    Command::Roost => daemon().serve(run_roost).await?,
    // Installing and controlling the service blocks, so it leaves the async runtime.
    Command::Daemon(command) => {
        let outcome = tokio::task::spawn_blocking(move || command.run(&daemon())).await??;
        std::process::exit(outcome.exit_code());
    }
}
```

`serve` passes the main function a `DaemonCtx`. Its shutdown token is cancelled
when the service manager stops the service, or on SIGTERM or Ctrl-C. The same
command thus also runs in the foreground.

See [`examples/hello.rs`](examples/hello.rs) for a complete program.

## Commands

| Command | What it does |
| --- | --- |
| `install` | Copies the binary into place, then installs and starts the service. From a newer binary, it updates the service. |
| `uninstall` | Removes the service and its binary. `--purge` also removes its data and log. |
| `start`, `stop`, `restart` | Controls the installed service. |
| `status` | Shows each installed scope like `systemctl status`. Exits with 3 when the service does not run, and 4 when it is not installed. |
| `logs` | Prints the service's log. `-n N` prints the last lines, and `-f` keeps printing new ones. |
| `definition` | Prints the service definition, such as a systemd unit. |

`install` and `uninstall` show their plan and ask first, unless you pass `-y`.
With `--manual`, they print the commands instead, and change nothing.

Each command takes `--system` or `--user`. Without either, it uses the scope the
daemon is installed in, or else the default scope. A command that lacks the
rights for a system service runs again through sudo, or after a UAC prompt on
Windows.

An app with its own install arguments, such as a port, uses
`DaemonCommand<MyArgs>`. `DaemonCommand::run_with` takes `Hooks` to add status
lines, and to run code after a plan runs.

## Options

Beyond the ones in the example, a `Daemon` has these options:

| Option | Effect |
| --- | --- |
| `start_record(true)` | The service records its version and arguments when it starts. `status` shows them, and an update plan names what it changes. |
| `after("sshd")` | The system service starts after sshd. launchd and user services ignore it. |
| `sandbox(true)` | The Linux system service runs in a systemd sandbox. It can write only its data directory, and sees no home directories. |
| `windows_firewall(true)` | The Windows system service gets firewall rules for UDP and outbound HTTPS, as iroh connections and relays need. |

## Without clap

`Daemon` has the same operations as functions. `Daemon::install_plan` returns a
`Plan` to show, and `Plan::apply` runs it. `Daemon::manual_install_plan` and
`Plan::script` return the commands for an install by hand.

## Where files go

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| system account | root | root | `NT SERVICE\<name>` |
| system binary | `/usr/local/bin/<name>` | `/usr/local/bin/<name>` | `%ProgramFiles%\<name>\<name>.exe` |
| system service | systemd unit in `/etc/systemd/system` | launchd daemon in `/Library/LaunchDaemons` | Windows service |
| system data | `/var/lib/<name>` | `/Library/Application Support/<name>` | `%ProgramData%\<name>` |
| system log | journal | `/Library/Logs/<name>.log` | `%ProgramData%\<name>\<name>.log` |
| user binary | `$XDG_BIN_HOME/<name>` or `~/.local/bin/<name>` | `~/.local/bin/<name>` | `%LOCALAPPDATA%\Programs\<name>\<name>.exe` |
| user service | systemd user unit | launchd agent in `~/Library/LaunchAgents` | registry Run key, started at sign-in |
| user data | `$XDG_DATA_HOME/<name>` or `~/.local/share/<name>` | `~/Library/Application Support/<name>` | `%LOCALAPPDATA%\<name>` |
| user log | journal | `~/Library/Logs/<name>.log` | `%LOCALAPPDATA%\<name>\<name>.log` |

The data directory is the service's working directory.

## Notes

### Rights and security

- Changing a system service needs root, or administrator rights on Windows.
  Root cannot manage a user service on Linux or macOS.
- A system install refuses a binary directory another user can change, such as
  `/usr/local/bin` with Homebrew on an Intel Mac. Root would run whatever that
  user puts there.
- Every local user can read the data directory, the log, and the service
  definition with its arguments and environment. Keep secrets in files only the
  service can read.

### Installing by hand

- The service runs the binary where it is, so a binary from a package manager
  stays in place. `--binary` names another binary.
- For a system service, the script first copies a binary another user could
  change into the system binary directory. `--binary` must name one only root
  can change.
- On Windows the script is for PowerShell.

### Linux

- Without systemd, as on Alpine or in most containers, the commands that change
  or control the service fail before they change anything.
  `Daemon::check_reachable` lets an app check first.
- A user service needs the user's systemd instance. A shell from `su` or `sudo`
  cannot reach it.
- NixOS declares system services in its configuration, so a system install
  fails there. Put the output of `definition` into the configuration instead.

### Windows

A user daemon starts at sign-in from the registry's Run key. Windows opens a
console window for it, and the daemon closes it by starting a hidden copy. On
Windows 11 24H2 and later, the `detached` [console allocation policy] in the
app's manifest avoids the window.

[console allocation policy]: https://learn.microsoft.com/en-us/windows/console/console-allocation-policy

## License

Copyright 2026 N0, INC.

This project is licensed under either of

 * Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or
   http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](LICENSE-MIT) or
   http://opensource.org/licenses/MIT)

at your option.
