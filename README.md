# n0-daemon

n0-daemon lets a single binary install and run itself as a system or user
service on Linux, macOS and Windows.

Here the [hello example](examples/hello.rs) installs itself as a user service.
Pass `--system` instead for a system service:

```text
$ ~/Downloads/hello daemon install --user
This installs hello 0.1.0 as a user service:

  1. Copy /home/me/Downloads/hello to /home/me/.local/bin/hello
  2. Write /home/me/.config/systemd/user/hello.service to run `/home/me/.local/bin/hello run`
  3. Enable hello.service to start at login
  4. Start hello.service

Note: hello runs while you are logged in. To run it from boot until shutdown, run: sudo loginctl enable-linger me

Pass --manual to print the commands instead.

Continue? [y/N]
```

Or print the same steps as commands, and run them by hand:

```sh
$ ~/Downloads/hello daemon install --manual --user
# This script installs hello 0.1.0 as a user service.
# Nothing has run yet. Read the commands, then run them yourself.

# 1. Copy /home/me/Downloads/hello to /home/me/.local/bin/hello
install -m 0755 /home/me/Downloads/hello /home/me/.local/bin/hello

# 2. Write /home/me/.config/systemd/user/hello.service to run `/home/me/.local/bin/hello run`
/home/me/.local/bin/hello daemon definition --user -o /home/me/.config/systemd/user/hello.service

# 3. Enable hello.service to start at login
systemctl --user daemon-reload
systemctl --user enable hello.service

# 4. Start hello.service
systemctl --user restart hello.service

# Note: hello runs while you are logged in. To run it from boot until shutdown, run: sudo loginctl enable-linger me
```

## Usage

Describe the daemon once, add `DaemonCommand` to the CLI (feature `clap`), and
run the service through `Daemon::serve`:

```rust
use n0_daemon::{Daemon, DaemonCommand, DaemonCtx, Scope};

fn daemon() -> Daemon {
    Daemon::new("hello")
        .identifier("computer.n0.hello")
        .description("n0-daemon example that logs a line every ten seconds")
        .version(env!("CARGO_PKG_VERSION"))
        .start_record(true)
        .arg("run")
        .env("RUST_LOG", "info")
        .default_scope(Scope::User)
}

#[derive(clap::Subcommand)]
enum Command {
    /// Run the daemon in the foreground, as the service does.
    Run,
    /// Install and control the daemon as a service.
    #[command(subcommand)]
    Daemon(DaemonCommand),
}

match command {
    Command::Run => daemon().serve(run).await?,
    // Installing and controlling the service blocks, so it leaves the async runtime.
    Command::Daemon(command) => {
        let outcome = tokio::task::spawn_blocking(move || command.run(&daemon())).await??;
        std::process::exit(outcome.exit_code());
    }
}

async fn run(ctx: DaemonCtx) -> Result<()> {
    ctx.shutdown_token().cancelled().await;
    Ok(())
}
```

`serve` passes `run` a `DaemonCtx`. Its shutdown token is cancelled when the
service manager stops the service, or on SIGTERM or Ctrl-C. So the same command
also runs in the foreground. In the service, `ctx.dirs()` gives the data, config
and cache directories. Elsewhere, such as in the CLI, `daemon.dirs(scope)` gives
them.

See [`examples/hello.rs`](examples/hello.rs) for a complete program.

## Commands

| Command | What it does |
| --- | --- |
| `install` | Copies the binary into place, then installs and starts the service. From a newer binary, it updates the service. |
| `uninstall` | Removes the service, its cache, and the binary `install` copied, but not a binary copied by hand. `--purge` also removes its data, config and log. |
| `start`, `stop`, `restart` | Controls the installed service. `stop --if-installed` succeeds if there is nothing to stop, as `uninstall --if-installed` does. |
| `status` | Shows each installed scope like `systemctl status`. Exits with 3 when the service does not run, and 4 when it is not installed. |
| `logs` | Prints the service's log. `-n N` prints the last lines, and `-f` keeps printing new ones. |
| `definition` | Prints the service definition, such as a systemd unit, or writes it with `-o PATH`. With `--binary PATH`, the definition runs the binary at PATH, such as a package's. |

`install` and `uninstall` show their plan and ask first, unless you pass `-y`.
With `--manual`, they print the commands instead, and change nothing.
`install --in-place` runs the binary where it is, and copies nothing.

Each command takes `--system` or `--user`. Without either, it uses the scope the
daemon is installed in, or else the default scope. Root on Linux and macOS
defaults to the system scope. A command without the rights for a system service
runs itself again with sudo, or after a UAC prompt on Windows.

An app with its own install arguments, such as a port, uses
`DaemonCommand<MyArgs>`. `DaemonCommand::run_with` takes `Hooks` to add status
lines and plan notes, and to run code before and after a plan runs.

