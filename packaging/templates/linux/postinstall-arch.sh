#!/bin/sh
# n0-daemon wrote this file for the package.
# Like other Arch Linux packages, an install enables nothing.
# A failure here must not fail the package manager.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || :
    echo 'To start the service now and at boot, run: systemctl enable --now @UNIT@'
fi
exit 0
