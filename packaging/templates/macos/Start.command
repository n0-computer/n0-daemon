#!/bin/sh
set -eu
# n0-daemon wrote this file for the package.
bin="$HOME"/'@BINARY@'
"$bin" @COMMAND@ install --user --yes --in-place
