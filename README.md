# n0-daemon

n0-daemon lets a single downloaded binary install itself as a service, and run
as one, on Linux, macOS and Windows. The binary either installs itself, or
prints the commands for the user to run.

`install` shows its plan, asks, and then applies it:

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

`install --manual` prints the same steps as commands to read and run, and
changes nothing. It is for users who do not want a program to change their
system:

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
run the service's entry point through `Daemon::serve`:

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

`DaemonCommand` provides `install`, `uninstall`, `start`, `stop`, `restart`,
`status`, `logs` and `definition`, each with `--system` or `--user`. Without
either flag, a command uses the scope the daemon is installed in, or the
default scope if it is installed in neither. With both installed, the commands
other than `status` ask for a flag.

`status` shows every installed scope in the style of `systemctl status`, and
exits like it: with 3 when the service does not run, and with 4 when it is not
installed. `uninstall --purge` also removes the data directory and the log
file, and `logs --lines N` prints only the last lines.

Running `install` from a newer binary updates the installed daemon: it stops
the service, replaces the binary and the definition, and starts it again.

A command that changes the system service without the rights for it shows its
plan first, and then asks. It runs again through sudo, or elevated after a
Windows UAC prompt. On Windows the elevated copy runs without a window, and its
output appears in the original terminal.

An app with its own install arguments, such as a port, uses
`DaemonCommand<MyArgs>` and reads them with `install_args`. `run_with` takes
`Hooks` to add lines to the status block and to run after a plan is applied.

Without the `clap` feature, call `Daemon::install_plan`, `Plan::apply`,
`Daemon::start` and the others directly. For an install by hand, call
`Daemon::manual_install_plan` and `Plan::script`.

With `Daemon::start_record(true)`, `serve` records the version and the
arguments in `<data>/<name>.record` each time the service starts, also after
an install by hand. `status` then shows the version the service last started
with, and an update plan names the version it replaces and the arguments it
changes. An app can read `Status::args` to keep the value of an option the
user did not pass again.

`serve` hands the main function a `DaemonCtx`. Its shutdown token is
cancelled when the service manager stops the service, or on SIGTERM or Ctrl-C,
so the same command also runs in the foreground. Its scope and layout tell an
installed daemon where its data directory is.

See [`examples/hello.rs`](examples/hello.rs) for a complete program.

## By hand

With `--manual`, the service runs the binary where it is, or the binary
`--binary` names. A binary from a package manager thus stays where the package
manager put it. A system service runs a copy in the system binary directory if a
user other than root could change the binary. For a system service, `--binary`
must name a place only root can change. Commands for the system scope use sudo,
and on Windows the script is for PowerShell.

`uninstall --manual` prints the commands that remove the service. `definition`
prints only the service definition, such as the systemd unit or the launchd
property list. You can write it into place yourself, or put it into a NixOS
configuration:

```sh
pigeons daemon definition --user > ~/.config/systemd/user/pigeons.service
systemctl --user daemon-reload
systemctl --user enable --now pigeons.service
```

On Linux without systemd, such as Alpine or most containers, every command
that changes or controls the service fails before it changes anything. The
error says to run the binary with the service manager in use.
`Daemon::check_reachable` lets an app check first.

A user service also needs the user's systemd instance, and a shell from `su`
or `sudo` cannot reach it. NixOS declares its system services in its
configuration, so a system install fails there too. `definition` prints the
unit for it.

## What goes where

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| system account | root | root | `NT SERVICE\<name>` |
| system binary | `/usr/local/bin/<name>` | `/usr/local/bin/<name>` | `%ProgramFiles%\<name>\<name>.exe` |
| system service | systemd unit in `/etc/systemd/system` | launchd daemon in `/Library/LaunchDaemons` | Windows service, account `NT SERVICE\<name>` |
| system data | `/var/lib/<name>` | `/Library/Application Support/<name>` | `%ProgramData%\<name>` |
| system log | journal | `/Library/Logs/<name>.log` | `%ProgramData%\<name>\<name>.log` |
| user binary | `$XDG_BIN_HOME/<name>` or `~/.local/bin/<name>` | `~/.local/bin/<name>` | `%LOCALAPPDATA%\Programs\<name>\<name>.exe` |
| user service | systemd user unit | launchd agent in `~/Library/LaunchAgents` | registry Run key, started at sign-in |
| user data | `$XDG_DATA_HOME/<name>` or `~/.local/share/<name>` | `~/Library/Application Support/<name>` | `%LOCALAPPDATA%\<name>` |
| user log | journal | `~/Library/Logs/<name>.log` | `%LOCALAPPDATA%\<name>\<name>.log` |

The data directory is the service's working directory. systemd creates the
system one with `StateDirectory=` when it starts the service. Changing a system
service needs root, or administrator rights on Windows. Root cannot manage a
user service on Linux and macOS. Uninstalling keeps the data directory unless
it purges.

A system install refuses a binary directory that a user other than root can
change, such as `/usr/local/bin` on an Intel Mac with Homebrew, because root
would run whatever that user puts there. On Windows only administrators and
the service may change the system data directory. Every local user can read
the data directory, the log, and the service definition with its arguments and
environment. Keep secrets in files only the service can read.

A Windows user daemon starts at sign-in from the registry's Run key. Windows
opens a console window for it. The daemon then starts a hidden copy of itself
and exits, so the window shows only briefly. On Windows 11 24H2 and later, an
app avoids that by setting the `detached` [console allocation policy] in its
manifest.

On Windows, `Daemon::windows_firewall(true)` adds firewall rules for the system
service. They allow UDP in and out, as direct iroh connections need, and HTTPS
out, for relays.

`Daemon::after("sshd")` starts the system service after another one. systemd
orders the unit after sshd, and on Windows the service depends on sshd if sshd
is installed. launchd has no order.

`Daemon::sandbox(true)` runs the Linux system service in a systemd sandbox. It
still runs as root, but it may only write its data directory. It also sees no
home directories, and keeps no capabilities but binding low ports. A daemon that
reads files in `/root` or `/home` must not enable it.

[console allocation policy]: https://learn.microsoft.com/en-us/windows/console/console-allocation-policy

## License

Copyright 2026 N0, INC.

This project is licensed under either of

 * Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or
   http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](LICENSE-MIT) or
   http://opensource.org/licenses/MIT)

at your option.
