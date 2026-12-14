#!/usr/bin/env bash
# Drives the Zed web IDE test bench. Run `./dev.sh help` for the commands.
set -euo pipefail

cd "$(dirname "$0")"
port=4433

# The web client that the running service (ws-demo by default, or ws-perf) serves, if it was
# started from this checkout.
running_bundle() {
    local service=${1:-ws-demo} container working_dir
    container=$(docker compose -f compose.yml --profile perf ps -q "$service" 2>/dev/null) \
        || return 0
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

# The web client must fit the size budget of this checkout (crates/zed_web/size-budget.toml), which
# script/build-web --release also checks: a bundle from elsewhere is held to it too.
check_web_size() {
    ../../script/web-size check "$1"
}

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

# The performance bench of P0: ws-perf serves buck2 on port 4434, apart from ws-demo, whose
# containers and volumes these commands never touch. Results depend on the machine: they stay in
# perf/results and perf/baseline.json, ignored by git.
perf_port=4434
perf_compose=(docker compose -f compose.yml --profile perf)
# ws-perf serves the web client too, for `perf web`: ZED_WEB_BUNDLE when set, else the bundle that
# the running ws-perf of this checkout serves, else target/web/release at the root of the
# repository, as for ws-demo.
perf_bundle=${ZED_WEB_BUNDLE:-$(running_bundle ws-perf)}
perf_bundle=${perf_bundle:-../../target/web/release}
if [[ -f "$perf_bundle/index.html" ]]; then
    perf_compose=(env "ZED_WEB_BUNDLE=$(cd "$perf_bundle" && pwd)"
        docker compose -f compose.yml -f compose.web.yml --profile perf)
fi
perf_scenario=perf/buck2.toml

perf_container_id() {
    "${perf_compose[@]}" ps -q ws-perf 2>/dev/null
}

# The benchmark client, `project-benchmarks` built from the root of this checkout, or
# ZED_PERF_TOOL. Never a dev build: the client parses what it opens, and that is measured.
perf_tool() {
    if [[ -n "${ZED_PERF_TOOL:-}" ]]; then
        echo "$ZED_PERF_TOOL"
        return
    fi
    (cd ../.. && CARGO_PROFILE_RELEASE_FAST_DEBUG=line-tables-only cargo build --quiet \
        --profile release-fast --package project_benchmarks --features test-support) >&2
    echo "$(cd ../.. && pwd)/target/release-fast/project-benchmarks"
}

perf_certificate_hash() {
    curl -fsS "http://127.0.0.1:${perf_port}/zed/dev-info" \
        | sed -n 's/.*"certificate_hash":"\([0-9a-f]*\)".*/\1/p'
}

# One line per process of ws-perf, `<RSS in KiB> <command line>`, then the memory of its cgroup
# as `docker stats` counts it (without the inactive page cache), `<KiB> container`.
perf_memory() {
    # shellcheck disable=SC2016
    "${perf_compose[@]}" exec -T ws-perf sh -c '
        ps -eo rss=,args= | grep -v "ps -eo"
        cgroup=/sys/fs/cgroup
        inactive=$(awk "/^inactive_file /{print \$2}" $cgroup/memory.stat)
        echo "$(( ($(cat $cgroup/memory.current) - inactive) / 1024 )) container"'
}

perf_rust_analyzer_version() {
    # shellcheck disable=SC2016
    "${perf_compose[@]}" exec -T -u dev ws-perf sh -c '
        binary=$(ls -d "$HOME"/.local/share/zed/languages/rust-analyzer/rust-analyzer-* \
            2>/dev/null | grep -v "\.metadata$" | sort | tail -1)
        [ -n "$binary" ] && echo "$(basename "$binary"), $("$binary" --version)"' 2>/dev/null \
        || echo "not downloaded yet"
}

# Applies a network profile to what ws-perf sends. The whole delay is one way, as for degrade,
# and a long queue keeps the delay alone from dropping packets at full rate.
perf_net() {
    local settings
    case "${1:-}" in
        local) settings="" ;;
        proche) settings="delay 20ms rate 50mbit" ;;
        lointain) settings="delay 100ms loss 0.5% rate 20mbit" ;;
        degrade) settings="delay 300ms loss 5%" ;;
        *)
            echo "unknown network profile ${1:-}: local, proche, lointain or degrade" >&2
            return 1
            ;;
    esac
    "${perf_compose[@]}" up -d --no-deps netem-perf >/dev/null
    if [[ -z "$settings" ]]; then
        "${perf_compose[@]}" exec -T netem-perf sh -c \
            'tc qdisc del dev eth0 root 2>/dev/null || true'
    else
        "${perf_compose[@]}" exec -T netem-perf \
            sh -c "tc qdisc replace dev eth0 root netem ${settings} limit 10000"
    fi
    echo "ws-perf sends with: $("${perf_compose[@]}" exec -T netem-perf tc qdisc show dev eth0)"
}

