# Docker Compose test bench — Zed web IDE, phase 0

This folder tests the Zed web IDE on a Mac, with Docker Desktop or OrbStack: phase 0 (steps E0
to E7b), the terminals of E8 and the web client's pre-test of E14. It also measures Zed desktop in a
remote workspace the size of buck2, per network profile (P0). Everything is driven by `./dev.sh`.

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

`up` creates an access token in `zed-token` and its SHA-256 in `zed-token.sha256` (both ignored
by git), builds the image, starts the workspace and prints the token, the hash of the
self-signed certificate and the commands to connect. When the token changed since the workspace
started (a new token, or `up` from another checkout), it recreates the workspace container,
which also changes the certificate. On first start, the `/workspace` volume
receives a small demo Rust project.

The workspace container only receives the hash of the token, in `/run/zed-web`, which `dev`
cannot enter. The container starts as root to open it, then runs everything as `dev` with
`no-new-privileges` (see `entrypoint.sh`). The token itself stays on the Mac, and in the
`wt-client` container.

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
| `ws-demo` | The workspace: `zed-web-server serve` on port 4433 (UDP for WebTransport, TCP for the page and `/zed/ticket`), health (`/healthz`) and readiness (`/readyz`) on `127.0.0.1:8080`. Allowed origins: `http://localhost:4433`, `http://127.0.0.1:4433`, `http://[::1]:4433` and `http://ws-demo:4433` |
| `wt-client` | Command line WebTransport client (`zed-web-server debug-client`) |
| `netem` | Shares the network of `ws-demo` and applies `tc netem` to it (cut, loss, latency) |
| `tests` | Integration tests of the server, on Linux, and the wasm check of the web client |
| `e2e` | Browser tests of the web client: Playwright and headless Chromium, in the network namespace of `ws-demo` |
| `perf-seed`, `ws-perf`, `netem-perf` | The performance workspace of P0: buck2 on port 4434, apart from `ws-demo` (`./dev.sh perf`) |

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
origin='Origin: http://localhost:4433'
curl -s -o /dev/null -w '%{http_code}\n' -X POST -H "$origin" http://localhost:4433/zed/ticket  # 401
curl -s -X POST -H "$origin" -H "Authorization: Bearer $(cat zed-token)" \
  http://localhost:4433/zed/ticket                                                            # JSON ticket
```

Without an allowed `Origin`, the server answers 403 before looking at the token (E7b).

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
diagnostics, the git panel, project search, reopening from recent projects. Terminals come with
E9, below. The debugger is not expected before E12: Zed shows an explicit error.

### E6 — Integration tests on Linux

```sh
./dev.sh test
```

Runs `crates/remote_server/tests/web_transport.rs` (real WebTransport exchanges on loopback:
tickets, probe, resumption, take-over, oversized message, stream types),
`crates/remote_server/tests/process_server.rs` (terminals, see E8 and E9), and the unit tests of
the `web_server`, `process_server`, `web_transport` and `process_stream` modules, of the stream
framing (`remote_codec`), of the terminal mirror and of the remote terminal of Zed. It ends with
a wasm check of `zed_web`, then of `remote` and `remote_codec` on their own
(`cargo check --target wasm32-unknown-unknown`), then of `project`, `worktree`, `fs` and
`fuzzy_nucleo` (E16). `zed_web` and the project's crates go through `script/cargo-web`: they
only compile for wasm with the web builds' patch of `lsp-types`. What the web client compiles for
wasm must not regress.

### E7 — Resumption and take-over

1. With Zed connected as in E5, type continuously in a file.
2. `./dev.sh cut 10`: Zed's title shows that it is reconnecting during the cut, then recovers.
   No character may be missing on the container side.
3. `./dev.sh degrade`, work for a few minutes, then `./dev.sh restore`.
4. Open the same workspace from a second Zed window (or run `./dev.sh handshake`): the first
   session is closed as taken over and does not reconnect by itself.

### E7b — Security gates before the first shell

```sh
./dev.sh gates
```

Checks, against the running workspace:

- `POST /zed/ticket` answers 403 to `Origin: https://evil.example` and to a request without
  `Origin`, 200 to `http://localhost:4433` with the token;
- `wt-client` is refused with `--origin https://evil.example`, and with
  `--session-origin https://evil.example`, `none` or another allowed origin: a ticket only opens
  a session from the origin it was issued to;
- `dev` cannot read `/run/zed-web/token.sha256`, and the token appears in no file, environment
  or command line that `dev` can read;
- the proxies and project servers have no `ZED_WEB_*` variable (with Zed connected, the
  proxy of its session is listed too);
- the ticket announces `/bin/bash`, the shell of `dev`.

A run asks for about ten tickets: wait 10 seconds before the next one, or the rate limit of
`/zed/ticket` (20 per 10 seconds) makes checks fail.

The same checks by hand:

```sh
curl -s -o /dev/null -w '%{http_code}\n' -X POST -H 'Origin: https://evil.example' \
  http://localhost:4433/zed/ticket                                                  # 403
docker compose run --rm wt-client --session-origin https://evil.example probe     # refused
docker compose exec -u dev ws-demo cat /run/zed-web/token.sha256                  # Permission denied
docker compose exec ws-demo sh -c 'tr "\0" "\n" < /proc/$(pgrep -f "zed-web-server proxy")/environ'
./dev.sh handshake | head -1                                                      # ..., shell /bin/bash
```

The server logs show `ticket=<redacted>` instead of tickets, even with `RUST_LOG=debug`.

