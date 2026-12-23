#!/bin/sh
# n0-daemon wrote this file for the package.
# An upgrade restarts a running service.
# A failure here must not fail the package manager.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || :
    systemctl try-restart @UNIT@ || :
fi
exit 0