perf_wait_healthy() {
    local container status
    container=$(perf_container_id)
    for _ in $(seq 120); do
        status=$(docker inspect --format '{{.State.Health.Status}}' "$container")
        [[ "$status" == healthy ]] && return 0
        sleep 1
    done
    echo "ws-perf is not healthy after 120 s: ./dev.sh perf logs" >&2
    return 1
}

# The languages that ws-perf prewarms, from the environment that it runs with.
perf_prewarm_setting() {
    docker inspect --format '{{range .Config.Env}}{{println .}}{{end}}' "$(perf_container_id)" \
        | sed -n 's/^ZED_WEB_PREWARM=//p'
}

# A restarted container: no project server nor rust-analyzer left, the target directory kept.
# With languages in $1, the project server starts with serve and prewarms them: the container is
# then created again, since its environment changes, and again when it goes back to no prewarm.
# netem-perf shares its network namespace, which a restart replaces.
perf_restart() {
    local prewarm=${1:-}
    if [[ "$(perf_prewarm_setting)" == "$prewarm" ]]; then
        "${perf_compose[@]}" restart ws-perf >/dev/null
    else
        ZED_WEB_PERF_PREWARM=$prewarm "${perf_compose[@]}" up -d --no-deps --force-recreate \
            ws-perf >/dev/null
    fi
    perf_wait_healthy
    "${perf_compose[@]}" up -d --no-deps --force-recreate netem-perf >/dev/null
}