Then replay E5: the bench must stay usable.

### E8 — Terminals

```sh
docker compose run --rm -it wt-client term
```

Opens a shell in `ws-demo` and attaches the terminal of the Mac to it: Terminal.app does the
emulation. Check that:

- resizing the Terminal.app window resizes the shell (`stty size`, `tput cols`);
- `vim` and `htop` draw full screen, and the screen comes back when they quit;
- Ctrl-C interrupts `yes` within about a round trip, also under `./dev.sh degrade`;
- Ctrl-] detaches and prints the terminal id. `docker compose run --rm -it wt-client term
  --terminal-id <id>` attaches again to the same shell, with its screen: within the last MiB of
  output, the output is replayed, beyond it a snapshot redraws the screen.

`term` takes over the active session, like `handshake`: Zed disconnects. Its terminals live in
the project server of the `debug-client` session, apart from those of Zed; a terminal left
detached for 3 hours is hung up (E10).

Other forms:

```sh
docker compose run --rm -it wt-client term -- htop          # another program
docker compose run --rm -it wt-client term --cwd /tmp --env FOO=bar
docker compose run --rm wt-client term -- sh -c 'exit 3'    # prints the exit code
```

`./dev.sh test` runs the end-to-end tests of terminals: same id reopening the same process,
resizes, exit codes and signals, programs that ignore their input, the environment built by
the server, snapshots after a million lines and of the alternate screen, Ctrl-C after a flood,
clearing, the mirror never answering the program, huge operating system commands, metadata and
the memory budget.

### E9 — Terminals in Zed desktop

Start Zed as in E5, with `RUST_LOG=terminal=trace` in front to time the echo. The terminal panel
opens its shells in `ws-demo`, through the process server: Zed does the emulation. Check that:

- `echo $PATH` in the terminal matches the `PATH` of the language servers, and `which
  rust-analyzer` finds it:

  ```sh
  docker compose exec ws-demo sh -c 'tr "\0" "\n" < /proc/$(pgrep -n rust-analyzer)/environ | grep ^PATH='
  ```

- colors (`ls --color`, `printf '\e[38;2;255;100;0mtruecolor\e[0m\n'`) and `vim` draw as in a
  local terminal;
- resizing the panel resizes the shell (`stty size`);
- Ctrl-C interrupts `sleep 100`;
- the tooltip of the tab shows the PID of the shell in the container (`echo $$`);
- a key echoes within about a round trip and a frame: in the log of Zed, from `Writing to PTY` to
  the next `parsed … bytes of remote output`. Again under `./dev.sh degrade` (300 ms of round
  trip), then `./dev.sh restore`;
- closing the tab hangs up its shell (`docker compose exec ws-demo ps -u dev`).

Tasks run in the process server too, as shells: E11 gives them a kind of their own.

### E10 — Terminals that outlive the connection

The terminals of a project server run in its process host, `zed-web-server process-host`, which
the project server starts on the first terminal. The host outlives the project server, which
`serve` starts again if it dies, and which, before P1, every new client replaced. Since P1, Zed
quitting (`ShutdownRemoteServer`) or connecting from scratch keeps both. It logs to `/home/dev/.local/share/zed/logs/process-host-<identifier>.log`, next to
`server-<identifier>.log`, and exits a minute after its last terminal.

Start Zed as in E5. Check that:

- a build survives a network failure: run `cargo build` in a terminal, `./dev.sh cut 10`, and
  wait. A banner says that the terminal is reconnecting, and keys typed meanwhile go once it is
  back. Once Zed has reconnected, the screen is restored and the build finishes, with no line
  lost or repeated;
- terminals survive Zed: note `echo $$` in a terminal, quit Zed (Cmd-Q) and start it again. The
  terminal comes back with its screen and history, and `echo $$` prints the same PID;
