#!/bin/sh
# n0-daemon wrote this file for the package.
# A Debian purge also removes the service's data.
# A failure here must not fail the package manager.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || :
fi
if [ "${1:-}" = purge ]; then
    rm -rf @PURGE@ || :
fi
exit 0
