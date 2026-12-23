#!/bin/sh
# n0-daemon wrote this file for the package.
# A removal stops and disables the service. An upgrade keeps it: dpkg passes
# upgrade, and rpm the number of versions left.
# A failure here must not fail the package manager.
if [ -d /run/systemd/system ]; then
    case "${1:-}" in
        upgrade|failed-upgrade|[1-9]) ;;
        *) systemctl disable --now @UNIT@ || : ;;
    esac
fi
exit 0
