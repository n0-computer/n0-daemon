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

### Packages and installers

`packaging/build.py` builds an app's packages, installers and archives, one
system at a time. It gets the units from `definition --binary /usr/bin/<name>`,
and the names from the hidden `package-info` command, of a binary the machine
runs. The scripts come from the templates in `packaging/templates`, and run the
binary's own commands, so the service is the one `install` sets up:

- Linux: the maintainer scripts. A fresh Debian install enables and starts the
  system service. An rpm install follows the distribution's presets, and an
  Arch install enables nothing. An upgrade restarts a running service, a
  removal stops it, and a Debian purge also removes its data.
- macOS: scripts that run `install --user --in-place` and the app's `hooks`,
  and the Start, Stop and Uninstall commands.
- Windows: `n0-daemon.iss`. It stops an older version before an upgrade,
  installs the service after the files, and removes it before an uninstall.
  To stop an older helper first, `#define N0DaemonBeforeStop` in the `extra`
  file, and write `N0DaemonBeforeStop(): String`. It returns an empty string
  to go on, or the reason to stop Setup.

`stop --if-installed` and `uninstall --if-installed` let installers run them
without a check first. The scripts use the binary's commands, so the build
refuses a binary of another n0-daemon release: another minor release in 0.x,
and from 1.0 on another major release or an older one.

Run it from the app's repository on the system the files are for, after
`cargo build --release --target <target>`:

```sh
python3 path/to/n0-daemon/packaging/build.py --config packaging/package.toml --binaries target --out dist
```

It needs Python 3.11 or newer, and for each format:

| System | Formats | Tools |
| --- | --- | --- |
| Linux | `tar.gz`, `deb`, `rpm`, `archlinux` | nfpm for deb, rpm and archlinux |
| macOS | `pkg`, `tar.gz` | pkgbuild, productbuild and codesign, from the Xcode command line tools |
| Windows | `setup`, `zip` | Inno Setup 6 or 7 for setup |

`--smoke` installs, upgrades and removes each package on the machine, so
only CI runs it. `packaging/release.py` writes the release notes and publishes
a GitHub release with `gh`.

### Packages in CI

The composite action `.github/actions/package` installs the tools and runs
`build.py` for the runner's system, with built binaries, one directory per
Rust target. With `smoke: true`, it then installs, upgrades and removes each
package, and checks each archive. The `packages` job of this repository's CI
runs it on the `hello` example:

```yaml
- uses: n0-computer/n0-daemon/.github/actions/package@<ref>
  with:
    config: packaging/package.toml
    binaries: binaries
    out: dist
    smoke: true
    macos-certificate: ${{ secrets.MACOS_CERTIFICATE }}
```

- `binaries` holds one directory of binaries per Rust target. It can also be
  cargo's `target` directory after `cargo build --release --target <target>`.
- `version` defaults to the version in `Cargo.toml`. On a tag build, the tag
  must end in it, such as `v1.2.0`.
- `targets` limits the build to the targets that start with one of its
  words, such as `aarch64`.
- The action writes every file into `out`, with no directories, and uploads
  them as an artifact for the release action, unless `upload` is `false`.
- A binary the runner can run gives the units and names for every target.
  The Linux and Windows archives need no such binary, so a runner can pack the
  archives of a target it cross-compiles. The smoke test skips the packages of
  other architectures.
- The smoke test also checks n0-daemon's own parts: the owner of the macOS
  app, the Stop and Start commands, and the Windows startup entry. After each
  uninstall and Stop, it waits until `status` reports the service as not
  installed, so the service no longer runs. An app's `[smoke] check` tests
  only the app.
- The archive check unpacks the archive and looks for its files. The binaries
  of a musl target must be static. On Linux in CI, the check also installs,
  upgrades and uninstalls the service from the archive, and runs the
  `[smoke] check` after each step. It does so in each scope where
  `definition` works, as an app can refuse the system scope.
- When the smoke test fails, it prints the end of the service's log.

A release job publishes the files of every job with the composite action
`.github/actions/release`, which runs `release.py`. It needs the `contents: write` permission, and no
other step:

```yaml
- uses: n0-computer/n0-daemon/.github/actions/release@<ref>
  with:
    config: packaging/package.toml
```

- It checks out the directory of `config`, and downloads the artifacts that
  `artifacts` names, `n0-packages-*` by default. A job of the app's own, such
  as one that builds a Synology package, can upload its files as one more
  such artifact.
- It writes a `SHA256SUMS` file for the files, unless `checksums` is `false`.
- The notes start with a download section, with one line for each kind of
  file. The `[release] notes` file follows. A new release then also gets
  GitHub's generated notes. They start at the last release with the same tag
  prefix, such as `cli-v` in `cli-v1.2.0`.
- On a release that exists, it uploads the files again.
- With `publish: false`, it only writes the notes, to the file of its `notes`
  output.

pinact's `--verify-min-age` refuses pins to commits younger than a minimum
age. A new n0-daemon commit is too young for it. To allow the pin, ignore
n0-computer's own actions in `.github/pinact.yaml`, as this repository does:

```yaml
rules:
  - ignore: true
    conditions:
      - expr: |
          ActionRepoOwner == "n0-computer"
```

`package.toml` holds what the binary does not know. Its paths are relative to
`package.toml`. The build reads `Cargo.toml` in the working directory for the
defaults that the table names.

