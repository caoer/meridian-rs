#!/bin/sh
# A git whose object walks (`rev-list --objects`) are logged, one line each, to
# git-walks.log in the repository the handle points at ("$2": every `Repo` call
# is `git -C <root> …`). While stop-walks exists there, the fourth walk and
# every later one fails. Checked in for the reason git-shim.sh gives.
case "$*" in *--objects*) ;; *) exec git "$@" ;; esac
echo walk >> "$2/git-walks.log"
[ -e "$2/stop-walks" ] && [ "$(wc -l < "$2/git-walks.log")" -ge 4 ] && exit 1
exec git "$@"