# Waits until the project server of ws-perf is ready (/readyz), and prints how long it took since
# $1, a value of $SECONDS.
perf_wait_ready() {
    local since=$1 readiness
    for _ in $(seq 900); do
        if readiness=$(curl -fsS http://127.0.0.1:8081/readyz 2>/dev/null); then
            echo "ready $((SECONDS - since)) s after the restart: ${readiness}"
            return 0
        fi
        sleep 1
    done
    echo "ws-perf is not ready after 900 s: $(curl -sS http://127.0.0.1:8081/readyz)" >&2
    return 1
}

perf_up() {
    ensure_token
    local recreate="" serving
    serving=$("${perf_compose[@]}" exec -T ws-perf cat /run/zed-web/serving.sha256 2>/dev/null \
        || true)
    if [[ -n "$serving" && "$serving" != "$(cat zed-token.sha256)" ]]; then
        echo "The access token changed: recreating ws-perf"
        recreate=--force-recreate
    fi
    # perf-seed runs first and seeds the volume with buck2, unless it already holds it.
    "${perf_compose[@]}" up -d --build --wait ${recreate:+"$recreate"} ws-perf
    "${perf_compose[@]}" logs --no-log-prefix perf-seed | tail -3
    "${perf_compose[@]}" up -d --no-deps --force-recreate netem-perf >/dev/null
    perf_info
}

perf_info() {
    local hash
    hash=$(perf_certificate_hash)
    cat <<INFO

buck2 served on UDP and TCP ${perf_port}, health on http://127.0.0.1:8081/healthz.
  Certificate hash: ${hash}

Zed desktop (built from this branch):
  ZED_WEB_TOKEN=\$(cat docker/web-ide/zed-token) cargo run -- 'zed-web://localhost:${perf_port}/workspace/buck2?cert=${hash}'
INFO
}

perf_run() {
    local profile=local runs=3 state=restarted samples="" restart=1 prewarm=""
    while (($#)); do
        case "$1" in
            --profile) profile=$2; shift 2 ;;
            --runs) runs=$2; shift 2 ;;
            --state) state=$2; shift 2 ;;
            --samples) samples=$2; shift 2 ;;
            --no-restart) restart=0; shift ;;
            *) echo "unknown option for perf run: $1" >&2; return 1 ;;
        esac
    done
    case "$state" in
        restarted | first-start) ;;
        # The language servers start with serve, and the pass starts once they are ready.
        prewarmed) prewarm=rust ;;
        # A new client of the project server that the previous pass left: a restart of Zed or a
        # reload of the page, on a project server that is done with its work.
        warm) prewarm=$(perf_prewarm_setting) restart=0 ;;
        *) echo "--state is restarted, first-start, prewarmed or warm" >&2; return 1 ;;
    esac
    [[ -n "$(perf_container_id)" ]] || { echo "ws-perf is not running: ./dev.sh perf up" >&2; return 1; }
    perf_net "$profile" >/dev/null

    local tool tool_checkout directory
    tool=$(perf_tool)
    tool_checkout=$(cd "$(dirname "$tool")/../.." && pwd)
    directory="perf/results/$(date +%Y%m%d-%H%M%S)-${profile}-${state}"
    mkdir -p "$directory"
    local meta=(
        --meta "server_commit=$(git -C ../.. describe --always --dirty --abbrev=10)"
        --meta "client_commit=$(git -C "$tool_checkout" describe --always --dirty --abbrev=10)"
        --meta "docker=$(docker info --format '{{.NCPU}} CPUs, {{.MemTotal}} bytes of memory')"
        --meta "host=$(sysctl -n machdep.cpu.brand_string 2>/dev/null || uname -m)"
    )

    # A prewarmed project server, or the one that the previous pass left, may be done with its
    # work before the client connects.
    local warm=()
    if [[ "$state" == prewarmed || "$state" == warm ]] || ((!restart)); then
        warm=(--warm-server)
    fi

    local pass status=0
    trap 'perf_net local >/dev/null' EXIT
    for pass in $(seq "$runs"); do
        echo "=== Pass ${pass}/${runs}: profile ${profile}, server ${state}"
        if [[ "$state" == first-start ]]; then
            "${perf_compose[@]}" exec -T -u dev ws-perf \
                find /workspace/buck2/target -mindepth 1 -delete
        fi
        local restarted_at=$SECONDS
        if ((restart)); then
            perf_restart "$prewarm"
        fi
        if [[ "$state" == prewarmed ]]; then
            perf_wait_ready "$restarted_at" | tee "${directory}/pass-${pass}-ready.txt"
            [[ ${PIPESTATUS[0]} == 0 ]] || { status=1; break; }
            perf_memory > "${directory}/pass-${pass}-memory-ready.txt"
        fi
        perf_net "$profile"
        # The token goes through the environment only: never on a command line, which ps shows.
        if ! ZED_WEB_TOKEN=$(cat zed-token) "$tool" scenario "$perf_scenario" \
            --web-transport "https://127.0.0.1:${perf_port}" \
            --profile "$profile" --server-state "$state" ${warm[@]+"${warm[@]}"} \
            --output "${directory}/pass-${pass}.json" \
            --memory-command "'$PWD/dev.sh' perf memory" \
            ${samples:+--samples "$samples"} \
            "${meta[@]}" \
            --meta "rust_analyzer=$(perf_rust_analyzer_version)" \
            --meta "host_load=$(sysctl -n vm.loadavg 2>/dev/null || cat /proc/loadavg)" \
            2>&1 | tee "${directory}/pass-${pass}.log"; then
            status=1
        fi
        [[ -f "${directory}/pass-${pass}.json" ]] || status=1
        perf_net local >/dev/null
        echo "target/ of buck2: $("${perf_compose[@]}" exec -T ws-perf du -sh /workspace/buck2/target | cut -f1)"
        docker stats --no-stream --format 'ws-perf now: {{.MemUsage}}, CPU {{.CPUPerc}}' \
            "$(perf_container_id)"
        ((status == 0)) || break
    done
    trap - EXIT
    ((status == 0)) || { echo "Pass ${pass} failed: see ${directory}/pass-${pass}.log" >&2; return 1; }

    ln -sfn "$(basename "$directory")" perf/results/latest
    # A first start is measured once, not held to the baseline of a restarted container.
    local baseline=()
    if [[ -f perf/baseline.json && "$state" == restarted ]]; then
        baseline=(--baseline perf/baseline.json)
    fi
    echo
    "$tool" report "${directory}"/pass-*.json --output "${directory}/report.json" \
        --meta "rust_analyzer=$(perf_rust_analyzer_version)" \
        --meta "target_size=$("${perf_compose[@]}" exec -T ws-perf du -sh /workspace/buck2/target | cut -f1)" \
        ${baseline[@]+"${baseline[@]}"} \
        | tee "${directory}/report.txt"
}

