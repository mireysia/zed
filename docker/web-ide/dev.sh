#!/usr/bin/env bash
# Drives the Zed web IDE test bench. Run `./dev.sh help` for the commands.
set -euo pipefail

cd "$(dirname "$0")"
port=4433

# The web client that the running ws-demo serves, if it was started from this checkout.
running_bundle() {
    local container working_dir
    container=$(docker compose -f compose.yml ps -q ws-demo 2>/dev/null) || return 0
    [[ -n "$container" ]] || return 0
    working_dir=$(docker inspect --format \
        '{{index .Config.Labels "com.docker.compose.project.working_dir"}}' "$container" \
        2>/dev/null) || return 0
    [[ "$working_dir" == "$PWD" ]] || return 0
    docker inspect --format \
        '{{range .Mounts}}{{if eq .Destination "/opt/zed-web/www"}}{{.Source}}{{end}}{{end}}' \
        "$container" 2>/dev/null || true
}

# ws-demo serves the web client when it is built (see compose.web.yml), its diagnostic page
# otherwise. Every command must use the same files: one without the bundle would recreate ws-demo
# without it, even `degrade`, whose netem shares the network of ws-demo. So the bundle is
# ZED_WEB_BUNDLE when set, else the one the running ws-demo of this checkout serves, so that
# ZED_WEB_BUNDLE only has to be given to the command that starts it, else
# target/web/release at the root of the repository.
bundle=${ZED_WEB_BUNDLE:-$(running_bundle)}
bundle=${bundle:-../../target/web/release}
compose=(docker compose -f compose.yml)
if [[ -f "$bundle/index.html" ]]; then
    ZED_WEB_BUNDLE=$(cd "$bundle" && pwd)
    export ZED_WEB_BUNDLE
    compose+=(-f compose.web.yml)
fi

ensure_token() {
    if [[ ! -s zed-token ]]; then
        # od stops reading by itself: `tr < /dev/urandom | head` dies of SIGPIPE under pipefail.
        od -An -N24 -tx1 /dev/urandom | tr -d ' \n' > zed-token
        echo "Created an access token in docker/web-ide/zed-token"
    fi
    # The workspace only receives the hash of the token: the token stays on this machine.
    local sha256=(sha256sum)
    command -v sha256sum >/dev/null || sha256=(shasum -a 256)
    printf 'sha256:%s\n' "$(tr -d ' \n' < zed-token | "${sha256[@]}" | cut -d' ' -f1)" \
        > zed-token.sha256
}

# Runs the checks of E7b against the running workspace. Prints one line per check and fails if
# one of them does.
gates() {
    local failures=0 token origin="http://localhost:${port}"
    token=$(cat zed-token)
    pass() { echo "  ok    $1"; }
    fail() { echo "  FAIL  $1"; failures=$((failures + 1)); }
    status_of() { curl -s -o /dev/null -w '%{http_code}' -X POST "$@" "${origin}/zed/ticket"; }
    expect_status() {
        local expected=$1 description=$2 status
        shift 2
        status=$(status_of "$@")
        [[ "$status" == "$expected" ]] && pass "$description: $status" \
            || fail "$description: $status instead of $expected"
    }
    refused() {
        local description=$1 output
        shift
        if output=$("${compose[@]}" run --rm -T wt-client "$@" probe 2>&1); then
            fail "$description: accepted"
        else
            pass "$description: $(grep -m1 -E 'Error|error|refused|not allow' <<<"$output" | cut -c1-110)"
        fi
    }

    echo "Origin on POST /zed/ticket"
    expect_status 403 "evil origin" -H 'Origin: https://evil.example' -H "Authorization: Bearer ${token}"
    expect_status 403 "no origin" -H "Authorization: Bearer ${token}"
    expect_status 401 "allowed origin, wrong token" -H "Origin: ${origin}" -H 'Authorization: Bearer wrong'
    expect_status 200 "allowed origin, right token" -H "Origin: ${origin}" -H "Authorization: Bearer ${token}"

    echo "Origin on the WebTransport session (wt-client)"
    refused "ticket for an evil origin" --origin https://evil.example
    refused "session from an evil origin" --session-origin https://evil.example
    refused "session without origin" --session-origin none
    refused "session from another allowed origin" --session-origin "${origin}"
    if "${compose[@]}" run --rm -T wt-client probe --count 1 >/dev/null 2>&1; then
        pass "session from the origin of its ticket"
    else
        fail "session from the origin of its ticket"
    fi

    echo "Token as seen by dev"
    if "${compose[@]}" exec -T -u dev ws-demo cat /run/zed-web/token.sha256 >/dev/null 2>&1; then
        fail "dev can read /run/zed-web/token.sha256"
    else
        pass "dev cannot read /run/zed-web/token.sha256"
    fi
    if "${compose[@]}" exec -T -u dev ws-demo sh -c \
        'grep -rlsF "$1" /run /etc /tmp /opt /proc/[0-9]*/environ /proc/[0-9]*/cmdline' \
        sh "$token" >/dev/null; then
        fail "the token is readable by dev"
    else
        pass "the token appears in no file, environment or command line readable by dev"
    fi

    echo "Environment of the proxies and project servers"
    "${compose[@]}" run --rm -T wt-client handshake >/dev/null 2>&1 || fail "handshake"
    # shellcheck disable=SC2016
    if "${compose[@]}" exec -T -u dev ws-demo sh -c '
        found=0
        for dir in /proc/[0-9]*; do
            command=$(tr "\0" " " < "$dir/cmdline" 2>/dev/null) || continue
            case "$command" in
                *zed-web-server\ proxy*|*zed-web-server\ run*) ;;
                *) continue ;;
            esac
            found=1
            names=$(tr "\0" "\n" < "$dir/environ" | cut -d= -f1 | tr "\n" " ")
            case " $names" in
                *" ZED_WEB_"*) echo "  FAIL  ${dir#/proc/} ${command%% --*}: $names"; exit 1 ;;
            esac
            echo "  ok    ${dir#/proc/} ${command%% --*}: $names"
        done
        [ "$found" = 1 ]'; then
        :
    else
        fail "a proxy or project server has ZED_WEB_* variables, or none is running"
    fi

    echo "Announced shell"
    local shell
    shell=$(curl -s -X POST -H "Origin: ${origin}" -H "Authorization: Bearer ${token}" \
        "${origin}/zed/ticket" | sed -n 's/.*"shell":"\([^"]*\)".*/\1/p')
    [[ "$shell" == /bin/bash ]] && pass "shell: $shell" || fail "shell: ${shell:-none}"

    if ((failures)); then
        echo "${failures} check(s) failed"
        return 1
    fi
    echo "All checks passed"
}

