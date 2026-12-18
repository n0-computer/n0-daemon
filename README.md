# n0-daemon

Lets a single downloaded binary install itself as a service, and run as one, on
Linux, macOS and Windows.

```sh
$ ./pigeons daemon install --system
This installs pigeons 0.3.0 as a system service:

  1. Copy /home/me/Downloads/pigeons to /usr/local/bin/pigeons
  2. Create the data directory /var/lib/pigeons
  3. Write the service definition /etc/systemd/system/pigeons.service to run `/usr/local/bin/pigeons roost --ssh-port 22`
  4. Record version 0.3.0 in /var/lib/pigeons/pigeons.version
  5. Enable pigeons.service to start at boot
  6. Start pigeons.service

Continue? [y/N]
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
`status` and `logs`, each with `--system` or `--user`. Without either flag, a
command uses the scope the daemon is installed in, or the default scope if it
is installed in neither. With both installed, the commands other than `status`
ask for a flag. `status` shows every installed scope in the style of
`systemctl status`, and like it exits with 3 when the service does not run and
4 when it is not installed. `uninstall --purge` also removes the data directory
and the log file, and `logs --lines N` prints only the last lines.

A command that changes the system service from a process without the rights
for it shows its plan, asks, and then runs again through sudo, or elevated
after a Windows UAC prompt. The elevated copy runs without a window on
Windows, and its output appears in the original terminal.

An app with its own install arguments, such as a port, uses
`DaemonCommand<MyArgs>` and reads them with `install_args`. `run_with` takes
`Hooks` to add lines to the status block and to run after a plan is applied.
Without the `clap` feature, call `Daemon::install_plan`, `Plan::apply`,
`Daemon::start` and the others directly.

`install` prints its plan and asks before it changes anything. It shows the
plan before it checks for rights, so an app can show it, then ask for them.
Running it from a newer binary updates the installed daemon: it stops the
service, replaces the binary and the definition, and starts it again. With
`Daemon::version` set, the plan names both versions. The install records the
version and the arguments in `<data>/<name>.installed`, and `status` shows the
version. When an update changes the arguments, the plan says so. An app can
read `Status::args` to keep the value of an option the user did not pass
again.

`serve` hands the main function a `DaemonCtx`. Its shutdown token is
cancelled when the service manager stops the service, or on SIGTERM or Ctrl-C,
so the same command also runs in the foreground. Its scope and layout tell an
installed daemon where its data directory is.

See [`examples/hello.rs`](examples/hello.rs) for a complete program.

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

The data directory is the service's working directory. Changing a system
service needs root, or administrator rights on Windows. A user service on Linux
and macOS refuses to be managed as root. Uninstalling keeps the data directory
unless it purges.

A system install refuses a binary directory that a user other than root can
change, such as `/usr/local/bin` on an Intel Mac with Homebrew, because root
would run whatever that user puts there. On Windows only administrators and
the service may change the system data directory. Every local user can read
the data directory, the service definition with its arguments and
environment, and the log, so keep secrets in files only the service can read.

A Windows user daemon starts at sign-in from the registry's Run key. Windows
opens a console window for it, so the daemon starts a hidden copy of itself
and exits, so the window shows briefly. On Windows 11 24H2 and later, an
app avoids that by setting the `detached` [console allocation policy] in its
manifest.

On Windows, `Daemon::windows_firewall(true)` adds firewall rules that allow the
system service's UDP traffic in and out, as direct iroh connections need,
and HTTPS out, for relays.

`Daemon::after("sshd")` starts the system service after another one. systemd
orders the unit after it, and on Windows the service depends on it if it is
installed. launchd has no order.

`Daemon::sandbox(true)` runs the Linux system service in a systemd sandbox. It
still runs as root, but may only write its data directory, sees no home
directories, and keeps no capabilities but binding low ports. A daemon that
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
