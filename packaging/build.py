"""Builds an n0-daemon app's packages, installers and archives, and can test them.

Run it on the system the files are for, from the root of the app's repository,
after a release build of each target:

    python3 packaging/build.py --config packaging/package.toml --binaries target --out dist

Each system builds the formats its table in package.toml lists:

- Linux: tar.gz, and deb, rpm and archlinux with nfpm.
- macOS: pkg, with pkgbuild and productbuild from the Xcode command line tools,
  and tar.gz.
- Windows: setup, with Inno Setup 6 or 7, and zip.

The app's binary gives what only it knows: its systemd units, from
`definition --binary`, and its names, from its hidden `package-info` command.
The scripts and pages of the packages come from the templates next to this
file. With `--smoke`, the build installs, upgrades and removes each package on
this machine, so run it only on a CI runner or a machine set up for the test.
"""

import argparse
import base64
import gzip
import html
import json
import os
import pathlib
import platform
import plistlib
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import tomllib
import uuid
import xml.etree.ElementTree as ET
import zipfile

# The templates of the scripts and pages. A placeholder such as @UNIT@ takes a value of the build.
TEMPLATES = pathlib.Path(__file__).resolve().parent / "templates"
# The Cargo.toml of n0-daemon, whose version the app's binary must match.
N0_DAEMON_MANIFEST = pathlib.Path(__file__).resolve().parent.parent / "Cargo.toml"
# The formats each system can build, and the ones it builds without a formats list.
FORMATS = {
    "linux": (["tar.gz", "deb", "rpm", "archlinux"], ["tar.gz"]),
    "macos": (["pkg", "tar.gz"], ["pkg", "tar.gz"]),
    "windows": (["setup", "zip"], ["setup", "zip"]),
}
ARCHIVES = ["tar.gz", "zip"]
NFPM_ARCHES = {"x86_64": "amd64", "aarch64": "arm64"}
WINDOWS_ARCHES = {"x86_64": "x64", "aarch64": "arm64"}
EXTENSIONS = {"deb": "deb", "rpm": "rpm", "archlinux": "pkg.tar.zst"}
# `daemon status` exits with 4 when the service is not installed. A disabled and stopped
# package unit counts as not installed too.
NOT_INSTALLED = 4
# The namespace of the Windows app ids that the build makes from bundle identifiers. Never change it.
APP_ID_NAMESPACE = uuid.UUID("6d74c0f1-7055-4984-9117-a601cb5a195a")
# The signing inputs. The build takes them out of its environment, so no other program sees them.
SECRETS = ["N0_MACOS_CERTIFICATE", "N0_MACOS_CERTIFICATE_PASSWORD", "N0_APPLE_API_KEY", "N0_APPLE_API_KEY_ID",
           "N0_APPLE_API_ISSUER", "N0_WINDOWS_CERTIFICATE", "N0_WINDOWS_CERTIFICATE_PASSWORD"]


def main():
    """Parses the arguments, builds the files, and deletes the work directory."""
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--config", required=True, type=pathlib.Path, help="the app's package.toml")
    parser.add_argument("--binaries", required=True, type=pathlib.Path,
                        help="a directory with one directory of binaries per Rust target, such as cargo's target")
    parser.add_argument("--version", help="the version of the packages, which defaults to Cargo.toml's")
    parser.add_argument("--out", required=True, type=pathlib.Path, help="the directory for the files")
    parser.add_argument("--target", action="append", default=[],
                        help="build only for the targets that start with this, such as aarch64")
    parser.add_argument("--smoke", action="store_true",
                        help="install, upgrade and remove each package on this machine")
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    secrets = {name: os.environ.pop(name) for name in SECRETS if os.environ.get(name)}
    version = args.version or cargo_version()
    app = App(args.config.resolve(), args.binaries.resolve(), version, args.out.resolve(), args.target, secrets)
    try:
        run(app, args.smoke)
    finally:
        app.clean_up()


def run(app, smoke_test):
    """Builds the formats of this system, and runs the smoke test on them if `smoke_test`."""
    if not app.targets():
        print(f"::notice::{app.binaries} has no binaries for this runner's targets, so the build makes nothing.")
        return
    # The action uploads the files as an artifact with a name of their own.
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            output.write(f"artifact=n0-packages-{app.system}-{'-'.join(t.name for t in app.targets())}\n")
    build, smoke = {
        "linux": (app.linux, app.smoke_linux),
        "macos": (app.macos, app.smoke_macos),
        "windows": (app.windows, app.smoke_windows),
    }[app.system]
    formats = app.formats()
    # Each built file, with the target directory of its binaries. The archives come last,
    # as they hold the signed binaries and the macOS app.
    built = build(formats)
    built |= app.archives(formats)
    for package in built:
        print(package)
    if smoke_test:
        # The smoke test runs only what this machine runs.
        host = app.host()
        tested = [package for package, target in built.items() if host and target == host]
        for package in built.keys() - set(tested):
            print(f"skipped: this machine does not run {package.name}, so the smoke test leaves it out")
        try:
            if tested:
                smoke(tested)
            for archive in tested:
                if archive.name.endswith(tuple(f".{fmt}" for fmt in ARCHIVES)):
                    app.smoke_archive(archive, host)
        except (SystemExit, subprocess.CalledProcessError):
            app.print_logs(host)
            raise