# The startup of the web client (P3): e2e-perf loads http://ws-perf:4434 in headless Chromium,
# from the network of ws-perf, so that netem-perf shapes what the page downloads. Each pass uses
# a new browser profile: a cold load, then a warm one. Each load is written in the JSON form of
# `project-benchmarks scenario`, and the passes of each state are merged by its report.
perf_web() {
    local profile=local runs=3
    while (($#)); do
        case "$1" in
            --profile) profile=$2; shift 2 ;;
            --runs) runs=$2; shift 2 ;;
            *) echo "unknown option for perf web: $1" >&2; return 1 ;;
        esac
    done
    [[ -n "$(perf_container_id)" ]] || { echo "ws-perf is not running: ./dev.sh perf up" >&2; return 1; }
    local served
    served=$(running_bundle ws-perf)
    if [[ -z "$served" ]]; then
        echo "ws-perf serves no web client of this checkout: run script/build-web --release at the" \
            "root of the repository (or set ZED_WEB_BUNDLE), then ./dev.sh perf up" >&2
        return 1
    fi
    check_web_size "$served"

    local tool name directory meta
    tool=$(perf_tool)
    name="$(date +%Y%m%d-%H%M%S)-web-${profile}"
    directory="perf/results/${name}"
    mkdir -p "$directory"
    # Strings only: `project-benchmarks report` reads them as such.
    meta=$(printf '{"server_commit":"%s","module":"%s","docker":"%s","host":"%s","host_load":"%s"}' \
        "$(git -C ../.. describe --always --dirty --abbrev=10)" \
        "$(basename "$(ls "$served"/assets/zed_web_bg-*.wasm)")" \
        "$(docker info --format '{{.NCPU}} CPUs, {{.MemTotal}} bytes of memory')" \
        "$(sysctl -n machdep.cpu.brand_string 2>/dev/null || uname -m)" \
        "$(sysctl -n vm.loadavg 2>/dev/null || cat /proc/loadavg)")

    local status=0
    trap 'perf_net local >/dev/null' EXIT
    perf_net "$profile"
    # The token comes from the zed-token secret, typed into the page: it never reaches the output.
    "${perf_compose[@]}" run --rm --build --no-deps \
        -e ZED_WEB_PERF_PROFILE="$profile" -e ZED_WEB_PERF_RUNS="$runs" \
        -e ZED_WEB_PERF_OUTPUT="/results/${name}" -e ZED_WEB_PERF_META="$meta" \
        -e ZED_WEB_PERF_NETLOG -e ZED_WEB_PERF_WASM_DETAIL \
        e2e-perf 2>&1 | tee "${directory}/run.log" || status=1
    perf_net local >/dev/null
    trap - EXIT
    ((status == 0)) || { echo "perf web failed: see ${directory}/run.log" >&2; return 1; }

    ln -sfn "$name" perf/results/latest-web
    local state baseline
    for state in cold warm; do
        baseline=()
        [[ -f "perf/baseline-web-${state}.json" ]] && baseline=(--baseline "perf/baseline-web-${state}.json")
        echo
        echo "=== ${state} start, profile ${profile}"
        "$tool" report "${directory}"/pass-*-"${state}".json \
            --output "${directory}/report-${state}.json" ${baseline[@]+"${baseline[@]}"} \
            | tee "${directory}/report-${state}.txt" || status=1
    done
    return "$status"
}