| Key | What it is |
| --- | --- |
| `name`, `command` | The file name of the binary, and the arguments before n0-daemon's commands, such as `["daemon"]`. |
| `maintainer`, `homepage`, `license`, `description` | The package's metadata. The homepage defaults to the homepage or repository in `Cargo.toml`, and the license to its license. The description defaults to the daemon's, and the units link to the homepage. |
| `license-files` | The license texts, such as `["LICENSE-MIT", "LICENSE-APACHE"]`. They default to the `LICENSE` files next to `Cargo.toml`. Every package and archive ships them. The deb gets a Debian copyright file with each text. The name of a file names its license, such as `LICENSE-MIT` for MIT. |
| `docs` | Documents that every package and archive ships, such as `["README.md"]`: in `/usr/share/doc/<name>` on Linux, in the app's `Contents/Resources` on macOS, and in the install directory on Windows. |
| `note` | A line of the app's own for the installers and the release notes, such as what the app needs next. It follows n0-daemon's text: the install is for the user's account, needs no administrator rights, and starts the app at login. That text also says where the app and its commands are, and that Uninstall keeps the data. It names the system settings for the start at login. |
| `executable` | A desktop program of the app, such as `"iroh-share-gui"`. On macOS, the app opens it and shows in the Dock. Without it, the app stays out of the Dock. On Windows, it gets a Start menu entry, and Setup offers to open it after the install. |
| `after-install` | Commands of the binary to run after each install, such as `[["control", "pair-gui"]]`. |
| `[linux]` `formats`, `section`, `contents` | The Linux files, the Debian section, and more files for the packages to ship. `formats` defaults to `["tar.gz"]`, and can add `deb`, `rpm` and `archlinux`. |
| `[macos]` `formats` | The macOS files: `pkg` and `tar.gz` by default. Both hold the app bundle. |
| `[macos]` `resources`, `icon`, `info`, `minimum` | The app bundle, with every binary in `Contents/MacOS`. `resources` go into `Contents/Resources`. The build sets `NSHighResolutionCapable` in `Info.plist`, and `info` adds more keys. The `icon` defaults to `macos/AppIcon.icns`, if that file is there. The bundle identifier is the daemon's, so the app sets `Daemon::bundle_identifier`. |
| `[macos]` `start-stop`, `welcome`, `conclusion`, `hooks` | Start and Stop commands, installer pages, and `preinstall` and `postinstall` scripts of the app. `start-stop = false` leaves out Start and Stop. Without `conclusion`, the last page has n0-daemon's text and the `note`. Stop removes the service, so it stays off at the next login. On Windows, the service starts again at the next login. |
| `[windows]` `formats` | The Windows files: `setup` and `zip` by default. |
| `[windows]` `app-id`, `publisher`, `icon`, `files`, `info-before`, `extra` | The setup program. Setup finds the installed version by `app-id`, so it must never change. Without `app-id`, the build makes one from the bundle identifier, and it changes if the bundle identifier changes. An app that may rename its bundle identifier sets `app-id`. Without `info-before`, the first page has n0-daemon's text and the `note`. The `icon` defaults to `windows/<name>.ico`, if that file is there. It also goes into the install directory for the shortcuts and the uninstall entry. `extra` is Inno Setup code to include. |
| `[windows]` `start-stop`, `start-name`, `stop-name` | Start menu entries that start and stop the service, and their names. `start-stop = false` leaves them out. |
| `[windows]` `shortcuts` | More Start menu entries, each with a `name` and a `file` in the install directory or a URL. With `icon = true`, an entry has the app's icon. Without it, an entry for another .exe keeps that program's icon. |
| `[windows]` `run` | Entries that Setup offers to open after the install, each with a `file` and a `description`. With `unchecked = true`, the box of an entry starts unticked. With `shortcut = "<name>"`, the entry is also a Start menu entry of that name. |
| `[archive]` `files` | More files for the archives. An archive holds the binaries, the docs and the license files, and on macOS the app bundle. The same files give the same archive. The build sorts its entries and makes root their owner. They have the time of `SOURCE_DATE_EPOCH`, or of the last commit. |
| `[release]` `notes` | A Markdown file for the release notes, after the download section. It defaults to `release-notes.md` next to `package.toml`, if that file is there. |
| `[release]` `file-name`, `arches` | A name for every file. In a table, each kind of file gets its own name, with a `default` for the rest. The kinds are the formats: deb, rpm, archlinux, pkg, setup, tar.gz and zip. `arches` maps the architectures of Rust targets. The defaults name a file `{name}-{version}-{system}-{arch}.{ext}`, and a setup `{name}-{version}-{system}-{arch}-setup.{ext}`, with `x64` for x86_64 and `arm64` for aarch64. |
| `[smoke]` `check` | A command to run after the install, the upgrade and the uninstall, and on macOS after Stop, as the phase `stop`. It defaults to `python smoke.py` if `smoke.py` is next to `package.toml`. It runs with `N0_PACKAGE_PHASE`, `N0_PACKAGE_BINARY`, `N0_PACKAGE_KIND` and `N0_PACKAGE_SCOPE` set. The kind is `package`, or `archive` for an install from the Linux archive. The scope of a package is `system` on Linux and `user` elsewhere. |

Signing runs only if the caller passes these inputs:

- `macos-certificate` and `macos-certificate-password`: a .p12 with the
  Developer ID Application and Installer identities.
- `apple-api-key`, `apple-api-key-id` and `apple-api-issuer`: an App Store
  Connect API key, to notarize the pkg.
- `windows-certificate` and `windows-certificate-password`: a .pfx to sign
  the binaries and the installer.

Without them, the build signs the macOS app ad hoc, and signs nothing else.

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
