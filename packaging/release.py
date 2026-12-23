"""Writes the release notes of an n0-daemon app, and publishes its files as a GitHub release.

The notes start with a download section, with one line for each kind of file.
The app's [release] notes file follows. A new release then also gets GitHub's
generated notes. They start at the last release with the same tag prefix, such
as cli-v in cli-v1.2.0.
"""

import argparse
import hashlib
import json
import os
import pathlib
import re
import subprocess
import sys
import tomllib

# The lines of the download section, each with the endings of its files.
KINDS = [
    ("macOS", (".pkg",)),
    ("Windows", (".exe", ".msi")),
    ("Linux", (".deb", ".rpm", ".pkg.tar.zst")),
    ("Synology NAS", (".spk",)),
    ("Archives", (".tar.gz", ".zip")),
]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, type=pathlib.Path, help="the app's package.toml")
    parser.add_argument("--directory", required=True, type=pathlib.Path, help="the release's files")
    parser.add_argument("--tag", required=True)
    parser.add_argument("--notes", required=True, type=pathlib.Path, help="the file to write the notes to")
    parser.add_argument("--checksums", action="store_true", help="write a SHA256SUMS file for the files first")
    parser.add_argument("--publish", action="store_true", help="create the release, or add the files to it")
    args = parser.parse_args()
    config = tomllib.loads(args.config.read_text())
    files = sorted(path for path in args.directory.iterdir() if path.is_file())
    if not files:
        sys.exit(f"failed: {args.directory} has no files to release")
    if args.checksums:
        files = [path for path in files if path.name != "SHA256SUMS"]
        sums = args.directory / "SHA256SUMS"
        sums.write_text("".join(f"{digest(path)}  {path.name}\n" for path in files))
        files.append(sums)
    repo = os.environ["GH_REPO"]
    base = f"{os.environ.get('GITHUB_SERVER_URL', 'https://github.com')}/{repo}/releases/download/{args.tag}"
    notes = downloads(base, [path.name for path in files])
    # The installers install for the user, as the conclusion page and the Windows info page say.
    if any(path.suffix == ".pkg" or path.name.endswith("-setup.exe") for path in files):
        notes += ("\nThe macOS and Windows installers install for your account, with no administrator rights. "
                  "The app starts at login, and Uninstall keeps your data.\n")
    if config.get("note"):
        notes += f"\n{config['note']}\n"
    # The notes file defaults to release-notes.md next to package.toml, if it is there.
    named = config.get("release", {}).get("notes")
    extra = args.config.parent / (named or "release-notes.md")
    if named or extra.is_file():
        notes += "\n" + extra.read_text()
    args.notes.write_text(notes)
    print(notes)
    if args.publish:
        publish(args.tag, files, args.notes)


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def downloads(base, names):
    """Returns the download section, with a link to each file."""
    link = lambda name: f"[{name}]({base}/{name})"
    lines = ["## Download", ""]
    left = [name for name in names if name != "SHA256SUMS"]
    for label, endings in KINDS:
        mine = [name for name in left if name.endswith(endings)]
        left = [name for name in left if name not in mine]
        if mine:
            lines.append(f"- **{label}**: " + ", ".join(map(link, mine)))
    if left:
        lines.append("- **Other files**: " + ", ".join(map(link, left)))
    if "SHA256SUMS" in names:
        lines.append(f"- Checksums: {link('SHA256SUMS')}")
    return "\n".join(lines) + "\n"


def publish(tag, files, notes):
    """Adds the files to the release of `tag`, or creates it."""
    gh = lambda *args, **kwargs: subprocess.run(["gh", *args], check=True, **kwargs)
    if subprocess.run(["gh", "release", "view", tag], capture_output=True).returncode == 0:
        gh("release", "upload", tag, *map(str, files), "--clobber")
        return
    # The notes start at the last release of the same series, not at the newest tag.
    prefix = re.match(r"\D*", tag).group()
    releases = json.loads(gh("release", "list", "--limit", "100", "--json", "tagName",
                             capture_output=True, text=True).stdout)
    previous = next((release["tagName"] for release in releases
                     if release["tagName"] != tag and re.match(r"\D*", release["tagName"]).group() == prefix), None)
    start = ["--notes-start-tag", previous] if previous else []
    gh("release", "create", tag, *map(str, files), "--verify-tag", "--title", tag, "--notes-file", str(notes),
       "--generate-notes", *start)


if __name__ == "__main__":
    main()