perf() {
    case "${1:-help}" in
        up) perf_up ;;
        net) perf_net "${2:-}" ;;
        run) perf_run "${@:2}" ;;
        baseline)
            local report=${2:-perf/results/latest}/report.json
            [[ -f "$report" ]] || { echo "no $report: ./dev.sh perf run first" >&2; return 1; }
            cp "$report" perf/baseline.json
            echo "perf/baseline.json is now $(cd "$(dirname "$report")" && pwd -P)/report.json"
            ;;
        web) perf_web "${@:2}" ;;
        baseline-web)
            local directory=${2:-perf/results/latest-web} state
            for state in cold warm; do
                [[ -f "${directory}/report-${state}.json" ]] \
                    || { echo "no ${directory}/report-${state}.json: ./dev.sh perf web first" >&2; return 1; }
                cp "${directory}/report-${state}.json" "perf/baseline-web-${state}.json"
            done
            echo "perf/baseline-web-{cold,warm}.json are now those of $(cd "$directory" && pwd -P)"
            ;;
        info) perf_info ;;
        logs) "${perf_compose[@]}" logs -f ws-perf ;;
        memory) perf_memory ;;
        down) "${perf_compose[@]}" rm --stop --force ws-perf netem-perf perf-seed ;;
        reset)
            "${perf_compose[@]}" rm --stop --force ws-perf netem-perf perf-seed
            docker volume rm --force zed-web_ws-perf-code zed-web_ws-perf-target \
                zed-web_ws-perf-home >/dev/null
            ;;
        *)
            cat <<HELP
Usage: ./dev.sh perf <command>

  up               build, seed (buck2 and its crates) and start ws-perf, port 4434
  net <profile>    local, proche (20 ms, 50 Mbit/s), lointain (100 ms, 0.5 %, 20 Mbit/s)
                   or degrade (300 ms, 5 %), on what ws-perf sends
  run [options]    restart ws-perf, apply the profile, run the scenario, restore the network;
                   then print the table and compare it with perf/baseline.json
      --profile p  network profile (local)
      --runs n     passes, each on a restarted container (3)
      --state s    restarted (target/ kept) or first-start (target/ emptied first)
      --samples n  samples of each warm request (scenario: 30)
      --no-restart keep the container between passes (each pass still starts its own
                   project server, hence its own rust-analyzer)
  baseline [dir]   keep the report of the last run (or of dir) as perf/baseline.json
  web [options]    startup of the web client that ws-perf serves, in headless Chromium on the
                   network of ws-perf (e2e-perf): a cold load, then a warm one, per pass
      --profile p  network profile (local)
      --runs n     passes, each with a new browser profile (3)
                   ZED_WEB_PERF_NETLOG=1 keeps the network log of each pass, and
                   ZED_WEB_PERF_WASM_DETAIL=1 traces V8's compilation (it slows it down)
  baseline-web [dir]  keep the reports of the last perf web (or of dir) as the baseline
  info             certificate hash and the command for Zed desktop
  logs             follow the logs of ws-perf
  memory           memory of the processes of ws-perf
  down             stop ws-perf and netem-perf, keep their volumes
  reset            the same, and delete the volumes of ws-perf (buck2, its target/, home)

ZED_PERF_TOOL: a project-benchmarks binary to use instead of building it here.
HELP
            ;;
    esac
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
        check_web_size "$ZED_WEB_BUNDLE"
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
    perf) perf "${@:2}" ;;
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
