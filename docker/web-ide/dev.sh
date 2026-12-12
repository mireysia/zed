#!/usr/bin/env bash
# Drives the Zed web IDE test bench. Run `./dev.sh help` for the commands.
set -euo pipefail

cd "$(dirname "$0")"
compose=(docker compose)
port=4433

ensure_token() {
    if [[ ! -s zed-token ]]; then
        # od stops reading by itself: `tr < /dev/urandom | head` dies of SIGPIPE under pipefail.
        od -An -N24 -tx1 /dev/urandom | tr -d ' \n' > zed-token
        echo "Created an access token in docker/web-ide/zed-token"
    fi
}

certificate_hash() {
    curl -fsS "http://localhost:${port}/zed/dev-info" \
        | sed -n 's/.*"certificate_hash":"\([0-9a-f]*\)".*/\1/p'
}

info() {
    local hash
    hash=$(certificate_hash)
    cat <<INFO

Workspace served on UDP and TCP ${port}.
  Token:            $(cat zed-token)
  Certificate hash: ${hash}
  Browser check:    http://localhost:${port}/
  Health:           http://localhost:8080/healthz

Zed desktop (built from this branch):
  ZED_WEB_TOKEN=\$(cat docker/web-ide/zed-token) cargo run -- 'zed-web://localhost:${port}/workspace/repo?cert=${hash}'
INFO
}

netem() {
    "${compose[@]}" --profile tools up -d netem >/dev/null
    "${compose[@]}" --profile tools exec -T netem sh -c "$1"
}

case "${1:-help}" in
    up)
        ensure_token
        "${compose[@]}" up -d --build --wait ws-demo
        info
        ;;
    info) info ;;
    logs) "${compose[@]}" logs -f ws-demo ;;
    probe) "${compose[@]}" run --rm wt-client probe ;;
    handshake) "${compose[@]}" run --rm wt-client handshake ;;
    test) "${compose[@]}" --profile tools run --rm --build tests ;;
    cut)
        seconds="${2:-10}"
        echo "Dropping every packet of ws-demo for ${seconds} s"
        netem "tc qdisc replace dev eth0 root netem loss 100% && sleep ${seconds}; tc qdisc del dev eth0 root"
        echo "Network restored"
        ;;
    degrade)
        # netem on the root qdisc only shapes what ws-demo sends, so the whole delay is one way.
        echo "ws-demo: 5% loss and 300 ms of delay on what it sends (300 ms RTT)"
        netem "tc qdisc replace dev eth0 root netem loss 5% delay 300ms"
        ;;
    restore)
        netem "tc qdisc del dev eth0 root" || true
        ;;
    down) "${compose[@]}" --profile tools down ;;
    reset) "${compose[@]}" --profile tools down --volumes ;;
    *)
        cat <<HELP
Usage: ./dev.sh <command>

  up          build and start the demo workspace, then print how to connect
  info        print the token, certificate hash and connection commands
  logs        follow the server logs
  probe       WebTransport round trips, without starting a project server
  handshake   open a project session and scan the workspace
  test        run the server integration tests on Linux
  cut [s]     drop every packet of the workspace for s seconds (default 10)
  degrade     5% loss and 300 ms of RTT until restore
  restore     remove the network degradation
  down        stop everything
  reset       stop everything and delete the volumes
HELP
        ;;
esac
