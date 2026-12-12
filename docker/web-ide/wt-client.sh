#!/bin/sh
# Runs `zed-web-server debug-client` against the workspace service, learning the hash of its
# self-signed certificate from the development info route.
set -eu

http_url="${ZED_WEB_HTTP_URL:-http://ws-demo:4433}"
ZED_WEB_CERT_HASH=$(curl -fsS "$http_url/zed/dev-info" \
    | sed -n 's/.*"certificate_hash":"\([0-9a-f]*\)".*/\1/p')
ZED_WEB_TOKEN=$(cat /run/secrets/zed-token)
export ZED_WEB_CERT_HASH ZED_WEB_TOKEN

exec /opt/zed-web/zed-web-server debug-client "$@"