class App:
    """An app's package.toml and binaries, and the files the build makes from them."""

    def __init__(self, config, binaries, version, out, prefixes, secrets):
        self.config = with_defaults(tomllib.loads(config.read_text()), config.parent)
        self.secrets = secrets
        self.keychain = None
        # The output of the binary's package-info command, once the build has asked for it.
        self.info = None
        self.root = config.parent
        self.name = self.config["name"]
        self.command = self.config.get("command", ["daemon"])
        self.version = version
        self.out = out
        self.prefixes = prefixes
        self.system = {"linux": "linux", "darwin": "macos", "win32": "windows"}[sys.platform]
        # The app bundle of each macOS target, for an archive to hold.
        self.apps = {}
        self.work = pathlib.Path(tempfile.mkdtemp(prefix="n0-daemon-package-"))
        self.binaries = self.staged(binaries)
        # Artifacts lose the executable bit on their way between jobs.
        if self.system != "windows":
            for path in self.binaries.glob("*/*"):
                if path.is_file():
                    path.chmod(path.stat().st_mode | 0o111)

    # Binaries and targets

    def staged(self, binaries):
        """Returns the directory with one directory of binaries per target.

        In cargo's target directory, the binaries of a target are the files at the top of
        `<target>/release`: .exe files for Windows, and files without an extension elsewhere.
        """
        releases = sorted(path for path in binaries.glob("*/release") if path.is_dir())
        if not releases:
            return binaries
        staged = self.work / "binaries"
        for release in releases:
            windows = "-windows-" in release.parent.name
            files = [path for path in release.iterdir() if path.is_file() and not path.name.startswith(".")
                     and (path.suffix == ".exe" if windows else not path.suffix)]
            (staged / release.parent.name).mkdir(parents=True)
            for path in files:
                shutil.copy2(path, staged / release.parent.name / path.name)
        return staged

    def targets(self, limited=True):
        """Returns this system's target directories, as `--target` limits them if `limited`."""
        word = {"linux": "-linux-", "macos": "-apple-darwin", "windows": "-windows-"}[self.system]
        return sorted(path for path in self.binaries.iterdir()
                      if path.is_dir() and word in path.name
                      and (not limited or not self.prefixes or any(path.name.startswith(p) for p in self.prefixes)))

    def host(self):
        """Returns the target directory with a binary this machine runs, or None.

        It looks at every target, as `--target` limits only the packages.
        """
        machine = platform.machine().lower()
        machine = {"amd64": "x86_64", "arm64": "aarch64"}.get(machine, machine)
        return next((target for target in self.targets(limited=False)
                     if target.name.startswith(f"{machine}-") and self.binary(target).is_file()), None)

    def binary(self, target):
        """Returns the app's binary of `target`."""
        suffix = ".exe" if self.system == "windows" else ""
        return target / f"{self.name}{suffix}"

    def arch(self, target):
        """Returns the architecture of `target` in the names of this system's packages."""
        arch = target.name.split("-")[0]
        names = {"linux": NFPM_ARCHES, "windows": WINDOWS_ARCHES, "macos": {"aarch64": "arm64"}}[self.system]
        return names.get(arch, arch)

    def formats(self):
        """Returns the formats this system's table in package.toml lists, or the system's defaults."""
        known, default = FORMATS[self.system]
        formats = self.config.get(self.system, {}).get("formats", default)
        unknown = [fmt for fmt in formats if fmt not in known]
        if unknown:
            sys.exit(f"failed: [{self.system}] formats lists {', '.join(unknown)}, "
                     f"but this system builds only {', '.join(known)}")
        return formats

    def path(self, value):
        """Returns a path from package.toml, relative to its directory."""
        return (self.root / value).resolve()

    def clean_up(self):
        """Deletes the work directory and the signing keychain. The keychain also leaves the search list."""
        if self.keychain:
            subprocess.run(["security", "delete-keychain", self.keychain])
        shutil.rmtree(self.work, ignore_errors=True)

    # What the binary knows

    def run_binary(self, *args):
        """Returns the output of n0-daemon's command `args`, from a binary this machine runs.

        The output does not depend on the binary's own architecture, so a binary this
        machine runs writes it for every target.
        """
        host = self.host()
        if host is None:
            sys.exit(f"failed: the packages need a binary this machine runs, and {self.binaries} has none for "
                     f"{platform.machine()}. Add the binary of this machine's target, or build on a runner "
                     "of the package's architecture.")
        command = [str(self.binary(host)), *self.command, *args]
        # Windows decodes a pipe in its own code page without an encoding.
        result = subprocess.run(command, capture_output=True, encoding="utf-8")
        if result.returncode != 0:
            sys.exit(f"failed: {shlex.join(command)} exited with {result.returncode}:\n{result.stderr}")
        return result.stdout

    def package_info(self):
        """Returns the names of the daemon, such as display_name, from the binary's package-info command.

        It refuses a binary of an n0-daemon release that the templates do not match, and a
        display name that cannot name a file.
        """
        if self.info is None:
            # A description may hold U+2028, which splitlines takes for a line break.
            lines = self.run_binary("package-info").removesuffix("\n").split("\n")
            self.info = dict(line.split("=", 1) for line in lines)
            theirs, ours = self.info.get("n0_daemon_version", ""), n0_daemon_version()
            if not is_compatible(theirs, ours):
                sys.exit(f"failed: the binary has n0-daemon {theirs}, which this packaging for n0-daemon {ours} "
                         "cannot read")
            # The display name names the macOS app, the Windows install directory and the Start menu entries.
            display = self.info["display_name"]
            if (re.search(r'[<>:"/\\|?*]', display) or display != display.rstrip(". ")
                    or re.fullmatch(r"(?i)(con|prn|aux|nul|com\d|lpt\d)(\..*)?", display)):
                sys.exit(f"failed: the display name {display!r} cannot name a file on every system. "
                         "Change it with Daemon::display_name.")
        return self.info

    def bundle_identifier(self, use):
        """Returns the daemon's bundle identifier, and refuses a daemon without one for `use`."""
        bundle = self.package_info().get("bundle_identifier")
        if bundle is None:
            sys.exit(f"failed: {use} needs a bundle identifier. Set it in the app with Daemon::bundle_identifier.")
        return bundle

    def units(self):
        """Returns the system and user units of the binary in /usr/bin, which link to the homepage."""
        units = {}
        for scope in ["system", "user"]:
            unit = self.run_binary("definition", f"--{scope}", "--binary", f"/usr/bin/{self.name}")
            # systemd expands `%` in a unit, so a URL doubles it.
            if self.config.get("homepage"):
                documentation = f"Documentation={self.config['homepage'].replace('%', '%%')}\n"
                unit = re.sub(r"^(Description=.*\n)", lambda match: match[1] + documentation, unit, count=1,
                              flags=re.M)
            units[scope] = unit
        return units

    # Release files

    def release_file_name(self, target, ext, kind):
        """Returns the file name [release] file-name asks for.

        `kind` is the format, such as deb. `{arch}` is the name [release] arches gives the
        target's architecture, such as x64 for x86_64, or else the name in this system's packages.
        """
        release = self.config["release"]
        pattern = release["file-name"]
        # A table names each kind, such as setup, with a default for the rest.
        if isinstance(pattern, dict):
            pattern = pattern.get(kind, pattern["default"])
        arch = release["arches"].get(target.name.split("-")[0], self.arch(target))
        return pattern.format(name=self.name, version=self.version, system=self.system, arch=arch, ext=ext)

    def release_name(self, path, target, ext, kind):
        """Moves `path` into the output directory with the name [release] file-name asks for."""
        renamed = self.out / self.release_file_name(target, ext, kind)
        shutil.move(path, renamed)
        return renamed

    def docs(self):
        """Returns the docs that every package and archive ships."""
        return [self.path(file) for file in self.config.get("docs", [])]

    def license_files(self):
        """Returns the license files that every package and archive ships."""
        return [self.path(file) for file in self.config.get("license-files", [])]

    def shipped(self):
        """Returns the docs and the license files."""
        return list(dict.fromkeys(self.docs() + self.license_files()))

    def archives(self, formats):
        """Packs each target's binaries, the docs, the license files and the [archive] files.

        It packs nothing unless `formats` lists this system's archive. On macOS, the archive
        also holds the app bundle that the pkg holds.
        """
        ext = next((fmt for fmt in formats if fmt in ARCHIVES), None)
        if ext is None:
            return {}
        built = {}
        for target in self.targets():
            name = self.release_file_name(target, ext, ext)
            # The directory in the archive has the archive's name.
            stem = name.removesuffix(f".{ext}")
            path = self.out / name
            self.pack(path, stem, self.archive_members(target))
            built[path] = target
        return built

    def archive_members(self, target):
        """Returns the files and directories at the top of the archive of `target`."""
        members = [self.apps[target.name]] if self.system == "macos" else []
        members += sorted(target.iterdir())
        members += [self.path(file) for file in self.config.get("archive", {}).get("files", [])] + self.shipped()
        return sorted(set(members), key=lambda member: member.name)

    def pack(self, path, stem, members):
        """Writes the same archive from the same files: one directory, sorted entries, one time, root as owner."""
        entries = [(stem, None)]
        for member in members:
            entries += [(f"{stem}/{file.relative_to(member.parent).as_posix()}", file) for file in walk(member)]
        epoch = self.epoch()
        # Windows marks .exe files as executable too.
        mode = lambda file: 0o755 if file is None or file.is_dir() or file.stat().st_mode & 0o100 else 0o644
        if path.suffix == ".zip":
            with zipfile.ZipFile(path, "w") as archive:
                for name, file in entries:
                    directory = file is None or file.is_dir()
                    # A zip holds no time before 1980.
                    info = zipfile.ZipInfo(name + "/" if directory else name, time.gmtime(max(epoch, 315532800))[:6])
                    info.create_system = 3
                    info.external_attr = ((0o040000 if directory else 0o100000) | mode(file)) << 16
                    info.compress_type = zipfile.ZIP_STORED if directory else zipfile.ZIP_DEFLATED
                    archive.writestr(info, b"" if directory else file.read_bytes())
            return
        with path.open("wb") as raw, gzip.GzipFile("", "wb", fileobj=raw, mtime=epoch) as compressed, \
                tarfile.open(fileobj=compressed, mode="w", format=tarfile.PAX_FORMAT) as archive:
            for name, file in entries:
                if file is None:
                    info = tarfile.TarInfo(name)
                    info.type = tarfile.DIRTYPE
                else:
                    info = archive.gettarinfo(file, name)
                info.uid = info.gid = 0
                info.uname = info.gname = "root"
                info.mtime = epoch
                if not info.issym():
                    info.mode = mode(file)
                if info.isreg():
                    with file.open("rb") as data:
                        archive.addfile(info, data)
                else:
                    archive.addfile(info)

    def epoch(self):
        """Returns the time of every archive entry: SOURCE_DATE_EPOCH, or the time of the last commit."""
        if os.environ.get("SOURCE_DATE_EPOCH"):
            return int(os.environ["SOURCE_DATE_EPOCH"])
        commit = subprocess.run(["git", "-C", str(self.root), "log", "-1", "--format=%ct"],
                                capture_output=True, text=True)
        return int(commit.stdout) if commit.returncode == 0 and commit.stdout.strip() else 0

    # Linux

    def linux(self, formats):
        """Builds the deb, rpm and Arch Linux packages of each target that `formats` lists, with nfpm."""
        packagers = [fmt for fmt in formats if fmt in EXTENSIONS]
        if not packagers:
            return {}
        info = self.package_info()
        unit = f"{info['name']}.service"
        units = self.units()
        files = self.work / "linux"
        for scope, text in units.items():
            write(files / "systemd" / scope / unit, text)
        values = {"UNIT": unit, "PURGE": shlex.join(purged_dirs(units["system"]))}
        for template in (TEMPLATES / "linux").iterdir():
            write(files / "scripts" / template.name, fill(f"linux/{template.name}", values), executable=True)
        script = lambda name: str(files / "scripts" / name)
        linux = self.config.get("linux", {})
        built = {}
        for target in self.targets():
            work = self.work / target.name
            work.mkdir()
            # JSON is also YAML, so nfpm reads it.
            config = {
                "name": self.name,
                "contents": [
                    {"src": str(self.binary(target)), "dst": f"/usr/bin/{self.name}", "file_info": {"mode": 0o755}},
                    *({"src": str(files / "systemd" / scope / unit), "dst": f"/usr/lib/systemd/{scope}/{unit}"}
                      for scope in units),
                ],
                "scripts": {"postinstall": script("postinstall-arch.sh"), "preremove": script("preremove.sh"),
                            "postremove": script("postremove.sh")},
                "overrides": {"deb": {"scripts": {"postinstall": script("postinstall-deb.sh")}},
                              "rpm": {"scripts": {"postinstall": script("postinstall-rpm.sh")}}},
                "archlinux": {"scripts": {"postupgrade": script("postupgrade-arch.sh")}},
            }
            config["contents"] += [{**content, "src": str(self.path(content["src"]))}
                                   for content in linux.get("contents", [])]
            config["contents"] += [{"src": str(doc), "dst": f"/usr/share/doc/{self.name}/{doc.name}"}
                                   for doc in self.docs()]
            config["contents"] += self.license_contents(work)
            config.update({
                "version": self.version,
                "release": "1",
                "arch": self.arch(target),
                "platform": "linux",
                "section": linux.get("section", "net"),
                "maintainer": self.config.get("maintainer", ""),
                "homepage": self.config.get("homepage", ""),
                "license": self.config.get("license", ""),
                "description": self.config.get("description", info["description"]),
            })
            write(work / "nfpm.yaml", json.dumps(config, indent=2))
            out = work / "packages"
            out.mkdir()
            for fmt in packagers:
                before = set(out.iterdir())
                subprocess.run(["nfpm", "package", "-f", str(work / "nfpm.yaml"), "-p", fmt, "-t", str(out)],
                               check=True)
                for path in sorted(set(out.iterdir()) - before):
                    built[self.release_name(path, target, EXTENSIONS[fmt], fmt)] = target
        return built

    def license_contents(self, work):
        """Returns the nfpm contents of the license files.

        The deb gets a Debian copyright file, and rpm and Arch Linux get the files in /usr/share/licenses.
        """
        files = self.license_files()
        if not files:
            return []
        (work / "copyright").write_text(self.debian_copyright(files))
        contents = [{"src": str(work / "copyright"), "dst": f"/usr/share/doc/{self.name}/copyright", "packager": "deb"}]
        for file in files:
            for packager in ["rpm", "archlinux"]:
                contents.append({"src": str(file), "dst": f"/usr/share/licenses/{self.name}/{file.name}",
                                 "packager": packager})
        return contents

    def debian_copyright(self, files):
        """Returns Debian's machine-readable copyright file, with the text of each license.

        The name of a license file names its license, such as LICENSE-MIT for MIT.
        """
        license = self.config.get("license")
        if not license:
            sys.exit("failed: license-files needs the license, such as \"MIT OR Apache-2.0\"")
        ids = [word for word in re.findall(r"[\w.+-]+", license) if word not in ("OR", "AND", "WITH")]
        # Debian calls the MIT license Expat.
        debian = lambda text: re.sub(r"\bMIT\b", "Expat", text.replace(" OR ", " or ").replace(" AND ", " and "))
        texts = [file.read_text() for file in files]
        holder = next((line.removeprefix("Copyright").strip() for text in texts for line in text.splitlines()
                       if line.startswith("Copyright ") and "[" not in line), self.config.get("maintainer", self.name))
        fields = {"Format": "https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/",
                  "Upstream-Name": self.name, "Upstream-Contact": self.config.get("maintainer"),
                  "Source": self.config.get("homepage")}
        lines = [f"{key}: {value}" for key, value in fields.items() if value]
        lines += ["Comment: The binaries hold Rust crates under their own licenses.",
                  " Cargo.lock in the source lists them.", "", "Files: *", f"Copyright: {holder}",
                  f"License: {debian(license)}"]
        for spdx in ids:
            word = re.split(r"[-.]", spdx)[0].lower()
            text = texts[0] if len(ids) == len(files) == 1 else \
                next((text for file, text in zip(files, texts) if word in file.name.lower()), None)
            if text is None:
                sys.exit(f"failed: license-files has no file for {spdx}, with {word} in its name")
            body = [f" {line}" if line.strip() else " ." for line in text.strip().splitlines()]
            lines += ["", f"License: {debian(spdx)}", *body]
        return "\n".join(lines) + "\n"

    # macOS

    def macos(self, formats):
        """Builds and signs the app bundle of each target, and its pkg if `formats` lists it."""
        macos = self.config.get("macos", {})
        info = self.package_info()
        identity = self.import_certificate()
        built = {}
        for target in self.targets():
            work = self.work / target.name
            payload = work / "payload"
            app = payload / pathlib.PurePosixPath(self.macos_binary()).parents[2]
            self.build_app(app, target, info, macos)
            self.sign_app(app, identity)
            self.apps[target.name] = app
            if "pkg" in formats:
                built[self.pkg(target, work, payload, macos, identity)] = target
        return built

    def macos_binary(self):
        """Returns the binary in the app bundle, relative to the user's home."""
        return f"Applications/{self.package_info()['display_name']}.app/Contents/MacOS/{self.name}"

    def build_app(self, app, target, info, macos):
        """Writes the app bundle of `target`, with every binary of the target in Contents/MacOS."""
        contents = app / "Contents"
        (contents / "MacOS").mkdir(parents=True)
        # The app holds every binary, as the Windows installer and the archives do.
        for binary in sorted(path for path in target.iterdir() if path.is_file()):
            shutil.copy2(binary, contents / "MacOS" / binary.name)
        plist = {
            # A desktop program opens from the Dock. The daemon alone stays out of it.
            "CFBundleExecutable": self.config.get("executable", self.name),
            "CFBundleIdentifier": self.bundle_identifier("the macOS app"),
            "CFBundleName": info["display_name"],
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": self.version,
            "CFBundleVersion": self.version,
            "LSUIElement": "executable" not in self.config,
            "LSMinimumSystemVersion": macos.get("minimum", "13.0"),
            "NSHighResolutionCapable": True,
            **macos.get("info", {}),
        }
        resources = contents / "Resources"
        resources.mkdir()
        for resource in [self.path(resource) for resource in macos.get("resources", [])] + self.shipped():
            shutil.copy2(resource, resources)
        if "icon" in macos:
            shutil.copy2(self.path(macos["icon"]), resources / "AppIcon.icns")
            plist["CFBundleIconFile"] = "AppIcon"
        (contents / "Info.plist").write_bytes(plistlib.dumps(plist))

    def pkg(self, target, work, payload, macos, identity):
        """Builds the pkg of `target` that installs the app into the user's home, and returns its path."""
        info = self.package_info()
        display = info["display_name"]
        # A failed step of the app warns, and the install goes on, as with Inno Setup.
        after_install = ""
        for args in self.config.get("after-install", []):
            warning = shlex.quote(f"Warning: {info['name']} {shlex.join(args)} failed.")
            after_install += f'"$bin" {shlex.join(args)} || echo {warning} >&2\n'
        # The templates hold @DISPLAY@ and @BINARY@ inside single quotes.
        values = {"DISPLAY": sh_quoted(display), "BINARY": sh_quoted(self.macos_binary()),
                  "COMMAND": shlex.join(self.command), "AFTER_INSTALL": after_install}
        scripts = work / "scripts"
        for script in ["preinstall", "postinstall"]:
            write(scripts / script, fill(f"macos/{script}", values), executable=True)
        for action in ["Uninstall"] + (["Start", "Stop"] if macos.get("start-stop", True) else []):
            write(payload / "Applications" / f"{action} {display}.command", fill(f"macos/{action}.command", values),
                  executable=True)
        for hook, path in macos.get("hooks", {}).items():
            shutil.copy2(self.path(path), scripts / f"app-{hook}")
        identifier = f"{self.bundle_identifier('the pkg')}.user"
        components = work / "components.plist"
        subprocess.run(["pkgbuild", "--analyze", "--root", str(payload), str(components)], check=True)
        settings = plistlib.loads(components.read_bytes())
        for component in settings:
            component["BundleIsRelocatable"] = False
            component["BundleOverwriteAction"] = "upgrade"
        components.write_bytes(plistlib.dumps(settings))
        subprocess.run(["pkgbuild", "--root", str(payload), "--component-plist", str(components),
                        "--scripts", str(scripts), "--identifier", identifier, "--version", self.version,
                        "--install-location", "/", str(work / f"{self.name}-component.pkg")], check=True)
        resources = work / "resources"
        resources.mkdir()
        # The pages from package.toml, and a conclusion page about what the pkg did.
        pages = {}
        for page in ["welcome", "conclusion"]:
            if page in macos:
                shutil.copy2(self.path(macos[page]), resources)
                pages[page] = pathlib.Path(macos[page]).name
        if "conclusion" not in pages:
            write(resources / "conclusion.html", self.conclusion_page(display, macos))
            pages["conclusion"] = "conclusion.html"
        distribution = self.distribution(display, target, identifier, macos, pages)
        distribution.write(work / "distribution.xml", encoding="utf-8", xml_declaration=True)
        package = work / f"{self.name}-{self.version}-macos-{self.arch(target)}.pkg"
        sign = ["--sign", identity["installer"]] if identity else []
        subprocess.run(["productbuild", "--distribution", str(work / "distribution.xml"), "--package-path",
                        str(work), "--resources", str(resources), *sign, str(package)], check=True)
        self.notarize(package)
        return self.release_name(package, target, "pkg", "pkg")

    def distribution(self, display, target, identifier, macos, pages):
        """Returns the Distribution file of a pkg that installs into the user's home."""
        root = ET.Element("installer-gui-script", {"minSpecVersion": "2"})
        ET.SubElement(root, "title").text = display
        for page, file in pages.items():
            ET.SubElement(root, page, {"file": file})
        allowed = ET.SubElement(root, "allowed-os-versions")
        ET.SubElement(allowed, "os-version", {"min": macos.get("minimum", "13.0")})
        ET.SubElement(root, "options", {"customize": "never", "require-scripts": "true",
                                        "hostArchitectures": self.arch(target)})
        ET.SubElement(root, "domains", {"enable_anywhere": "false", "enable_localSystem": "false",
                                        "enable_currentUserHome": "true"})
        ET.SubElement(ET.SubElement(root, "choices-outline"), "line", {"choice": "default"})
        ET.SubElement(ET.SubElement(root, "choice", {"id": "default", "visible": "false"}), "pkg-ref",
                      {"id": identifier})
        component = ET.SubElement(root, "pkg-ref", {"id": identifier, "version": self.version, "auth": "none"})
        component.text = f"{self.name}-component.pkg"
        ET.indent(root)
        return ET.ElementTree(root)

    def conclusion_page(self, display, macos):
        """Returns the last page of the pkg, with the note of package.toml. A URL in it is a link."""
        commands = "Start, Stop and Uninstall commands" if macos.get("start-stop", True) else "Uninstall command"
        entries = f"{display} and its {commands} are in the Applications folder of your home."
        link = lambda match: f'<a href="{match[0]}">{match[0]}</a>'
        linked = lambda text: re.sub(r"https?://[^\s<]*[^\s<.,;:)]", link, html.escape(text))
        note = self.config.get("note")
        return fill("macos/conclusion.html", {"DISPLAY": html.escape(display), "ENTRIES": linked(entries),
                                              "NOTE": f"<p>{linked(note)}</p>\n" if note else ""})

    def import_certificate(self):
        """Imports the Developer ID certificates into a new keychain, if the caller passed them."""
        certificate = self.secrets.get("N0_MACOS_CERTIFICATE")
        if not certificate:
            print("No macOS certificate: the app is signed ad hoc, and the pkg is not signed.")
            return None
        keychain = str(self.work / "signing.keychain-db")
        password = base64.b64encode(os.urandom(24)).decode()
        p12 = self.work / "certificate.p12"
        security = lambda *args: subprocess.run(["security", *args], check=True)
        security("create-keychain", "-p", password, keychain)
        self.keychain = keychain
        security("set-keychain-settings", "-lut", "3600", keychain)
        security("unlock-keychain", "-p", password, keychain)
        try:
            p12.write_bytes(base64.b64decode(certificate))
            security("import", str(p12), "-k", keychain, "-P", self.secrets["N0_MACOS_CERTIFICATE_PASSWORD"],
                     "-T", "/usr/bin/codesign", "-T", "/usr/bin/productbuild")
        finally:
            p12.unlink(missing_ok=True)
        security("set-key-partition-list", "-S", "apple-tool:,apple:", "-s", "-k", password, keychain)
        security("list-keychains", "-d", "user", "-s", keychain, "login.keychain")
        return {"application": "Developer ID Application", "installer": "Developer ID Installer"}

    def sign_app(self, app, identity):
        """Signs the app with the Developer ID, or ad hoc without one."""
        if identity:
            sign = ["--options", "runtime", "--timestamp", "--sign", identity["application"]]
        else:
            sign = ["--sign", "-"]
        subprocess.run(["codesign", "--force", "--deep", *sign, str(app)], check=True)

    def notarize(self, package):
        """Notarizes the pkg and staples the ticket, if the caller passed an App Store Connect key."""
        key = self.secrets.get("N0_APPLE_API_KEY")
        if not key:
            print("No App Store Connect key: the pkg is not notarized.")
            return
        path = self.work / "AuthKey.p8"
        try:
            path.write_bytes(base64.b64decode(key))
            subprocess.run(["xcrun", "notarytool", "submit", str(package), "--key", str(path),
                            "--key-id", self.secrets["N0_APPLE_API_KEY_ID"],
                            "--issuer", self.secrets["N0_APPLE_API_ISSUER"], "--wait"], check=True)
        finally:
            path.unlink(missing_ok=True)
        subprocess.run(["xcrun", "stapler", "staple", str(package)], check=True)

    # Windows

    def windows(self, formats):
        """Signs each target's binaries, and builds its setup program if `formats` lists it."""
        windows = self.config.get("windows", {})
        built = {}
        for target in self.targets():
            self.sign_windows(target.glob("*.exe"))
            if "setup" in formats:
                built[self.setup(target, windows)] = target
        return built

    def setup(self, target, windows):
        """Builds the setup program of `target` with Inno Setup, and returns its path."""
        info = self.package_info()
        work = self.work / target.name
        work.mkdir()
        # Setup finds the installed version by the app id. Without one in package.toml,
        # it comes from the bundle identifier, and changes with it.
        app_id = windows.get("app-id") or str(
            uuid.uuid5(APP_ID_NAMESPACE, self.bundle_identifier("a setup program without [windows] app-id")))
        base = f"{self.name}-{self.version}-windows-{self.arch(target)}-setup"
        script = work / "setup.iss"
        script.write_text(self.inno_script(target, work, base, info["display_name"], app_id, windows))
        subprocess.run([self.iscc(), str(script)], check=True)
        setup = work / f"{base}.exe"
        self.sign_windows([setup])
        return self.release_name(setup, target, "exe", "setup")

    def inno_script(self, target, work, base, display, app_id, windows):
        """Returns the Inno Setup script of the installer, around the n0-daemon.iss template."""
        has_icon = "icon" in windows
        start_stop = windows.get("start-stop", True)
        # With an icon, Setup copies it next to the binary for the shortcuts and the uninstall entry.
        icon = f"{{app}}\\{self.name}.ico" if has_icon else f"{{app}}\\{self.name}.exe"
        exe = f'"{{app}}\\{self.name}.exe"'
        x64 = "x86_64" in target.name

        def shortcut(name, file, parameters="", flags="", icon_file=icon if has_icon else None):
            """Returns the [Icons] line of a Start menu entry."""
            parts = [f'Name: "{{group}}\\{iss(name)}"', f"Filename: {file}"]
            if parameters:
                parts.append(f'Parameters: "{iss(parameters)}"')
            if flags:
                parts.append(f"Flags: {flags}")
            if icon_file:
                parts.append(f'IconFilename: "{icon_file}"')
            return "; ".join(parts)

        def shortcut_icon(extra):
            """Returns the icon of an extra shortcut: the app's icon if it asks for it, or else its file's own."""
            if extra.get("icon", False):
                if not has_icon:
                    sys.exit(f"failed: shortcut {extra['name']!r} asks for the app's icon, but [windows] has no icon")
                return icon
            # A shortcut to another program keeps that program's own icon.
            return icon if has_icon and not extra["file"].endswith(".exe") else None

        def app_file(file):
            """Returns a file in the install directory, or a URL, quoted for Inno Setup."""
            return f'"{iss(file)}"' if "://" in file else f'"{{app}}\\{iss(file)}"'

        icons = [shortcut(f"Uninstall {display}", '"{uninstallexe}"')]
        # A desktop program gets a Start menu entry, and a box to open it after the install.
        program = [{"name": display, "file": f"{self.config['executable']}.exe", "icon": has_icon,
                    "description": f"Open {display}"}] if "executable" in self.config else []
        if start_stop:
            for action in ["start", "stop"]:
                name = windows.get(f"{action}-name", f"{action.title()} {display}")
                icons.append(shortcut(name, exe, subprocess.list2cmdline([*self.command, action, "--user"]),
                                      "runminimized"))
        # A run entry with a `shortcut` name is a Start menu entry too.
        extras = program + windows.get("shortcuts", []) + [{"name": entry["shortcut"], "file": entry["file"]}
                                                           for entry in windows.get("run", []) if "shortcut" in entry]
        icons += [shortcut(extra["name"], app_file(extra["file"]), icon_file=shortcut_icon(extra)) for extra in extras]
        runs = []
        for entry in program + windows.get("run", []):
            parts = [f"Filename: {app_file(entry['file'])}", f'Description: "{iss(entry["description"])}"']
            shellexec = "shellexec " if "://" in entry["file"] else ""
            unchecked = " unchecked" if entry.get("unchecked", False) else ""
            parts.append(f"Flags: {shellexec}nowait postinstall skipifsilent{unchecked}")
            runs.append("; ".join(parts))
        # n0-daemon.iss puts these into Pascal strings. A failed step of the app shows the error box.
        pascal = lambda words: subprocess.list2cmdline(words).replace("'", "''")
        after_install = "".join(f"if Done then Done := N0DaemonRun('{pascal(args)}'); "
                                for args in self.config.get("after-install", []))
        defines = {"N0Binary": f"{self.name}.exe", "N0Command": pascal(self.command),
                   "N0Display": display.replace("'", "''"), "N0AfterInstall": after_install}
        setup = [
            *(f'#define {key} "{iss(value)}"' for key, value in defines.items()),
            "",
            "[Setup]",
            f"AppId={{{{{app_id.strip('{}')}}}",
            f"AppName={iss(display, quoted=False)}",
            f"AppVersion={iss(self.version, quoted=False)}",
            f"AppPublisher={iss(windows.get('publisher', ''), quoted=False)}",
            f"AppPublisherURL={iss(self.config.get('homepage', ''), quoted=False)}",
            f"DefaultDirName={{localappdata}}\\Programs\\{iss(display, quoted=False)}",
            f"DefaultGroupName={iss(display, quoted=False)}",
            "PrivilegesRequired=lowest",
            f"ArchitecturesAllowed={'x64compatible' if x64 else 'arm64'}",
            f"ArchitecturesInstallIn64BitMode={'x64compatible' if x64 else 'arm64'}",
            "MinVersion=10.0",
            f"OutputDir={work}",
            f"OutputBaseFilename={base}",
            "Compression=lzma2",
            "SolidCompression=yes",
            "WizardStyle=modern",
            f"UninstallDisplayIcon={icon}",
            "CloseApplications=yes",
            "RestartApplications=no",
            "SetupLogging=yes",
        ]
        if has_icon:
            setup.append(f"SetupIconFile={iss(str(self.path(windows['icon'])), quoted=False)}")
        # Without an info page from package.toml, the first page says what Setup does.
        info_page = self.path(windows["info-before"]) if "info-before" in windows else work / "info.txt"
        if "info-before" not in windows:
            if start_stop:
                entries = f"The Start menu has entries to start, stop and uninstall {display}.\n"
            else:
                entries = f"The Start menu has an entry to uninstall {display}.\n"
            note = self.config.get("note")
            write(info_page, fill("windows/info.txt", {"DISPLAY": display, "ENTRIES": entries,
                                                       "NOTE": f"\n{note}\n" if note else ""}))
        setup.append(f"InfoBeforeFile={iss(str(info_page), quoted=False)}")
        files = [f'Source: "{iss(str(target))}\\*.exe"; DestDir: "{{app}}"; Flags: ignoreversion']
        if has_icon:
            files.append(f'Source: "{iss(str(self.path(windows["icon"])))}"; DestDir: "{{app}}"; '
                         f'DestName: "{self.name}.ico"; Flags: ignoreversion')
        extras = dict.fromkeys([self.path(extra) for extra in windows.get("files", [])] + self.shipped())
        files += [f'Source: "{iss(str(extra))}"; DestDir: "{{app}}"; Flags: ignoreversion' for extra in extras]
        script = [*setup, "", "[Files]", *files, "", "[Icons]", *icons, ""]
        if runs:
            script += ["[Run]", *runs, ""]
        if "extra" in windows:
            script.append(f'#include "{self.path(windows["extra"])}"')
        script.append(f'#include "{TEMPLATES / "windows" / "n0-daemon.iss"}"')
        return "\n".join(script) + "\n"

    def iscc(self):
        """Returns Inno Setup's compiler."""
        candidates = [pathlib.Path(os.environ.get(base, "")) / f"Inno Setup {version}" / "ISCC.exe"
                      for version in ["7", "6"] for base in ["ProgramFiles(x86)", "ProgramFiles"]]
        found = shutil.which("iscc") or next((str(path) for path in candidates if path.exists()), None)
        if not found:
            sys.exit("failed: Inno Setup's ISCC.exe is not installed")
        return found

    def sign_windows(self, files):
        """Signs `files` with the caller's certificate, if it passed one."""
        files = [str(path) for path in files]
        certificate = self.secrets.get("N0_WINDOWS_CERTIFICATE")
        if not certificate:
            print(f"No Windows certificate: {', '.join(pathlib.Path(f).name for f in files)} stay unsigned.")
            return
        pfx = self.work / "certificate.pfx"
        kits = pathlib.Path(os.environ.get("ProgramFiles(x86)", "")) / "Windows Kits" / "10" / "bin"
        signtool = shutil.which("signtool") or str(max(kits.glob("*/x64/signtool.exe")))
        try:
            pfx.write_bytes(base64.b64decode(certificate))
            subprocess.run([signtool, "sign", "/f", str(pfx), "/p", self.secrets["N0_WINDOWS_CERTIFICATE_PASSWORD"],
                            "/fd", "SHA256", "/tr", "http://timestamp.digicert.com", "/td", "SHA256", *files],
                           check=True)
        finally:
            pfx.unlink(missing_ok=True)

    # Smoke tests

    def smoke_linux(self, built):
        """Installs, upgrades and removes the deb on this machine, and the other packages in containers."""
        host = self.host()
        mine = lambda suffix: next((p for p in built if p.name.endswith(suffix)), None)
        run = lambda *command: subprocess.run(command, check=True)
        installed = pathlib.Path("/usr/bin") / self.name
        downloaded = self.binary(host)
        deb = mine(".deb")
        if deb:
            unit = f"{self.package_info()['name']}.service"
            run("sudo", "apt-get", "install", "--yes", str(deb))
            if self.license_files() and not pathlib.Path(f"/usr/share/doc/{self.name}/copyright").is_file():
                sys.exit("failed: the deb has no copyright file")
            self.wait_for(installed, "system", 0, "the deb starts the system service")
            self.check("install", installed)
            # Only the package's binary may enable or disable the package's unit.
            other = subprocess.run(["sudo", str(downloaded), *self.command, "install", "--system", "--yes"])
            if other.returncode == 0:
                sys.exit("failed: another binary installed over the package's unit")
            run("sudo", str(installed), *self.command, "uninstall", "--system", "--yes")
            self.wait_for(installed, "system", NOT_INSTALLED, "the package's binary disables the package's unit")
            run("sudo", str(installed), *self.command, "install", "--system", "--yes")
            self.wait_for(installed, "system", 0, "the package's binary enables the package's unit")
            run("sudo", "apt-get", "install", "--yes", "--reinstall", str(deb))
            self.wait_for(installed, "system", 0, "an upgrade keeps the service running")
            self.check("upgrade", installed)
            run("sudo", "systemctl", "disable", "--now", unit)
            run("sudo", "apt-get", "install", "--yes", "--reinstall", str(deb))
            self.wait_for(installed, "system", NOT_INSTALLED, "an upgrade leaves a disabled service off")
            if subprocess.run(["systemctl", "is-enabled", "--quiet", unit]).returncode == 0:
                sys.exit("failed: an upgrade enabled a disabled service")
            self.user_manager()
            run(str(installed), *self.command, "install", "--user", "--yes")
            self.wait_for(installed, "user", 0, "the package's user unit starts")
            run(str(installed), *self.command, "uninstall", "--user", "--yes")
            self.wait_for(installed, "user", NOT_INSTALLED, "the package's user unit stops")
            run("sudo", "apt-get", "purge", "--yes", self.name)
            for scope in ["system", "user"]:
                self.wait_for(downloaded, scope, NOT_INSTALLED, f"a purge removes the {scope} unit")
            self.check("uninstall", installed)
        images = {".deb": ("debian:stable-slim", "dpkg -i", "dpkg --purge"),
                  ".rpm": ("fedora:latest", "dnf install -y", "dnf remove -y"),
                  ".pkg.tar.zst": ("archlinux:latest", "pacman -U --noconfirm", "pacman -R --noconfirm")}
        for suffix, (image, install, remove) in images.items():
            package = mine(suffix)
            if package and suffix == ".pkg.tar.zst" and not host.name.startswith("x86_64-"):
                print(f"skipped: {image} exists only for x86_64, so {package.name} is not tested")
            elif package:
                script = f"{install} /packages/{package.name} && {remove} {self.name}"
                run("docker", "run", "--rm", "-v", f"{package.parent}:/packages:ro", image, "sh", "-ec", script)
                print(f"ok: {package.name} installs and uninstalls in {image}")

    def smoke_archive(self, archive, target):
        """Unpacks the archive, and checks its files and binaries.

        Binaries of a musl target must be static. On Linux in CI, the check also installs,
        upgrades and uninstalls the service from the archive, in each scope the app has.
        """
        unpacked = pathlib.Path(tempfile.mkdtemp(dir=self.work))
        if archive.suffix == ".zip":
            with zipfile.ZipFile(archive) as opened:
                opened.extractall(unpacked)
        else:
            with tarfile.open(archive) as opened:
                opened.extractall(unpacked, filter="data")
        root = next(unpacked.iterdir())
        for member in self.archive_members(target):
            if not (root / member.name).exists():
                sys.exit(f"failed: {archive.name} has no {member.name}")
        binaries = [root / path.name for path in target.iterdir() if (root / path.name).is_file()]
        for binary in binaries if "-musl" in target.name else []:
            linkage = subprocess.run(["file", "-b", str(binary)], capture_output=True, text=True, check=True).stdout
            if "dynamically linked" in linkage or "interpreter" in linkage:
                sys.exit(f"failed: {binary.name} in {archive.name} is not static: {linkage}")
        unpacked_binary = root / self.binary(target).name
        if not unpacked_binary.exists():
            print(f"ok: {archive.name} holds its files")
            return
        subprocess.run([str(unpacked_binary), *self.command, "--help"], check=True, stdout=subprocess.DEVNULL)
        print(f"ok: {archive.name} holds its files, and its binary runs")
        if self.system != "linux" or os.environ.get("CI") != "true":
            return
        run = lambda *command: subprocess.run(command, check=True)
        # The Ubuntu runner lets every user change /opt and /usr/local/bin, so n0-daemon
        # refuses a system service there. A system service needs a directory only root can change.
        run("sudo", "chmod", "755", "/opt")
        # An app that runs only as a user service refuses a system definition.
        scopes = [scope for scope in ["system", "user"] if subprocess.run(
            [str(unpacked_binary), *self.command, "definition", f"--{scope}"], capture_output=True).returncode == 0]
        if not scopes:
            sys.exit(f"failed: the binary in {archive.name} prints no definition")
        for scope in scopes:
            sudo = ["sudo"] if scope == "system" else []
            if scope == "user":
                self.user_manager()
            for phase in ["install", "upgrade"]:
                run(*sudo, str(unpacked_binary), *self.command, "install", f"--{scope}", "--yes")
                self.wait_for(unpacked_binary, scope, 0, f"the {phase} from the archive runs the {scope} service")
                installed = self.installed_binary(unpacked_binary, scope)
                self.check(phase, installed, "archive", scope)
            run(*sudo, str(installed), *self.command, "uninstall", f"--{scope}", "--yes")
            self.wait_for(unpacked_binary, scope, NOT_INSTALLED, f"the uninstall removes the {scope} service")
            self.check("uninstall", installed, "archive", scope)

    def installed_binary(self, binary, scope):
        """Returns the binary of the installed service, as `status` shows it."""
        status = subprocess.run([str(binary), *self.command, "status", f"--{scope}"], capture_output=True,
                                text=True).stdout
        line = next((line for line in status.splitlines() if line.strip().startswith("Binary:")), None)
        if line is None:
            sys.exit(f"failed: status shows no binary:\n{status}")
        return pathlib.Path(line.split(":", 1)[1].strip())

    def user_manager(self):
        """Starts the runner's systemd user manager. It needs a login session or lingering."""
        runtime = pathlib.Path(f"/run/user/{os.getuid()}")
        os.environ["XDG_RUNTIME_DIR"] = str(runtime)
        subprocess.run(["sudo", "loginctl", "enable-linger", str(os.getuid())], check=True)
        for _ in range(60):
            if (runtime / "bus").exists():
                return
            time.sleep(1)
        sys.exit("failed: the systemd user manager did not start")

    def smoke_macos(self, built):
        """Installs, upgrades and removes each pkg for this user, with the Stop and Start commands."""
        display = self.package_info()["display_name"]
        applications = pathlib.Path.home() / "Applications"
        installed = pathlib.Path.home() / self.macos_binary()
        downloaded = self.binary(self.host())
        for package in (path for path in built if path.suffix == ".pkg"):
            install = ["installer", "-pkg", str(package), "-target", "CurrentUserHomeDirectory"]
            subprocess.run(install, check=True)
            self.wait_for(installed, "user", 0, "the pkg starts the user service")
            if installed.stat().st_uid != os.getuid():
                sys.exit("failed: the app does not belong to the user who installed it")
            self.check("install", installed)
            subprocess.run(install, check=True)
            self.wait_for(installed, "user", 0, "an upgrade keeps the service running")
            self.check("upgrade", installed)
            if self.config.get("macos", {}).get("start-stop", True):
                subprocess.run(["/bin/sh", str(applications / f"Stop {display}.command")], check=True)
                self.wait_for(downloaded, "user", NOT_INSTALLED, "Stop removes the service")
                # The app's check can test what starts the service again, such as opening the app.
                self.check("stop", installed)
                subprocess.run(["/bin/sh", str(applications / f"Start {display}.command")], check=True)
                self.wait_for(installed, "user", 0, "Start installs the service again")
            subprocess.run([str(applications / f"Uninstall {display}.command"), "--yes"], check=True)
            self.wait_for(downloaded, "user", NOT_INSTALLED, "the uninstaller removes the service")
            if installed.exists():
                sys.exit("failed: the uninstaller left the app")
            self.check("uninstall", installed)

    def smoke_windows(self, built):
        """Installs, upgrades and removes each setup program for this user."""
        display = self.package_info()["display_name"]
        app = pathlib.Path(os.environ["LOCALAPPDATA"]) / "Programs" / display
        installed = app / f"{self.name}.exe"
        downloaded = self.binary(self.host())
        quiet = ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"]
        for setup in (path for path in built if path.suffix == ".exe"):
            subprocess.run([str(setup), *quiet], check=True)
            self.wait_for(installed, "user", 0, "the installer starts the user service")
            import winreg
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Run") as key:
                startup, _ = winreg.QueryValueEx(key, display)
            # The entry quotes the binary only if its path has a space.
            program = startup[1:].split('"')[0] if startup.startswith('"') else startup.split(" ")[0]
            if program.lower() != str(installed).lower():
                sys.exit(f"failed: the startup entry runs {startup}, not the installed binary")
            print("ok: the startup entry runs the installed binary")
            self.check("install", installed)
            subprocess.run([str(setup), *quiet], check=True)
            self.wait_for(installed, "user", 0, "an upgrade keeps the service running")
            self.check("upgrade", installed)
            subprocess.run([str(app / "unins000.exe"), *quiet], check=True)
            self.wait_for(downloaded, "user", NOT_INSTALLED, "the uninstaller removes the service")
            self.check("uninstall", installed)

    def print_logs(self, host):
        """Prints the end of the service's log in each scope, to show why the smoke test failed."""
        binary = self.binary(host)
        for scope in ["system", "user"]:
            sudo = ["sudo", "-n"] if self.system == "linux" and scope == "system" else []
            print(f"::group::the {scope} service's log")
            try:
                subprocess.run([*sudo, str(binary), *self.command, "logs", f"--{scope}", "--lines", "200"], timeout=60)
            except subprocess.TimeoutExpired:
                print("logs did not finish in a minute")
            print("::endgroup::")

    def wait_for(self, binary, scope, code, what):
        """Waits up to a minute for `status` to exit with `code`."""
        command = [str(binary), *self.command, "status", f"--{scope}"]
        for _ in range(60):
            if subprocess.run(command, stdout=subprocess.DEVNULL).returncode == code:
                print(f"ok: {what}")
                return
            time.sleep(1)
        subprocess.run(command)
        sys.exit(f"failed: {what}")

    def check(self, phase, binary, kind="package", scope=None):
        """Runs the app's own check from package.toml after `phase`: install, upgrade or uninstall.

        `kind` is package, or archive for an install from the archive. The scope of a package
        is system on Linux, and user elsewhere.
        """
        command = self.config.get("smoke", {}).get("check")
        if command:
            scope = scope or ("system" if self.system == "linux" else "user")
            env = {**os.environ, "N0_PACKAGE_PHASE": phase, "N0_PACKAGE_BINARY": str(binary), "N0_PACKAGE_KIND": kind,
                   "N0_PACKAGE_SCOPE": scope}
            subprocess.run(command, shell=True, check=True, env=env, cwd=self.root)


