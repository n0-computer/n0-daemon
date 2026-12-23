#!/bin/sh
# n0-daemon wrote this file for the package.
# A fresh install enables and starts the service. An upgrade restarts it only if it runs.
# A failure here must not fail the package manager.
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || :
    if [ "${1:-}" = configure ] && [ -z "${2:-}" ]; then
        systemctl enable --now @UNIT@ || :
    else
        systemctl try-restart @UNIT@ || :
    fi
fi
exit 0