## Options

These `Daemon` options change what the service does:

| Option | Effect |
| --- | --- |
| `start_record(true)` | The service records its version and arguments when it starts. `status` shows the version, and an update plan names the arguments it changes. |
| `start_after("sshd")` | The Linux system service starts after sshd. Other platforms and user services ignore it. |
| `sandbox(true)` | The Linux system service runs in a systemd sandbox. The file system is read-only for it, except its data and cache directories and a private `/tmp`. It sees no home directories. As root it can still ask other services through their sockets to change the system, so pair it with `dynamic_user(true)` if the daemon can run as a temporary user. |
| `dynamic_user(true)` | The Linux system service runs as a temporary user that systemd creates, and not as root. It can still bind ports below 1024. |
| `cache(true)` | The daemon gets a cache directory, in `Dirs::cache`. Every uninstall removes it. |
| `only_scope(Scope::User)` | The daemon installs only as a user service. `--system` fails, and `status` shows only the user service. |
| `in_place(true)` | The service runs the binary where it is, as with `--in-place`. |
| `display_name("Iroh Share")` | Windows shows this name for the system service in the Services app, and as the name of the user service's sign-in entry. |
| `identifier("computer.n0.app")` | On macOS, the launchd job takes this name. For a service run from inside an app bundle, Login Items in System Settings shows the app's name and icon. |
| `legacy_marker("--port")` | `install` and `uninstall` take over a service if its definition contains the text, such as a service an older release installed with its own code. |
| `windows_firewall(true)` | The Windows system service gets firewall rules for UDP and outbound HTTPS, as iroh connections and relays need. |

## Without clap

`Daemon` has the same operations as functions. `Daemon::install_plan` returns a
`Plan` to show, and `Plan::apply` runs it. `Plan::script` returns the plan's
commands, for the user to run by hand.

## Where files go

| | Linux | macOS | Windows |
| --- | --- | --- | --- |
| system account | root | root | `NT SERVICE\<name>` |
| system binary | `/usr/local/bin/<name>` or `/opt/<name>/bin/<name>` | `/usr/local/bin/<name>` or `/opt/<name>/bin/<name>` | `%ProgramFiles%\<name>\<name>.exe` |
| system service | systemd unit in `/etc/systemd/system` | launchd daemon in `/Library/LaunchDaemons` | Windows service |
| system data | `/var/lib/<name>` | `/Library/Application Support/<name>` | `%ProgramData%\<name>` |
| system config | `/etc/<name>` | `/Library/Application Support/<name>` | `%ProgramData%\<name>` |
| system cache | `/var/cache/<name>` | `/Library/Application Support/<name>/Caches` | `%ProgramData%\<name>\cache` |
| system log | journal | `/var/log/<name>.log` | `%ProgramData%\<name>\<name>.log` |
| user binary | `$XDG_BIN_HOME/<name>` or `~/.local/bin/<name>` | `~/.local/bin/<name>` | `%LOCALAPPDATA%\Programs\<name>\<name>.exe` |
| user service | systemd user unit | launchd agent in `~/Library/LaunchAgents` | registry Run key, started at sign-in |
| user data | `$XDG_STATE_HOME/<name>` or `~/.local/state/<name>` | `~/Library/Application Support/<name>` | `%LOCALAPPDATA%\<name>` |
| user config | `$XDG_CONFIG_HOME/<name>` or `~/.config/<name>` | `~/Library/Application Support/<name>` | `%APPDATA%\<name>` |
| user cache | `$XDG_CACHE_HOME/<name>` or `~/.cache/<name>` | `~/Library/Caches/<name>` | `%LOCALAPPDATA%\<name>\cache` |
| user log | journal | `~/Library/Logs/<name>.log` | `%LOCALAPPDATA%\<name>\<name>.log` |

A system update keeps the binary in `/opt` if the first install copied it
there. The data directory exists when the service starts. The config and
cache directories may not exist, and the app needs to create them before it
writes there. Only a daemon with `cache(true)` has a cache directory.

## Packaging

The scripts in `packaging/` build an app's archives, Linux packages, macOS pkg
and Windows setup program, locally or in CI. See
[packaging/README.md](packaging/README.md).

Most apps start with users who install them by hand, and a distribution
packages them later. n0-daemon keeps the two apart:

- `install` and `uninstall` refuse a service of the app's name that n0-daemon
  did not write, such as a package's unit in `/usr/lib/systemd/system`. The
  error points to the package manager.
- A unit in `/usr/lib/systemd` that n0-daemon wrote, such as the output of
  `definition --binary`, counts as the app's own. While it stays disabled and
  stopped, it counts as not installed. `status`, `start`, `stop` and `restart`
  work on it.