# package.toml and Cargo.toml

def cargo_package():
    """Returns the package fields of Cargo.toml in the working directory, with the workspace's first."""
    path = pathlib.Path("Cargo.toml")
    manifest = tomllib.loads(path.read_text()) if path.is_file() else {}
    fields = dict(manifest.get("workspace", {}).get("package", {}))
    # A field such as `license.workspace = true` takes the workspace's value.
    fields |= {key: value for key, value in manifest.get("package", {}).items() if not isinstance(value, dict)}
    return fields


def with_defaults(config, root):
    """Returns package.toml with its defaults.

    The homepage, the license and the license files come from Cargo.toml and its directory.
    smoke.py, release-notes.md, macos/AppIcon.icns and windows/<name>.ico next to package.toml
    are the check, the notes and the icons.
    """
    cargo = cargo_package()
    for key, value in [("homepage", cargo.get("homepage") or cargo.get("repository")),
                       ("license", cargo.get("license"))]:
        if value and key not in config:
            config[key] = value
    if "license-files" not in config:
        config["license-files"] = [str(path.resolve()) for path in sorted(pathlib.Path().glob("LICENSE*"))
                                   if path.is_file()]
    release = config.setdefault("release", {})
    release.setdefault("file-name", {"default": "{name}-{version}-{system}-{arch}.{ext}",
                                     "setup": "{name}-{version}-{system}-{arch}-setup.{ext}"})
    release.setdefault("arches", {"x86_64": "x64", "aarch64": "arm64"})
    if (root / "smoke.py").is_file():
        config.setdefault("smoke", {}).setdefault("check", "python smoke.py")
    for system, icon in [("macos", "macos/AppIcon.icns"), ("windows", f"windows/{config['name']}.ico")]:
        if (root / icon).is_file():
            config.setdefault(system, {}).setdefault("icon", icon)
    return config


