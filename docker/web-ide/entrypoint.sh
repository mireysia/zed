#!/bin/sh
# Starts as root only to open the hash of the access token, which the workspace user must not
# be able to read, then runs everything as that user: seeds the workspace volume with the demo
# project on first start, and serves it. The server reads the hash on stdin.
set -eu

user=dev
token_hash=/run/zed-web/token.sha256

if [ "$(id -u)" = 0 ]; then
    home=$(getent passwd "$user" | cut -d: -f6)
    # setpriv keeps the environment: HOME, USER and LOGNAME would otherwise still be root's.
    exec env HOME="$home" USER="$user" LOGNAME="$user" \
        setpriv --reuid="$user" --regid="$user" --init-groups --no-new-privs \
        "$0" "$@" < "$token_hash"
fi

workspace="${ZED_WEB_WORKSPACE:-/workspace/repo}"
if [ -z "$(ls -A "$workspace" 2>/dev/null)" ]; then
    mkdir -p "$workspace"
    cp -R /opt/demo-repo/. "$workspace"
    cd "$workspace"
    git init --quiet
    git add --all
    git -c user.name=dev -c user.email=dev@localhost commit --quiet --message "Demo project"
fi </dev/null

exec /opt/zed-web/zed-web-server serve "$@"
