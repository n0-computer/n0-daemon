#!/bin/sh
set -eu
# n0-daemon wrote this file for the package.
if [ "$(id -u)" -eq 0 ]; then
    echo 'Uninstall @DISPLAY@ as your own user, without sudo.' >&2
    exit 1
fi
if [ "${1:-}" != --yes ]; then
    printf '%s' 'Remove @DISPLAY@ and its service? Your data stays. [y/N] '
    read -r answer
    case "$answer" in y|Y|yes|YES) ;; *) exit 0 ;; esac
fi
bin="$HOME"/'@BINARY@'
if [ -x "$bin" ]; then
    "$bin" @COMMAND@ uninstall --user --yes --if-installed || echo 'Warning: @DISPLAY@ cannot remove its service.' >&2
fi
/bin/rm -rf "$HOME"/'Applications/@DISPLAY@.app' "$HOME"/'Applications/Start @DISPLAY@.command' \
    "$HOME"/'Applications/Stop @DISPLAY@.command' "$HOME"/'Applications/Uninstall @DISPLAY@.command'
