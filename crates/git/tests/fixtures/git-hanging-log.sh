#!/bin/sh
# A git whose `log` never answers. Checked in for the reason git-shim.sh gives.
case "$3" in log) exec sleep 600 ;; esac
exec git "$@"
