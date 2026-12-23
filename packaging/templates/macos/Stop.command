#!/bin/sh
set -eu
# n0-daemon wrote this file for the package.
# A stopped service stays off at the next login too.
bin="$HOME"/'@BINARY@'
"$bin" @COMMAND@ uninstall --user --yes --if-installed
