#!/bin/sh
# n0-daemon wrote this file for the package.
# A fresh install follows the distribution's presets. An upgrade restarts a running service.
# A failure here must not fail the package manager.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || :
    if [ "${1:-}" = 1 ]; then
        systemctl preset @UNIT@ || :
    else
        systemctl try-restart @UNIT@ || :
    fi
fi
exit 0