certificate_hash() {
    curl -fsS "http://localhost:${port}/zed/dev-info" \
        | sed -n 's/.*"certificate_hash":"\([0-9a-f]*\)".*/\1/p'
}

info() {
    local hash page
    hash=$(certificate_hash)
    if [[ -n "${ZED_WEB_BUNDLE:-}" ]]; then
        page="web client from ${ZED_WEB_BUNDLE}"
    else
        page="diagnostic page (script/build-web --release serves the web client)"
    fi
    cat <<INFO

Workspace served on UDP and TCP ${port}.
  Token:            $(cat zed-token)
  Certificate hash: ${hash}
  Browser:          http://localhost:${port}/, ${page}
  Health:           http://localhost:8080/healthz

Zed desktop (built from this branch):
  ZED_WEB_TOKEN=\$(cat docker/web-ide/zed-token) cargo run -- 'zed-web://localhost:${port}/workspace/repo?cert=${hash}'
INFO
}

netem() {
    "${compose[@]}" --profile tools up -d netem >/dev/null
    "${compose[@]}" --profile tools exec -T netem sh -c "$1"
}

# Builds and starts ws-demo. The arguments are further compose files (`-f <file>`).
start_workspace() {
    ensure_token
    # The server reads the token hash once, at start, and compose does not notice that the
    # hash file changed (a new token, or `up` from another checkout): recreate it then.
    local recreate="" serving
    serving=$("${compose[@]}" exec -T ws-demo cat /run/zed-web/serving.sha256 2>/dev/null || true)
    if [[ -n "$serving" && "$serving" != "$(cat zed-token.sha256)" ]]; then
        echo "The access token changed: recreating the workspace container"
        recreate=--force-recreate
    fi
    "${compose[@]}" "$@" up -d --build --wait ${recreate:+"$recreate"} ws-demo
}

case "${1:-help}" in
    up)
        files=()
        for option in "${@:2}"; do
            case "$option" in
                --no-udp) files+=(-f compose.no-udp.yml) ;;
                *)
                    echo "unknown option for up: $option" >&2
                    exit 1
                    ;;
            esac
        done
        start_workspace ${files[@]+"${files[@]}"}
        info
        if ((${#files[@]})); then
            echo
            echo "UDP ${port} is not published: the browser must say that UDP is blocked."
        fi
        ;;
    e2e)
        if [[ -z "${ZED_WEB_BUNDLE:-}" ]]; then
            echo "No web client in $bundle: run script/build-web --release at the root of the" \
                "repository, or point ZED_WEB_BUNDLE to a bundle" >&2
            exit 1
        fi
        start_workspace
        # The reference for the web client's count of the worktree's entries: the same scan, as
        # the debug client counts it. It takes over the session of any other client.
        entries=$("${compose[@]}" run --rm -T wt-client handshake 2>&1 \
            | sed -n 's/.*scanned: \([0-9][0-9]*\) entries.*/\1/p')
        if [[ -z "$entries" ]]; then
            echo "wt-client handshake did not scan the workspace: ./dev.sh handshake tells why" >&2
            exit 1
        fi
        echo "wt-client handshake: ${entries} entries in the worktree"
        # The tests read the token from the zed-token secret: it never reaches the output.
        "${compose[@]}" --profile e2e run --rm --build -e ZED_WEB_E2E_ENTRIES="$entries" e2e \
            "${@:2}"
        ;;
    info) info ;;
    logs) "${compose[@]}" logs -f ws-demo ;;
    probe) "${compose[@]}" run --rm wt-client probe ;;
    handshake) "${compose[@]}" run --rm wt-client handshake ;;
    gates) gates ;;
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
    down) "${compose[@]}" --profile tools --profile e2e down ;;
    reset)
        # The build caches (cargo registry, target of the tests) stay: rebuilding them takes long.
        "${compose[@]}" --profile tools --profile e2e down
        docker volume rm --force zed-web_ws-demo-code zed-web_ws-demo-home >/dev/null
        ;;
    *)
        cat <<HELP
Usage: ./dev.sh <command>

  up          build and start the demo workspace, then print how to connect
  up --no-udp the same, but publish port 4433 over TCP only, until the next up
  info        print the token, certificate hash and connection commands
  e2e [args]  browser tests of the web client (Playwright, Chromium); args go to playwright test
  logs        follow the server logs
  probe       WebTransport round trips, without starting a project server
  handshake   open a project session and scan the workspace
  gates       check the security gates of E7b (origin, token, environment, shell)
  test        run the server integration tests on Linux
  cut [s]     drop every packet of the workspace for s seconds (default 10)
  degrade     5% loss and 300 ms of RTT until restore
  restore     remove the network degradation
  down        stop everything
  reset       stop everything and delete the workspace (demo project, home of dev), not the caches
HELP
        ;;
esac