- `seq -f '%.0f' 1 10000000` then Ctrl-C gives the prompt back within a round trip or so;
- `cat` of a large file in one terminal does not slow down typing in another;
- a second client takes a terminal over: `echo $ZED_TERM_ID` in a terminal of Zed prints its id,
  and the log of `serve` the identifier of Zed's session (`./dev.sh logs`, `opened from … for
  "dev-workspace-3-1a2b3c4d"`, with the nonce of Zed's process). Then:

  ```sh
  docker compose run --rm -it wt-client term --identifier dev-workspace-3-1a2b3c4d --terminal-id <id>
  ```

  `serve` has one session at a time: Zed shows that its session was taken over, and its
  terminal that it is reconnecting. Type in `wt-client`, detach with Ctrl-], then reconnect Zed:
  the terminal comes back with what `wt-client` typed;
- closing a tab ends its shell, also after `./dev.sh cut 10` while the tab was reconnecting
  (`docker compose exec ws-demo ps -u dev`);
- `terminal_panel: open server terminal` lists the terminals of the server that no tab shows,
  to open one or end it.

The delays, in seconds, come from the environment of `serve` (`ZED_WEB_PASS_ENV`):

| Variable | Default | What |
| --- | --- | --- |
| `ZED_REMOTE_SERVER_TERMINAL_DETACHED_SECS` | 10800 | A terminal without attachment, as after a network failure or while Zed is closed, is then hung up. |
| `ZED_REMOTE_SERVER_TERMINAL_GOODBYE_SECS` | 300 | The same once Zed quit, for terminals that it does not restore, such as tasks. |
| `ZED_REMOTE_SERVER_TERMINAL_EXITED_SECS` | 300 | The screen of an exited terminal stays this long. |
| `ZED_REMOTE_SERVER_PROCESS_HOST_IDLE_SECS` | 60 | The host exits after this long without a terminal. |

`./dev.sh test` runs the end-to-end tests of E10 too: a terminal outliving its project server, the
owner alone closing a terminal, the listing, the shorter delay once the client left, input sent
again without repeats, idle and orphaned hosts, and Zed losing its connection while output flows,
then restarting.

### E14 — WebTransport pre-test in the page, browser tests

Build the web client at the root of the repository, on the Mac (`wasm-bindgen-cli` at the
version of `Cargo.lock`, `binaryen` and `brotli`, see `script/build-web`), then start the
workspace:

```sh
script/build-web --release
cd docker/web-ide && ./dev.sh up
```

When `target/web/release/index.html` exists, `dev.sh` adds `compose.web.yml`: `ws-demo` serves
the web client instead of its diagnostic page. `ZED_WEB_BUNDLE` points to another bundle (an
absolute path, or relative to `docker/web-ide`). It only has to be given to the command that
starts `ws-demo`: the next ones keep the bundle that the running `ws-demo` of this checkout
serves. Without it, they would recreate `ws-demo` with its diagnostic page, `degrade` included. The bundle is mounted from the Mac: building it
in the image, with `wasm-bindgen-cli`, `binaryen` and `brotli` in `builder`, is left for E26.

Open `http://localhost:4433/` and type the token (`cat zed-token`). Before loading Zed, the page
gets a ticket, opens a probe session, measures the round trip time (over datagrams, or on a
stream in browsers without them) and shows the diagnostic. It starts downloading the module once
it has the ticket, during the probe session (P3), and only starts Zed once the check passes. Do it
in Chrome, Firefox and Safari, and write down the round trip time, how it was
measured, and `data-diagnostic-ms` of `#status` (from navigation to the diagnostic, without the
time spent typing the token).

UDP blocked, by hand:

```sh
./dev.sh up --no-udp    # publishes port 4433 over TCP only
```

The page must say "UDP blocked" at once: the Mac answers the closed UDP port with an ICMP error,
which fails the session before it reaches the server. `./dev.sh up` publishes UDP again.

Browser tests:

```sh
./dev.sh e2e                    # all of them
./dev.sh e2e --grep blocked     # arguments go to `playwright test`
```

They run in headless Chromium, in the network namespace of `ws-demo`:

- nominal: the diagnostic reports the session to `/workspace/repo` and a round trip time over
  datagrams, then the gallery starts and its canvas exists; the module was requested once, after
  the ticket;
- without datagrams, as in Safari on iOS: the round trip time is measured on a stream;
- UDP blocked: an `iptables` rule on loopback drops, then rejects, UDP 4433; the page says "UDP
  blocked", never starts Zed, and cancels the module it started downloading with the ticket. The
  test prints how many bytes came: with REJECT the failure comes within tens of milliseconds, with
  DROP after the 4 s Chromium waits, by when the module has usually arrived for nothing.

The page loads from `http://127.0.0.1:4433`: `http://ws-demo:4433` is not a secure context, so
neither WebTransport nor WebGPU would work there, and Chromium may send QUIC for `localhost` to
`::1`, where the server, bound to `0.0.0.0`, does not listen. There is no GPU in the container:
the tests open `?backend=webgl`, which SwiftShader renders. The token comes from the `zed-token`
secret and is only typed into the page; the tests record no trace, screenshot or video.

### E15 — The web client's session

Build the web client and start the workspace as for E14, then open `http://localhost:4433/` and
type the token. After the pre-test, the web client opens a project session through
`RemoteClient`, as Zed desktop does, adds `/workspace/repo` as a worktree and counts its entries.
The status bar under the gallery says `connected — worktree repo, N files`, or why the
connection failed: ticket refused, session refused, connection lost, or another client took
over.

The text is drawn in the canvas: `#status` carries the same state, for tests and for the
curious.

- `data-connection`: `connecting`, `connected` once the session is up and the worktree scanned,
  or `failed`;
- `data-worktree`, `data-entries` (files and directories, the root included) and `data-files`;
- `data-connection-error` (`ticket-refused`, `session-failed` or `disconnected`) and
  `data-connection-message`;
- `data-connected-ms`, from navigation to `connected`, without the time spent typing the token.

The console gets a line `[zed] connected — worktree repo, N files (M entries) in T ms`.

The browser keeps a random session identifier in its `localStorage`, followed by a nonce of the
page in the server logs (`dev-browser-<8 hex digits>-<8 hex digits>`). It names the client only:
every page load joins the workspace's project server as a new client (`reconnect: false`), see
P1.

By hand:

- `docker compose exec ws-demo touch /workspace/repo/new.rs`: `data-entries` and the status bar
  count one more entry;
- a second tab takes the server over: the first one says that another client took over and does
  not reconnect. The server closes a session by closing its QUIC connection, whose code browsers
  do not expose: the page asks why with `POST /zed/ticket/status`, which now returns the
  `close_code` of the sessions it closed in the last minute;
- Zed desktop and the browser take the server from each other the same way: each one stops when
  the other takes over;
- `./dev.sh cut 10`: the client reconnects (`Reconnecting to …`, then `connected` again);
- `./dev.sh degrade`: write down `data-connected-ms`, then `./dev.sh restore`;
- Firefox and Safari.

`./dev.sh e2e` runs three more tests. It first runs `wt-client handshake`, and passes the number
of entries it counted to the tests (`ZED_WEB_E2E_ENTRIES`): the reference is the same scan, on the
same server.

