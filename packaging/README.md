# Packaging

`build.py` builds an n0-daemon app's archives, packages and installers for the
system it runs on, and `release.py` publishes them as a GitHub release. Both
need Python 3.11 or newer.

| System | Formats | Tools |
| --- | --- | --- |
| Linux | `tar.gz`, `deb`, `rpm`, `archlinux` | nfpm for deb, rpm and archlinux |
| macOS | `pkg`, `tar.gz` | the Xcode command line tools |
| Windows | `setup`, `zip` | Inno Setup 6 or 7 for setup |

From the app's repository, after a release build of each target:

```sh
python3 path/to/n0-daemon/packaging/build.py --config packaging/package.toml --binaries target --out dist
```

The build gets the units and names from a binary the machine runs, with
`definition --binary` and the hidden `package-info` command. It refuses a
binary of another n0-daemon release. `--smoke` installs and removes each
package on the machine, so only CI runs it.

The packages run the binary's own commands. A fresh Debian install enables and
starts the system service, rpm follows the distribution's presets, and Arch
enables nothing. The macOS pkg and the Windows setup program install for the
user. The macOS tar.gz holds the binaries without the app. On Windows,
`n0-daemon.iss` handles Setup's events with event attributes, so the `extra`
file can handle them too, such as a `PrepareToInstall` that stops an older
helper.

## package.toml

Paths are relative to `package.toml`, and
[`examples/hello.package.toml`](../examples/hello.package.toml) is an example.

| Key | What it is |
| --- | --- |
| `name`, `command` | The file name of the binary, and the arguments before n0-daemon's commands, such as `["daemon"]`. |
| `maintainer`, `homepage`, `license`, `description` | The package metadata. The homepage and license default to `Cargo.toml`'s, and the description to the daemon's. |
| `license-files`, `docs` | Files that every package and archive ships. The license files default to the `LICENSE` files next to `Cargo.toml`. |
| `note` | A line for the installer pages and the release notes. |
| `executable` | A desktop program of the app. The macOS app opens it, and Windows gets a Start menu entry for it. |
| `after-install` | Commands of the binary to run after each install, such as `[["control", "pair-gui"]]`. |
| `[linux]` `formats` | `["tar.gz"]` by default. |
| `[macos]` `formats`, `icon`, `info` | `formats` defaults to `["pkg", "tar.gz"]`. `info` adds keys to `Info.plist`. The app must set `Daemon::identifier`, which is also the app's bundle id. |
| `[macos]` `start-stop`, `hooks` | `start-stop = false` leaves out Start and Stop. `hooks` are the app's own `preinstall` and `postinstall` scripts. |
| `[windows]` `formats`, `app-id`, `publisher`, `icon`, `extra` | `formats` defaults to `["setup", "zip"]`. The setup program needs `app-id`, a GUID. Setup finds an installed version by it, so it must never change. |
| `[windows]` `start-name`, `stop-name`, `run` | The Start and Stop entries of the Start menu, and entries Setup offers to open after the install. A `run` entry with `shortcut = "<name>"` is also a Start menu entry. |
| `[archive]` `files` | More files for the archives. |

Next to `package.toml`, the build also picks up `macos/AppIcon.icns`,
`windows/<name>.ico` and `smoke.py`. The smoke test runs `smoke.py` after each
step, with `N0_PACKAGE_PHASE`, `N0_PACKAGE_BINARY` and `N0_PACKAGE_KIND` set.
The version of the packages is the one in `Cargo.toml`.

## CI

```yaml
# In a job for each target, after cargo build --release --target <target>:
- uses: n0-computer/n0-daemon/.github/actions/package@<ref>
  with: { config: packaging/package.toml, binaries: target, smoke: true }
# In a job on a tag, after those, with the contents: write permission:
- uses: n0-computer/n0-daemon/.github/actions/release@<ref>
  with: { config: packaging/package.toml }
```

The package action uploads its files as an `n0-packages-*` artifact, and the
release action publishes every such artifact with a `SHA256SUMS` file. Their
`action.yml` files list the other inputs, such as the signing certificates.
pinact's `--verify-min-age` refuses a young n0-daemon commit, so this
repository's `.github/pinact.yaml` ignores n0-computer's own actions.
