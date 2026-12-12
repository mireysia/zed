# Docker Compose test bench — Zed web IDE, phase 0

This folder tests phase 0 of the Zed web IDE (steps E0 to E7) on a Mac, with Docker Desktop or
OrbStack. Everything is driven by `./dev.sh`.

## Requirements

- Docker Desktop 4.30+ or OrbStack, with at least 12 GB of memory and 8 CPUs for the first build
  of the server (20 to 30 minutes in `release`, a few minutes afterwards thanks to the cache).
- For E5: Zed built from this branch on the Mac (`cargo run` at the root of the repository).

The images are built for the architecture of the machine (arm64 on Apple Silicon): the server is
compiled in the container, nothing is cross-compiled.

## Getting started

```sh
cd docker/web-ide
./dev.sh up
```

`up` creates an access token in `zed-token` (ignored by git), builds the image, starts the
workspace and prints the token, the hash of the self-signed certificate and the commands to
connect. On first start, the `/workspace` volume receives a small demo Rust project.

To iterate faster on the server: `ZED_WEB_CARGO_PROFILE=dev ./dev.sh up`.

On a Linux x86_64 host, you can also provide a binary built beforehand (static, so that it does
not depend on the glibc of the image):

```sh
cargo build -p remote_server --features debug-embed --target x86_64-unknown-linux-musl
mkdir -p docker/web-ide/prebuilt
cp target/x86_64-unknown-linux-musl/debug/remote-server docker/web-ide/prebuilt/zed-web-server
ZED_WEB_SERVER=prebuilt docker/web-ide/dev.sh up
```

## Services

| Service | Role |
| --- | --- |
| `ws-demo` | The workspace: `zed-web-server serve` on port 4433 (UDP for WebTransport, TCP for the page and `/zed/ticket`), health on `127.0.0.1:8080` |
| `wt-client` | Command line WebTransport client (`zed-web-server debug-client`) |
| `netem` | Shares the network of `ws-demo` and applies `tc netem` to it (cut, loss, latency) |
| `tests` | Integration tests of the server, on Linux |

## Scenarios by step

### E0 — Baseline with the existing Docker remote

Before anything new, check the container with Zed's current Docker transport:

1. `./dev.sh up`
2. Declare the container in Zed's settings (`settings.json`):

   ```json
   "dev_container_connections": [
     {
       "name": "ws-demo",
       "remote_user": "dev",
       "container_id": "zed-web-ws-demo-1",
       "use_podman": false,
       "extension_ids": [],
       "remote_env": {}
     }
   ]
   ```

3. Open it from *Remote Projects* (`/workspace/repo`). Zed then goes through `docker exec`.
4. Open `src/main.rs`, check rust-analyzer completions, open a terminal, run the `cargo test`
   task.

Write down the time to open the project and to get the first completion: it is the baseline for
E5.

### E1 — `serve`, health and WebTransport

```sh
curl -fsS http://localhost:8080/healthz      # ok
./dev.sh probe                               # 5 WebTransport round trips
docker compose logs ws-demo | head            # JSON logs, certificate hash
```

Browser: open `http://localhost:4433/`, paste the token (`cat zed-token`) and click
*Test WebTransport*. Do it in Chrome, Firefox and Safari, and write down the result of each: the
page passes the certificate hash through `serverCertificateHashes`.

### E2 — Session ticket

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST http://localhost:4433/zed/ticket          # 401
curl -s -X POST -H "Authorization: Bearer $(cat zed-token)" http://localhost:4433/zed/ticket  # JSON ticket
```

The "replayed ticket", "expired ticket" and "rate limit" cases are covered by `./dev.sh test`.

### E4 — Project session

```sh
./dev.sh handshake
```

Expected: `server started`, `ping answered`, `worktree 1 added: /workspace/repo`, then the number
of entries in the worktree.

### E5 — Zed desktop over WebTransport

At the root of the repository, on the Mac:

```sh
ZED_WEB_TOKEN=$(cat docker/web-ide/zed-token) \
  cargo run -- 'zed-web://localhost:4433/workspace/repo?cert=<hash printed by ./dev.sh info>'
```

Without `ZED_WEB_TOKEN`, Zed asks for the token in a dialog. Check: editing and saving
(`docker compose exec ws-demo cat /workspace/repo/src/main.rs`), rust-analyzer completions and
diagnostics, the git panel, project search, reopening from recent projects. The terminal, tasks
and the debugger are not expected before phase 1: Zed shows an explicit error.

### E6 — Integration tests on Linux

```sh
./dev.sh test
```

Runs `crates/remote_server/tests/web_transport.rs` (real WebTransport exchanges on loopback:
tickets, probe, resumption, take-over, oversized message) and the unit tests of the `web_server`
and `web_transport` modules.

### E7 — Resumption and take-over

1. With Zed connected as in E5, type continuously in a file.
2. `./dev.sh cut 10`: Zed's title shows that it is reconnecting during the cut, then recovers.
   No character may be missing on the container side.
3. `./dev.sh degrade`, work for a few minutes, then `./dev.sh restore`.
4. Open the same workspace from a second Zed window (or run `./dev.sh handshake`): the first
   session is closed as taken over and does not reconnect by itself.

## macOS notes

- Docker Desktop and OrbStack publish port 4433 over both UDP and TCP. If a VPN or a firewall
  blocks local UDP, `./dev.sh probe` passes (internal Docker network) but Zed and the browser
  stay stuck at "connecting".
- The test page is served over HTTP: `http://localhost` is a secure context, which is enough for
  WebTransport. The self-signed certificate is never installed in the keychain.
- `init: true` is required: the server starts processes that must be reaped by a real PID 1.