- connection: after the pre-test, `data-connection` becomes `connected`, `data-worktree` `repo`,
  and `data-entries` the number `wt-client` counted;
- workers: once a background task ran, the page has two web workers at most, whatever the
  container's cores: the multithreaded client caps GPUI's workers at two (P2b.4), the
  single-threaded one starts none. The test prints both numbers;
- take-over: a second page takes the server over; the first one stops with the take-over reason,
  and the second one is still connected 5 s later.

### E16 — The project in the web client

The web client opens the workspace as a remote `Project`, as Zed desktop does, and shows it: a
project panel on the left (directories first, a click folds or unfolds one) and a file search at
the top, matched as the file finder matches (`fuzzy_nucleo`, at most 100 results, each keystroke
cancelling the search before). `?view=gallery` shows E13's component gallery instead.

The canvas draws them; the page reflects what they draw, for tests, in hidden lists, when its
address asks for it with `?reflect=1` (the tests do; a person using the client needs none of it):

- `#project-panel-rows`: the rows the panel draws (`data-path`, `data-dir`, `data-expanded`,
  `data-depth`, `data-top`), with the list's `data-left`, `data-width`, `data-row-height`, and
  `data-viewport-width`, GPUI's width of the window: positions are in GPUI's logical pixels,
  which the tests scale by the canvas's width in the page over this width;
- `#file-search-field`: where the field is (`data-left`, `data-top`, `data-width`,
  `data-height`, `data-viewport-width`);
- `#file-search-results`: the query (`data-query`), its number of results (`data-count`), and each
  result (`data-path`, `data-positions`).

Performance marks: `zed:worktree` (the worktree added), `zed:tree-complete` (its first scan
replicated, which `connected` now waits for), and, for each keystroke in the search,
`zed:finder-query` then `zed:finder-results` once the results are drawn.

By hand:

- `docker compose exec ws-demo touch /workspace/repo/new.rs`: the panel shows `new.rs`, and
  `data-entries` counts one more entry; `rm` takes both back;
- type `main` in the search: `src/main.rs` comes first;
- Firefox and Safari.

`./dev.sh e2e` runs two more tests, in `e2e/tests/project.spec.js`. The `e2e` service mounts the
workspace's volume (`ws-demo-code`), as `ws-demo` does:

- tree: the root is unfolded, directories come before files, a click on `src` shows
  `src/main.rs`; `/workspace/repo/nouveau.rs`, created by the test, appears in the panel and in
  `data-entries`, then goes once deleted;
- search: a click on the field, then `main` typed key by key: `src/main.rs` is the first result.

The `tests` service checks that `project`, `worktree`, `fs` and `fuzzy_nucleo` still compile for
wasm, with `script/cargo-web` (the web builds' patch of `lsp-types`).

### E17 — The editor in the web client

A click on a file in the panel, or Enter (or a click) in the search, opens it in Zed's editor,
right of the panel, one tab per open file. The file's grammar arrives with it: grammars are
WebAssembly modules of their own next to the client's (`script/build-web-grammars`, the 19
grammars that Zed ships, 0.89 MB with brotli), which the client downloads when a file of their
language first opens, checks against the SHA-256 that `boot.js` lists, and links into its memory
with tree-sitter's loader for the browser. The editor edits with the default keymap (several
cursors, undo, clipboard, input methods); Cmd-S (Ctrl-S on Linux) saves the file on the server.

The status bar shows `Restricted Mode` until the user trusts the workspace from its dialog:
until then, the server starts no language server for it. Once trusted, rust-analyzer starts on
the server, and its completions, diagnostics and hovers reach the editor.

The page reflects what the editor shows, a little after it changes (50 ms), with `?reflect=1`:

- `#editor`: the file (`data-path`), `data-dirty`, `data-language`, `data-highlighted` (its
  grammar loaded and its text parsed), `data-cursor` (`row:column`, from 1), `data-selections`,
  `data-lines`, `data-first-row`, `data-line-height`, where the editor is (`data-left`,
  `data-top`, `data-width`, `data-height`, `data-viewport-width`), `data-first-highlight-ms` (from
  the opening to the colored text drawn) and `data-last-reparse-ms` (from an edit to its parse);
- `#editor-lines`: the lines on screen (`data-row`, `data-text`, `data-highlights`: the
  highlight names of their tokens, such as `keyword,function`);
- `#editor-completions`: the completion menu (`data-visible`, and `data-label` per entry);
- `#editor-diagnostics`: the diagnostics on screen (`data-row`, `data-column`, `data-severity`,
  `data-message`);
