#!/bin/sh
# Starts as root only to open the hash of the access token, which the workspace user must not
# be able to read, then runs everything as that user: seeds the workspace volume with the demo
# project on first start, and serves it. The server reads the hash on stdin.
set -eu

user=dev
token_hash=/run/zed-web/token.sha256
# The hash the server was given, which `./dev.sh up` compares with the current one.
serving_hash=/run/zed-web/serving.sha256

if [ "$(id -u)" = 0 ]; then
    cp "$token_hash" "$serving_hash"
    home=$(getent passwd "$user" | cut -d: -f6)
    # setpriv keeps the environment: HOME, USER and LOGNAME would otherwise still be root's.
    exec env HOME="$home" USER="$user" LOGNAME="$user" \
        setpriv --reuid="$user" --regid="$user" --init-groups --no-new-privs \
        "$0" "$@" < "$serving_hash"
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

# No project server outlives the container, but their pid files stay in the home volume. A new
# container reuses the same pids, and a proxy would kill whatever process now holds one.
rm -f "$HOME"/.local/share/zed/server_state/*/server.pid

exec /opt/zed-web/zed-web-server serve "$@"
