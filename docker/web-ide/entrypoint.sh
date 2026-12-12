#!/bin/sh
# Seeds the workspace volume with the demo project on first start, then serves it.
set -eu

workspace="${ZED_WEB_WORKSPACE:-/workspace/repo}"
if [ -z "$(ls -A "$workspace" 2>/dev/null)" ]; then
    mkdir -p "$workspace"
    cp -R /opt/demo-repo/. "$workspace"
    cd "$workspace"
    git init --quiet
    git add --all
    git -c user.name=dev -c user.email=dev@localhost commit --quiet --message "Demo project"
fi

exec /opt/zed-web/zed-web-server serve "$@"