- `#worktree-trust`: `data-state` (`restricted` or `trusted`), `data-asking`, and where the
  status bar's button and the dialog's `Trust Workspace` button are (`data-button`,
  `data-trust-button`: `left,top,width,height`, in GPUI's logical pixels).

Performance marks: `zed:buffer-opened` when a buffer opens, `zed:grammar-loaded:<name>` when a
grammar is linked, `zed:buffer-highlighted` once the colored text is drawn.

`./dev.sh e2e` runs two more tests, in `e2e/tests/editor.spec.js`, on `/workspace/repo/src/main.rs`:

- open, edit: the file opens from the panel, colored (`fn` a keyword, `greeting` a function);
  typing at the end of the file, accents included; two cursors on the first two lines, typing
  on both, then undo;
- complete, save: trust from the status bar, `text.le` completed by rust-analyzer with `len()`,
  Ctrl-S, and the file in the workspace's volume has the edit. rust-analyzer loads the standard
  library first: up to a few minutes on a cold project server.

Both undo their edits and save, and put the file back in any case: the project server outlives
the page and keeps its buffers, which a later client would otherwise open modified.

The module is over its size budget since E17 (7.84 MB with brotli): `ZED_WEB_SIZE_CHECK=report`
lets `./dev.sh e2e` and `./dev.sh perf web` serve it anyway, with a warning, until the module is
split. The `tests` service also checks that `editor`, `multi_buffer` and `workspace` compile for
wasm.

By hand: Firefox and Safari, a Markdown file with long lines (its soft wrap must not flicker
when it opens), and an input method (Japanese, Chinese) in the editor.

### E18 — Zed's workspace and the terminal in the web client

Once the session has the server's worktree, the web client opens Zed's workspace on the remote
project, as desktop opens one, and asks whether to trust a restricted project: panes with
closable tabs, docks, desktop's status bar (search, language servers, diagnostics, activity, then
the connection on the left; `Restricted Mode` until the workspace is trusted, language, cursor
position and vim's mode on the right), Zed's project panel (left dock: the web client's own
default, with AI off) and file finder (Cmd-P, Ctrl-P on Linux), Zed's dialogs drawn in the
window (closing a tab with unsaved changes asks first), `workspace::Save` (Cmd-S), and vim with
its setting (`vim_mode`). The browser has no database: Zed's state reads as a new profile's on
every load, and its key-value store lives in memory for the page.

Zed's terminal panel (Ctrl-`) opens terminals in the server's process server, over a process
stream of the WebTransport session. In a browser, a program copies into the clipboard (OSC 52)
only from a terminal that a person opened and that has the focus (64 KiB at most, without the
final line break), only `http` and `https` links open (`file://` ones are refused), and a link
whose shown text isn't its target (OSC 8) asks first; a toast tells the user each decision.

The page reflects, a little after they change (50 ms), with `?reflect=1`:

- E17's `#editor*` lists, for the workspace's active editor, and `#worktree-trust`, whose
  `data-asking` says whether the workspace's trust dialog is open (Enter trusts);
- `#workspace-panes`: one `li` per tab (`data-pane`, `data-title`, `data-path`, `data-active`,
  `data-dirty`), with `data-panes`, `data-active-pane` and `data-prompt` (a question is open);
- `#project-panel-rows`: the rows that Zed's panel drew (`data-path`, `data-dir`,
  `data-expanded`, `data-top`), with `data-left`, `data-row-height` and `data-viewport-width`;
- `#file-search-results`: the file finder's matches (`data-path`), with `data-open`,
  `data-query` and `data-count`;
- `#terminal`: the lines that the active terminal shows (`data-row`, `data-text`: its screen,
  never its history), with `data-title`, `data-cursor`, `data-columns`, `data-lines`, where its
  cells are (`data-left`, `data-top`, `data-cell-width`, `data-line-height`), and
  `data-notice`, what a policy last decided (`ClipboardCopied(5)`,
  `ClipboardRefused(NotFocused)`, `LinkRefused("file:///etc/passwd")`).

Performance marks: `zed:workspace-ready` once the workspace shows its project panel;
`zed:terminal-output` and `zed:terminal-drawn` for the first output after a key typed in the
terminal (its echo); `zed:terminal-watch` once the terminal shows the text that the page set in
`data-zed-terminal-watch` on its root element. The module exports `benchmarkTerminalParse(kind,
megabytes)`, the emulator's parse time on the calling thread.

`./dev.sh e2e` runs five more tests. `e2e/tests/workspace.spec.js`: the workspace starts, two
files in two tabs, Ctrl-S saves the modified one on the server, after which it closes without
asking; closing a modified tab asks first; and Escape answers that question, in Zed's own dialog.
`e2e/tests/terminal.spec.js`:
`echo`, `cargo build` in the demo project, Ctrl-C under `yes` followed by the next command
within a second; OSC 52 copied from the focused terminal and refused from another focus, an
OSC 8 link to `file://` refused. The E16 and E17 tests open files with Zed's panel and finder,
and trust with the workspace's dialog. The workspace asks about trust as it opens: the tests
answer first (`answerTrust` in `helpers.js`), staying restricted except where they trust. A
click in Zed's project panel opens a file and leaves the focus in the panel: the tests click in
the editor before typing. The `tests` service also checks that `terminal`, `terminal_view`,
`project_panel`, `file_finder`, `vim`, `language_tools` and `activity_indicator` compile for
wasm.

The module is 8.83 MB with brotli (`ZED_WEB_SIZE_CHECK=report`, as since E17).

By hand: Firefox and Safari (open, edit with completion, save, a terminal with `cargo build`,
`printf '\e]52;c;aGVsbG8K\a'` from a focused terminal, then Cmd-click an OSC 8 link), and an
input method in a terminal.

### P0 — Performance bench and native baseline

What Zed desktop is worth today in a remote workspace the size of buck2, per network profile: the
bar the web client must reach. `./dev.sh perf` drives its own workspace, apart from `ws-demo`:

| Service | Role |
| --- | --- |
| `perf-seed` | Runs once before `ws-perf`, as `dev`: fetches buck2 at the commit of the scenario (`git fetch --depth 1`), then its crates (`cargo fetch`). Does nothing once the volume holds them. |
| `ws-perf` | `serve` on port 4434 (UDP and TCP, the same port inside, since the allowed origins carry it), health on `127.0.0.1:8081`, workspace `/workspace/buck2`. Its image adds the nightly that buck2 pins (with `rust-src` and `llvm-tools-preview`) to that of `ws-demo`. |
| `netem-perf` | Shares the network of `ws-perf` and shapes what it sends, for the network profiles. |