def cargo_version():
    """Returns the version in Cargo.toml in the working directory.

    On a tag build, the tag must end in the version, such as v1.2.0 for 1.2.0.
    """
    version = cargo_package().get("version")
    if not isinstance(version, str):
        sys.exit("failed: no version in Cargo.toml in the working directory, so the packages need the version input")
    tag = os.environ.get("GITHUB_REF_NAME", "")
    if os.environ.get("GITHUB_REF_TYPE") == "tag" and not re.fullmatch(rf"(.*[^0-9.])?{re.escape(version)}", tag):
        sys.exit(f"failed: the tag {tag} is not for version {version} in Cargo.toml")
    return version


def n0_daemon_version():
    """Returns the version of the n0-daemon crate next to this script."""
    return tomllib.loads(N0_DAEMON_MANIFEST.read_text())["package"]["version"]


def is_compatible(theirs, ours):
    """Returns whether a binary of n0-daemon `theirs` has every command and key of n0-daemon `ours`.

    A 0.x release matches the releases of its minor version. A later release matches the
    releases of its major version, from `ours` on.
    """
    theirs, ours = ([int(part) for part in re.findall(r"\d+", version)[:3]] for version in (theirs, ours))
    if ours[0] == 0:
        return theirs[:2] == ours[:2]
    return theirs[:1] == ours[:1] and theirs >= ours