- From the package's binary, `install` enables the package's unit and
  `uninstall` disables it, and the file stays. If the install asks for other
  arguments or environment variables than the unit has, it fails, because the
  unit would run without them. From another binary, both commands fail
  with an error that points to the package manager.
- With `install --override`, a binary writes a unit to `/etc`, and that unit
  takes precedence over the package's.
- A package builds the app with `N0_DAEMON_PACKAGED=1`. Its `install` then runs
  the packaged binary where it is, so package updates reach the service.
- A package can ship a unit of the app's name, such as the output of
  `definition --system --binary /usr/bin/<name>`.
- A package's build reads what it needs from the hidden `package-info`
  command, one `key=value` line each: `name`, `display_name`, `description`,
  `n0_daemon_version`, and `identifier` if the daemon sets one. The
  output is for n0-daemon's own packaging, and it may change in any release.
- A user who installed by hand before the package came runs `uninstall` to hand
  the service over. The data and config directories stay.
- A binary in the Nix store runs from its profile's link, such as
  `~/.nix-profile/bin/<name>`, and is not copied. A copy would still use
  libraries in the store, and garbage collection can remove them. A Nix package
  needs no `N0_DAEMON_PACKAGED`. A system service needs the binary in a profile
  only root can change, such as `/nix/var/nix/profiles/default`.
- For a newer version than the package's, run the newer binary's `install
  --override`. On systemd, its unit in `/etc` then takes precedence over the
  package's unit. The `uninstall` plan prints the command to start the package's
  unit again.

## Notes

### Rights and security

- Changing a system service needs root, or administrator rights on Windows.
  Root cannot manage a user service on Linux or macOS.
- A system service runs as root, so only root may change its binary. If another
  user can change `/usr/local/bin`, as with Homebrew on an Intel Mac, a system
  install copies the binary to `/opt/<name>/bin` instead. For the same reason,
  `--in-place` needs a binary only root can change.
- Every local user can read the data directory, the log, and the service
  definition with its arguments and environment. Keep secrets in files only the
  service can read.

### Installing by hand

- The script writes the service definition with `definition -o`. Run the
  command without `-o` to read the definition first.
- The script keeps no record of the binary it copies, so an uninstall keeps the
  binary. Remove it yourself.
- On Windows the script is for PowerShell.

### Linux

- Without systemd, as on Alpine or in most containers, the commands that change
  or control the service fail before they change anything.
  `Daemon::check_reachable` lets an app check first.
- A user service needs the user's systemd instance. A shell from `su` or `sudo`
  cannot reach it.
- A user service takes `XDG_STATE_HOME`, `XDG_CONFIG_HOME` and `XDG_CACHE_HOME`
  from the systemd user instance. Set them in `~/.config/environment.d`, and not
  only in a shell profile, or the service and the commands use different
  directories.
- NixOS declares system services in its configuration, so a system install
  fails there. Put the output of `definition --in-place` into the configuration
  instead.

### Windows

A user daemon starts at sign-in from the registry's Run key. Windows opens a
console window for it. The daemon then starts itself again without a window,
and the first window closes.

To avoid the window, set the `detached` [console allocation policy] in the
app's manifest. Windows then starts the binary without a console, unless it
runs in a terminal. This works on Windows 11 24H2 and later. Older versions of
Windows ignore the setting and still show the window for a moment.

```xml
<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <consoleAllocationPolicy xmlns="http://schemas.microsoft.com/SMI/2024/WindowsSettings">detached</consoleAllocationPolicy>
    </windowsSettings>
  </application>
</assembly>
```

The [embed-manifest] crate embeds this file from the app's `build.rs`. If the
app already embeds a manifest, add the element to it.

```rust
fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest::embed_manifest_file("app.exe.manifest").expect("embed the manifest");
    }
    println!("cargo:rerun-if-changed=app.exe.manifest");
}
```

The setting also removes the console window of a shortcut that runs a command
such as `daemon start`. A binary that starts from Explorer then shows no output.

[console allocation policy]: https://learn.microsoft.com/en-us/windows/console/console-allocation-policy
[embed-manifest]: https://crates.io/crates/embed-manifest

## Build options

| Option | Effect |
| --- | --- |
| Feature `clap` | Adds `DaemonCommand`, the subcommand for a clap CLI. |
| `N0_DAEMON_PACKAGED=1` at build time | `install` runs the binary where it is by default, as `in_place(true)` does. For distribution packages. |

## License

Copyright 2026 N0, INC.

This project is licensed under either of

 * Apache License, Version 2.0, ([LICENSE-APACHE](LICENSE-APACHE) or
   http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license ([LICENSE-MIT](LICENSE-MIT) or
   http://opensource.org/licenses/MIT)

at your option.