They have the `perf` profile and a network of their own, and their own volumes:
`zed-web_ws-perf-code` (buck2), `zed-web_ws-perf-target` (its `target/`, which rust-analyzer fills
with build scripts and procedural macros) and `zed-web_ws-perf-home` (home of `dev`: the cargo
registry, the rust-analyzer the project server downloads). They use the same token as `ws-demo`.
`./dev.sh perf` never touches `ws-demo`, its volumes, or `netem`.

```sh
./dev.sh perf up                       # build, seed (a few minutes the first time), start
./dev.sh perf run                      # local profile, 3 passes
./dev.sh perf run --profile proche     # or lointain, degrade; --runs n
./dev.sh perf baseline                 # keep the last report as the local baseline
./dev.sh perf down                     # stop ws-perf and netem-perf, keep the volumes
```

rust-analyzer on buck2 takes several GB and every CPU while it indexes: start `ws-perf` to
measure, and stop it afterwards.

#### The client

The measures come from `project-benchmarks` (`crates/project_benchmarks`), a headless Zed: the same
`RemoteClient`, `Project` and languages as Zed desktop, with real executors, timed with `Instant`.
It connects over WebTransport like `zed-web://`: it reads the certificate hash from
`/zed/dev-info` and the token from `ZED_WEB_TOKEN`, never from its command line. `run` builds it
at the root of this checkout in `release-fast` with line tables only (never a dev build: the
client parses what it opens), or takes the binary in `ZED_PERF_TOOL`. Its other modes stay: a
project search, local or over SSH.

The scenario is `perf/buck2.toml`: the commit, the files to open, positions of completions,
definitions and hovers in that commit, and two searches. Every answer must contain what the
scenario expects, or the pass fails: a time measured on an empty answer is worthless. The commit
is checked against the server's repository.

A pass restarts `ws-perf` (no project server or rust-analyzer left, `target/` kept: the common case
today) and applies the profile. Then it connects and, as a user would, opens the file of the
readiness probe as soon as the tree is there, which starts rust-analyzer. Once rust-analyzer has
settled, on an idle server, it measures round trips, file opens, warm requests and searches. Times
are in milliseconds from the start of the connection when the name does not say otherwise:

| Measure | What it is |
| --- | --- |
| `connect` | Ticket, QUIC and WebTransport handshakes, project server started, protocol handshake |
| `tree` | Until the client holds the whole first scan of the worktree (`tree.entries` in the counts) |
| `first_completion` | The completion of the readiness probe, repeated until it answers anything |
| `language_server_started` | When the client first knows of rust-analyzer |
| `language_server_ready` | When rust-analyzer last reported work (its `$/progress`, which the status bar shows), once it has reported none for 5 s and the readiness probe answers with what it expects. Its `cargo check` for the diagnostics does not count: completions answer before it ends |
| `diagnostics_done` | When that `cargo check` ends (`rust-analyzer/flycheck`), nothing else under way for 5 s. What follows waits for it |
| `rtt` | 20 `Ping` requests: the effective round trip of the profile, through `serve`, the proxy and the project server |
| `open.<file>.text`, `open.<file>.parsed` | From `open_buffer` to its text, then to the end of its parse on the client (language set, syntax tree complete). 5 samples, the buffer released in between |
| `warm.<request>.<position>` | Completion, definition, hover: 5 warm-up requests, then 30 samples each |
| `search.<name>.first`, `search.<name>.done` | Project search: first result, end (files and matches in the counts). 3 samples |

The pass also records the work rust-analyzer reported (titles, start and end), and the memory of
`ws-perf` every 2 s (`./dev.sh perf memory`: RSS of each process, and the memory of the container
as `docker stats` counts it), with its peak and its median once rust-analyzer has settled.

`run` writes each pass in `perf/results/<date>-<profile>-<state>/pass-<n>.json` and its log, merges
them into `report.json` and prints the table: n, p50, p95, min, max, and the p50 of each pass, which
shows how much passes differ. Each pass carries the commits of the server and the client, the
rust-analyzer version, the commit of buck2, the profile, the Docker resources and the load of the
Mac. With `perf/baseline.json` (`./dev.sh perf baseline`), `run` fails if a p50 is more than 10 %
**and** 5 ms slower than the baseline: the absolute threshold keeps small values from failing on
noise. Results and baseline depend on the machine: git ignores them.

Options of `run`: `--state first-start` empties `target/` before each pass (rust-analyzer then
builds every build script and procedural macro of buck2, and checks the workspace: about 10 GB of
memory at the peak, 16 GB for Docker Desktop are safer), without comparing with the baseline;
`--state prewarmed` (P1) restarts `ws-perf` with `ZED_WEB_PREWARM=rust`, waits for `/readyz`, and
writes how long that took and the memory at rest next to each pass
(`pass-<n>-ready.txt`, `pass-<n>-memory-ready.txt`); `--state warm` (P1) restarts nothing and
measures a new client of the project server that the previous pass left, done with its work, as
after a restart of Zed or a reload of the page; `--samples n`; `--no-restart`, which since P1 also
finds the project server warm.

#### Network profiles

`./dev.sh perf net <profile>`, applied by `run` and removed after each pass. As for `degrade`, netem
only shapes what `ws-perf` sends, so the whole delay is one way. The queue holds 10,000 packets: with
the default 1,000, a long delay alone would drop packets whenever `ws-perf` sends at full speed
(`degrade` has no rate limit).