# Templates and text

def fill(name, values):
    """Returns the template `name`, with each placeholder replaced by its value in `values`.

    A placeholder alone on its line takes whole lines, and an empty value leaves no line.
    """
    text = (TEMPLATES / name).read_text()
    return re.sub(r"^@([A-Z_]+)@\n|@([A-Z_]+)@", lambda match: values[match[1] or match[2]], text, flags=re.M)


def write(path, text, executable=False):
    """Writes `text` to `path` and its parent directories, as a program if `executable`."""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    if executable:
        path.chmod(0o755)


def purged_dirs(unit):
    """Returns the data and cache directories of a system unit, with the ones of its temporary user.

    systemd keeps a temporary user's /var/lib/<name> in /var/lib/private/<name>.
    """
    dirs = [pathlib.PurePosixPath("/var", base, name) for key, base in [("State", "lib"), ("Cache", "cache")]
            for name in re.findall(rf"^{key}Directory=(.+)$", unit, flags=re.M)]
    if re.search(r"^DynamicUser=yes$", unit, flags=re.M):
        dirs += [path.parent / "private" / path.name for path in dirs]
    return [str(path) for path in dirs]


def sh_quoted(text):
    """Returns `text` for the inside of a single-quoted sh word."""
    return text.replace("'", "'\\''")


def iss(value, quoted=True):
    """Returns `value` for Inno Setup, with each " doubled in a quoted parameter.

    Inno Setup reads { as the start of a constant, so a value with one fails the build.
    """
    if "{" in value or "\n" in value:
        sys.exit(f"failed: Inno Setup cannot take {value!r}: it holds a {{ or a line break")
    return value.replace('"', '""') if quoted else value


def walk(path):
    """Yields `path` and the files and directories under it, sorted, without following links."""
    yield path
    if path.is_dir() and not path.is_symlink():
        for child in sorted(path.iterdir()):
            yield from walk(child)


if __name__ == "__main__":
    main()