| Profile | netem |
| --- | --- |
| `local` | none |
| `proche` | 20 ms, 50 Mbit/s |
| `lointain` | 100 ms, 0.5 % loss, 20 Mbit/s |
| `degrade` | 300 ms, 5 % loss |

#### By hand with Zed desktop

```sh
./dev.sh perf info
ZED_WEB_TOKEN=$(cat docker/web-ide/zed-token) cargo run -- 'zed-web://localhost:4434/workspace/buck2?cert=<hash>'
```

Trust the worktree from the banner of the restricted mode: until then, the server starts no language
server (the tool does the same). Then check that what the tool measures matches what Zed shows: the
completion menu at the positions of the scenario, and the state of rust-analyzer in the status bar
(its indexing ends at `language_server_ready`, its `cargo check` at `diagnostics_done`).

The `docker exec` transport of Zed (E0) is not measured: it uploads a Linux build of Zed's server,
which a dev build of Zed on the Mac does not have. It would run the same proxy and project server
as WebTransport anyway.

### P1 — Warm project server

The workspace has one project server, `web-<8 hex digits>` (a hash of its path), which `serve`
owns: it starts it for the first client, or at launch with `ZED_WEB_PREWARM`, starts it again for
a new client if it died, and stops it when it stops. A new client (a restarted Zed, a reloaded
page, another browser) joins it as it is: worktree scanned, language servers running, unsaved
changes of the previous client kept. Only one session is active at a time, as in E7: the new
client takes over the previous one, which can no longer resume its session.

`curl -s localhost:8080/readyz` tells whether it is ready (200, or 503 before), in JSON: the PID of
the project server, the prewarm, and each language server with its state (`busy`, `quiet` for
less than 2 s, `ready`) and the titles of its work in progress. Ready means no language server
reports work, besides `cargo check`, for 2 s. `/healthz` stays the liveness of `serve`, which
`./dev.sh up` waits for.

Prewarm, off by default, so that rust-analyzer does not run during the tests of other jobs:

```sh
ZED_WEB_PREWARM=rust ./dev.sh up        # or `all`, or a list such as `rust,python`
watch -n1 'curl -s localhost:8080/readyz'
```

The project server then opens the workspace, trusts it, and opens one file of each language with
a language server, which starts rust-analyzer: it downloads it into the home volume the first
time, then indexes. The language servers take the settings of the container
(`/home/dev/.config/zed/settings.json`) until a client connects. A client whose own settings
change `lsp.rust-analyzer.initialization_options` or `binary` restarts rust-analyzer: put such
settings in the container's settings file.

Check that:

- Zed desktop, connected as in E5: note the PID of rust-analyzer
  (`docker compose exec ws-demo ps -o pid,rss,args -u dev`), quit Zed (Cmd-Q) and start it
  again: same PID, completions at once;
- the web client: reload the page, then open it in another browser: same PID of the project
  server in `/readyz`, same rust-analyzer;
- after a take-over, Zed's « Reconnect » opens the project again as a new client, on the same
  project server.

`./dev.sh e2e` runs two more tests: a reloaded page and a second browser context join the same
project server (its PID in `/readyz`) and the same worktree, with the entries that `wt-client`
counted.

### P3 — Startup of the web client

How long the web client takes from the navigation to a usable window, per network profile, from an
empty cache (cold) and from a warm one. `ws-perf` serves the web client too (`compose.web.yml`), and
the `e2e-perf` service loads it in headless Chromium **from the network of `ws-perf`**: what the
page downloads goes through the `eth0` that `netem-perf` shapes, unlike `e2e`, which shares the
loopback of `ws-demo`. The page loads from `http://127.0.0.1:4434`, a `socat` relay to `ws-perf`
on the service's own loopback (`e2e/perf/run.sh`): a page on loopback is a secure context, where
WebTransport works, and Chromium only asks secure origins for brotli, so from
`http://ws-perf:4434` it would download the module uncompressed. The project server is shared by
every load (P1): one load, not measured, warms it up first.

```sh
script/build-web --release                     # at the root of the repository
ZED_WEB_BUNDLE=<bundle> ./dev.sh perf up       # without ZED_WEB_BUNDLE: target/web/release
./dev.sh perf web                              # local profile, 3 passes
./dev.sh perf web --profile lointain           # or proche, degrade; --runs n
./dev.sh perf baseline-web                     # keep the last reports as the baseline
```

`perf web` refuses a `ws-perf` that serves no web client of this checkout. It first checks the
bundle against its size budget (below). Each pass launches Chromium on a new profile
(`launchPersistentContext`: a context of `browser.newContext()` is off the record, and Chromium
keeps no code cache for those) in the full Chromium's headless mode, loads the page (cold), waits
5 s for V8 to write its code cache, then loads it again in the same profile (warm). The page asks for the token, which the test types
from the `zed-token` secret.

The page and the web client mark each step of the startup on the performance timeline
(`zed:...`), and the test reads them with Navigation and Resource Timing. Times are in milliseconds
from the navigation, without the time the token form waited:

| Measure | What it is |
| --- | --- |
| `html` | The page is downloaded |
| `boot`, `dev_info`, `ticket` | `boot.js` runs, the connection details, the first ticket |
| `probe_session`, `pings`, `diagnostic` | The pre-test's session opened, its 5 round trips, its diagnostic |
| `module.request`, `module.first_byte`, `module.downloaded` | Resource Timing of the module (`.wasm`) |
| `module.compiled`, `module.instantiated` | `compileStreaming` done, wasm-bindgen initialized |
| `start`, `initialized`, `first_frame` | `start()` of the web client, fonts, settings and themes loaded, first frame drawn |
| `session`, `worktree` | The project session is up (`RemoteClient`), `AddWorktree` answered |
| `tree` | The whole tree received (`connected` in `#status`) |
| `usable` | The later of `first_frame` and `worktree` |
| `rtt.pretest` | The round trip time the pre-test measured |

The counts give the bytes of the module (`module.transfer_bytes`, 0 from the cache), the bytes of the
page, the HTTP connections the page used (from the DevTools protocol: through the relay, a new
connection takes no time), and the entries of the tree. Each load also records Blink's code cache
events from a trace (`code_cache_hit` and `code_cache_written` in `meta`): `v8.wasm.moduleCacheHit`
says that V8 took the module from its code cache. The raw timeline of each load
(`pass-<n>-<state>.timeline.json`) adds the long animation frames and the trace's events.
`ZED_WEB_PERF_NETLOG=1` keeps Chromium's network log of each pass, and `ZED_WEB_PERF_WASM_DETAIL=1`
traces V8's compilation function by function (it slows the startup down).

`perf web` writes `perf/results/<date>-web-<profile>/pass-<n>-<cold|warm>.json` (and the raw
timeline of each load), then merges each state with `project-benchmarks report` into
`report-cold.json` and `report-warm.json`, compared with `perf/baseline-web-<state>.json` when it
exists. `project-benchmarks` comes from `ZED_PERF_TOOL` or is built here, as for `perf run`.

Who measures what: Chromium headless in a container draws with SwiftShader (`?backend=webgl`), so
its times of CPU are not Chrome's on the Mac: its first frame from a cold cache waits about 700 ms
for SwiftShader to compile the shaders, and the first script of a new Chromium sometimes runs 300
to 500 ms after it arrived. Its network times are those of the profile. Its V8 (Chromium 153) does
write and use the code cache within the 5 s.

#### Size budget

`crates/zed_web/size-budget.toml` bounds the module as browsers download it, compressed with
brotli: `budget` (what the cold start can afford, see the file) and `reference` (its size when the
file last changed, with `growth` allowed on top). `script/build-web --release` fails past either one
and prints what the module is made of; `./dev.sh e2e` and `./dev.sh perf web` check the bundle they
serve the same way (`script/web-size check`). `script/web-size breakdown <bundle> <module>` prints the
sections, the embedded assets and the code by crate. The image's `builder` has neither
`wasm-bindgen-cli` nor `binaryen` (E26): the check stays where the bundle is built.

#### By hand: Chrome and Safari on the Mac

Against a local server, without a network profile, from the root of the repository:

```sh
script/build-web --release
cargo run -p remote_server --bin remote-server -- serve --listen 127.0.0.1:4482 \
  --health-listen 127.0.0.1:8482 --workspace <directory> --www target/web/release \
  --self-signed --auth none
```

Open `http://127.0.0.1:4482/` (not `localhost`, whose QUIC Chrome may send to `::1`). In the
console, `performance.getEntriesByType("mark")` lists the steps of the startup and
`document.getElementById("status").dataset` the pre-test and the connection.

- Chrome: DevTools, Performance, record a reload (the "Disable cache" box of the Network panel
  unchecked). On the first load, a worker track shows "Compiled Wasm module", then "Cached Wasm
  module" a few seconds later; on the next load, "Wasm module cache hit" instead of a compilation.
  `chrome://histograms/V8.WasmCodeCaching` counts the hits (1) and misses (0).
- Safari (Settings, Advanced, "Show features for web developers"): cold, Develop, Empty Caches,
  then reload with the Timelines tab of Web Inspector recording; warm, reload without emptying the
  caches. The Network tab tells whether the module came from the cache. Safari keeps no compiled
  WebAssembly across page loads: a warm load still compiles the module, without downloading it.

## Build caches

Builds reuse three caches, shared by every checkout of the repository since the sources are
always mounted or copied at `/src`:

| Cache | Holds | Size |
| --- | --- | --- |
| BuildKit cache mounts (`zed-web-target-<arch>`, cargo registry and git) | `target/` of the image build, crates downloaded by cargo | about 20 GB |
| Volume `zed-web_tests-target` | `target/` of `./dev.sh test` (dev profile) | about 27 GB |
| Volumes `zed-web_cargo-registry`, `zed-web_cargo-git` | crates downloaded for the tests | about 1.3 GB |

`./dev.sh reset` keeps them and only deletes the workspace (`zed-web_ws-demo-code`,
`zed-web_ws-demo-home`). To reclaim the space of old image layers without losing them:

```sh
docker builder prune --filter 'type!=exec.cachemount'
```

To delete them for good: `docker volume rm zed-web_tests-target zed-web_cargo-registry
zed-web_cargo-git` and `docker builder prune --filter type=exec.cachemount` (the latter also
empties the cache mounts of other projects).

## macOS notes

- Docker Desktop and OrbStack publish port 4433 over both UDP and TCP. If a VPN or a firewall
  blocks local UDP, `./dev.sh probe` passes (internal Docker network) but Zed and the browser
  stay stuck at "connecting".
- The test page is served over HTTP: `http://localhost` is a secure context, which is enough for
  WebTransport. The self-signed certificate is never installed in the keychain.
- `init: true` is required: the server starts processes that must be reaped by a real PID 1.
