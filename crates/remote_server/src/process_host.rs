//! The process host of a project server: a process of its own that runs the terminals of the
//! project on pseudo-terminals, and keeps them while the project server quits or is replaced.
//!
//! A client that quits sends `ShutdownRemoteServer`, and a new client replaces the project
//! server, whose state it cannot take over. Neither must end the terminals, which the client
//! finds again by their id. So the project server only works out what a terminal runs, with
//! the environment and settings of the project, and asks its process host to start it. The host
//! accepts the process streams that `serve` relays, and lives as long as it has terminals.

mod attachment;
pub(crate) mod control;
mod process;
pub(crate) mod pty;

use std::{
    os::unix::{
        fs::{MetadataExt as _, PermissionsExt as _},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use collections::HashMap;
use nix::sys::signal::Signal;
use parking_lot::Mutex;
use rpc::proto;
use uuid::Uuid;

use control::{HostRequest, HostResponse, OpenedTerminal, SpawnRequest};
use process::Process;
use pty::PtySize;

/// Running terminals, beyond which opening one fails.
const MAX_RUNNING_TERMINALS: usize = 32;
/// Read by the host to bound how long a terminal runs without an attachment.
const DETACHED_TIMEOUT_ENV_VAR: &str = "ZED_REMOTE_SERVER_TERMINAL_DETACHED_SECS";
const DEFAULT_DETACHED_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long the final screen and exit status of a terminal can still be attached to.
const EXITED_RETENTION: Duration = Duration::from_secs(5 * 60);
/// Read by the host to bound how long it runs without any terminal.
const IDLE_TIMEOUT_ENV_VAR: &str = "ZED_REMOTE_SERVER_PROCESS_HOST_IDLE_SECS";
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Between the hangup of a terminal and its kill, for programs that ignore the hangup.
const KILL_DELAY: Duration = Duration::from_secs(5);
/// Between the hangup of every terminal and their kill, when nothing can reach the host
/// anymore.
const ORPHANED_KILL_DELAY: Duration = Duration::from_secs(1);
/// Read by the host to bound the memory of all terminals, in MiB.
const MEMORY_BUDGET_ENV_VAR: &str = "ZED_REMOTE_SERVER_TERMINAL_MEMORY_MB";
const DEFAULT_MEMORY_BUDGET_MB: u64 = 512;
/// The history of a terminal, as local terminals keep by default.
const HISTORY_LIMIT: usize = 10_000;
/// The history that terminals keep at least when memory runs short.
const MIN_HISTORY_LIMIT: usize = 100;

const DEFAULT_SIZE: PtySize = PtySize {
    cols: 80,
    rows: 24,
    cell_width: 0,
    cell_height: 0,
};
const MIN_COLS: u32 = 2;
/// The memory of a terminal grows with its width.
const MAX_COLS: u32 = 1024;
const MAX_ROWS: u32 = 512;
const MAX_CELL_PIXELS: u32 = 8192;

/// The socket on which the process host of the project server `identifier` takes requests.
pub(crate) fn host_socket_path(identifier: &str) -> PathBuf {
    paths::remote_server_state_dir()
        .join(identifier)
        .join("host.sock")
}

fn host_log_path(identifier: &str) -> PathBuf {
    paths::logs_dir().join(format!("process-host-{identifier}.log"))
}

/// Runs the process host of the project server `identifier` until it has had no terminal for a
/// while, or until nothing can reach it anymore.
pub fn execute_process_host(identifier: String) -> Result<()> {
    let host_socket = host_socket_path(&identifier);
    let process_socket = crate::process_socket_path(&identifier);
    if let Some(directory) = host_socket.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("creating the directory {directory:?}"))?;
    }
    crate::init_logging_process_host(&host_log_path(&identifier))?;
    log::info!(
        "process host of {identifier:?} starting with PID {}",
        std::process::id()
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("process-host")
        .build()
        .context("starting the runtime of the process host")?;
    let result = runtime.block_on(async {
        let Some(host_listener) = bind_unless_served(&host_socket)? else {
            log::info!("another process host serves {host_socket:?}: exiting");
            return Ok(());
        };
        // An earlier process host, or the project server of an earlier version, may have left
        // it behind.
        std::fs::remove_file(&process_socket).ok();
        let process_listener = bind(&process_socket)?;
        let sockets = [
            BoundSocket::new(host_socket.clone())?,
            BoundSocket::new(process_socket.clone())?,
        ];
        let host = Arc::new(ProcessHost::new());
        host.run(host_listener, process_listener, &sockets).await;
        for socket in &sockets {
            socket.remove();
        }
        anyhow::Ok(())
    });
    log::info!("process host of {identifier:?} exiting");
    // The threads of terminals that are still being killed must not hold the exit.
    runtime.shutdown_timeout(Duration::from_millis(100));
    result
}

/// Binds `path` for the user running the host only, unless another process host serves it.
fn bind_unless_served(path: &Path) -> Result<Option<UnixListener>> {
    match bind(path) {
        Ok(listener) => Ok(Some(listener)),
        Err(error) => {
            if std::os::unix::net::UnixStream::connect(path).is_ok() {
                return Ok(None);
            }
            log::info!("replacing the stale socket {path:?}: {error:#}");
            std::fs::remove_file(path).with_context(|| format!("removing {path:?}"))?;
            bind(path).map(Some)
        }
    }
}

/// Binds a socket that only the user running the host may use.
fn bind(path: &Path) -> Result<UnixListener> {
    let listener =
        UnixListener::bind(path).with_context(|| format!("binding the socket {path:?}"))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restricting the socket {path:?}"))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// A socket file that this host created, told apart from one that replaced it.
struct BoundSocket {
    path: PathBuf,
    inode: (u64, u64),
}

impl BoundSocket {
    fn new(path: PathBuf) -> Result<Self> {
        let metadata = std::fs::metadata(&path).with_context(|| format!("reading {path:?}"))?;
        Ok(Self {
            path,
            inode: (metadata.dev(), metadata.ino()),
        })
    }

    fn is_ours(&self) -> bool {
        std::fs::metadata(&self.path)
            .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == self.inode)
    }

    fn remove(&self) {
        if self.is_ours() {
            std::fs::remove_file(&self.path).ok();
        }
    }
}

pub(crate) struct ProcessHost {
    processes: Mutex<HashMap<Uuid, Arc<Process>>>,
    /// Starts one terminal at a time, so that two requests for the same id start it once.
    spawn_lock: tokio::sync::Mutex<()>,
    next_attachment_id: AtomicU64,
    detached_timeout: Duration,
    idle_timeout: Duration,
    /// Bounds the memory that all terminals can take for their clients, their logs and mirrors.
    memory_budget: usize,
}

fn duration_from_env(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|seconds| seconds.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(default)
}

impl ProcessHost {
    fn new() -> Self {
        let memory_budget_mb = std::env::var(MEMORY_BUDGET_ENV_VAR)
            .ok()
            .and_then(|megabytes| megabytes.parse::<u64>().ok())
            .unwrap_or(DEFAULT_MEMORY_BUDGET_MB);
        Self {
            processes: Mutex::default(),
            spawn_lock: tokio::sync::Mutex::new(()),
            next_attachment_id: AtomicU64::new(1),
            detached_timeout: duration_from_env(DETACHED_TIMEOUT_ENV_VAR, DEFAULT_DETACHED_TIMEOUT),
            idle_timeout: duration_from_env(IDLE_TIMEOUT_ENV_VAR, DEFAULT_IDLE_TIMEOUT),
            memory_budget: (memory_budget_mb as usize).saturating_mul(1024 * 1024),
        }
    }

    fn process(&self, id: Uuid) -> Option<Arc<Process>> {
        self.processes.lock().get(&id).cloned()
    }

    fn next_attachment_id(&self) -> u64 {
        self.next_attachment_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Serves requests and process streams until the host has had no terminal for its idle
    /// timeout, or until its sockets are gone.
    async fn run(
        self: &Arc<Self>,
        host_listener: UnixListener,
        process_listener: UnixListener,
        sockets: &[BoundSocket],
    ) {
        let (host_listener, process_listener) = match (
            tokio::net::UnixListener::from_std(host_listener),
            tokio::net::UnixListener::from_std(process_listener),
        ) {
            (Ok(host_listener), Ok(process_listener)) => (host_listener, process_listener),
            (Err(error), _) | (_, Err(error)) => {
                log::error!("listening on the sockets of the process host: {error}");
                return;
            }
        };
        let requests = tokio::spawn(self.clone().accept_requests(host_listener));
        let streams = tokio::spawn(self.clone().accept_streams(process_listener));

        let period =
            (self.detached_timeout / 4).clamp(Duration::from_millis(100), Duration::from_secs(10));
        let mut interval = tokio::time::interval(period);
        let mut idle_since = Some(Instant::now());
        loop {
            interval.tick().await;
            let now = Instant::now();
            self.reap(now);
            if !sockets.iter().all(BoundSocket::is_ours) {
                log::warn!("the sockets of the process host were removed: ending its terminals");
                self.hang_up_all();
                tokio::time::sleep(ORPHANED_KILL_DELAY).await;
                self.kill_all();
                break;
            }
            if self.processes.lock().is_empty() {
                let idle_since = *idle_since.get_or_insert(now);
                if now.duration_since(idle_since) >= self.idle_timeout {
                    log::info!("no terminal for {:?}", self.idle_timeout);
                    break;
                }
            } else {
                idle_since = None;
            }
        }
        requests.abort();
        streams.abort();
    }

    async fn accept_requests(self: Arc<Self>, listener: tokio::net::UnixListener) {
        let uid = nix::unistd::getuid().as_raw();
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    log::error!("accepting a process host request: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            match stream.peer_cred() {
                Ok(credentials) if credentials.uid() == uid => {}
                credentials => {
                    log::warn!("refused a process host request from {credentials:?}");
                    continue;
                }
            }
            let this = self.clone();
            tokio::spawn(async move {
                if let Err(error) = this.serve_request(stream).await {
                    log::warn!("process host request failed: {error:#}");
                }
            });
        }
    }

    async fn serve_request(&self, mut stream: tokio::net::UnixStream) -> Result<()> {
        let request = control::read_message::<HostRequest>(&mut stream).await?;
        let response = if request.version != *crate::VERSION {
            HostResponse::Failed(format!(
                "the terminals are kept by a process host of version {}, not {}",
                *crate::VERSION,
                request.version
            ))
        } else {
            match request.body {
                HostRequest::Find { terminal_id } => match parse_id(&terminal_id) {
                    Ok(id) => match self.process(id) {
                        Some(process) => HostResponse::Opened(process.opened(false)),
                        None => HostResponse::NotFound,
                    },
                    Err(error) => HostResponse::Failed(format!("{error:#}")),
                },
                HostRequest::Spawn(request) => match self.spawn(request).await {
                    Ok(opened) => HostResponse::Opened(opened),
                    Err(error) => HostResponse::Failed(format!("{error:#}")),
                },
            }
        };
        control::write_message(&mut stream, &response).await
    }

    /// Starts the terminal of `request`, unless it runs already.
    async fn spawn(&self, request: SpawnRequest) -> Result<OpenedTerminal> {
        let id = parse_id(&request.terminal_id)?;
        let _spawning = self.spawn_lock.lock().await;
        if let Some(process) = self.process(id) {
            return Ok(process.opened(false));
        }
        {
            let running = self
                .processes
                .lock()
                .values()
                .filter(|process| !process.has_exited())
                .count();
            anyhow::ensure!(
                running < MAX_RUNNING_TERMINALS,
                "too many terminals: {MAX_RUNNING_TERMINALS} are running already"
            );
        }
        let size = clamp_size(request.size);
        self.make_room(Process::memory_capacity_for(size, HISTORY_LIMIT))?;
        let process = tokio::task::spawn_blocking(move || {
            Process::start(
                id,
                &request.command,
                request.arg0.as_deref(),
                &request.cwd,
                size,
                HISTORY_LIMIT,
            )
        })
        .await
        .context("starting a terminal")??;
        log::info!(
            "terminal {id} started {:?} with PID {}",
            process.program,
            process.pid
        );
        self.processes.lock().insert(id, process.clone());
        Ok(process.opened(true))
    }

    /// Makes room for a terminal of `needed` bytes within the budget: frees the terminals that
    /// exited, then shortens the history of the largest detached ones.
    fn make_room(&self, needed: usize) -> Result<()> {
        let mut processes = self.processes.lock();
        let total = |processes: &HashMap<Uuid, Arc<Process>>| {
            processes
                .values()
                .map(|process| process.memory_capacity())
                .sum::<usize>()
        };
        if total(&processes) + needed <= self.memory_budget {
            return Ok(());
        }
        processes.retain(|id, process| {
            if !process.has_exited() {
                return true;
            }
            log::info!("terminal {id} freed early, for the memory of another terminal");
            process.release();
            false
        });
        let mut detached = processes
            .values()
            .filter(|process| process.is_detached())
            .cloned()
            .collect::<Vec<_>>();
        detached.sort_by_key(|process| std::cmp::Reverse(process.memory_capacity()));
        for process in detached {
            if total(&processes) + needed <= self.memory_budget {
                break;
            }
            shorten_history(&process, || total(&processes) + needed > self.memory_budget);
        }
        anyhow::ensure!(
            total(&processes) + needed <= self.memory_budget,
            "not enough memory for another terminal: the terminals already take {} MiB of the \
             {} MiB budget",
            total(&processes) / (1024 * 1024),
            self.memory_budget / (1024 * 1024)
        );
        Ok(())
    }

    /// Resizes `process`, shortening its history when a wider terminal exceeds the budget.
    fn resize(&self, process: &Process, size: PtySize) {
        if let Err(error) = process.resize(size) {
            log::warn!("terminal {}: {error:#}", process.id);
            return;
        }
        let processes = self.processes.lock();
        let total = || {
            processes
                .values()
                .map(|process| process.memory_capacity())
                .sum::<usize>()
        };
        shorten_history(process, || total() > self.memory_budget);
    }

    async fn accept_streams(self: Arc<Self>, listener: tokio::net::UnixListener) {
        let uid = nix::unistd::getuid().as_raw();
        loop {
            let stream = match listener.accept().await {
                Ok((stream, _)) => stream,
                Err(error) => {
                    log::error!("accepting a process stream: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            match stream.peer_cred() {
                Ok(credentials) if credentials.uid() == uid => {}
                credentials => {
                    log::warn!("refused a process stream from {credentials:?}");
                    continue;
                }
            }
            tokio::spawn({
                let this = self.clone();
                async move {
                    if let Err(error) = attachment::serve(this, stream).await {
                        log::warn!("process stream failed: {error:#}");
                    }
                }
            });
        }
    }

    /// Hangs up terminals detached for too long, kills those that survive the hangup, and frees
    /// those that exited long ago.
    fn reap(&self, now: Instant) {
        self.processes.lock().retain(|id, process| {
            let mut state = process.state.lock();
            if let Some(exited_at) = state.exited_at {
                if now.duration_since(exited_at) < EXITED_RETENTION {
                    return true;
                }
                drop(state);
                log::info!("terminal {id} freed");
                process.release();
                return false;
            }
            let Some(detached_since) = state.detached_since else {
                return true;
            };
            if now.duration_since(detached_since) < self.detached_timeout {
                return true;
            }
            let signal = match state.hangup_sent_at {
                None => {
                    state.hangup_sent_at = Some(now);
                    Signal::SIGHUP
                }
                Some(hangup_sent_at) if now.duration_since(hangup_sent_at) >= KILL_DELAY => {
                    Signal::SIGKILL
                }
                Some(_) => return true,
            };
            drop(state);
            log::info!("terminal {id} detached for too long: sending {signal}");
            if let Err(error) = process.signal(signal, proto::terminal_signal::Target::Shell) {
                log::warn!("terminal {id}: {error:#}");
            }
            true
        });
    }

    fn hang_up_all(&self) {
        for process in self.processes.lock().values() {
            if let Some(attachment) = &process.state.lock().attachment {
                attachment.close(proto::terminal_closed::Reason::Shutdown);
            }
            process
                .signal(Signal::SIGHUP, proto::terminal_signal::Target::Shell)
                .ok();
        }
    }

    fn kill_all(&self) {
        for process in self.processes.lock().values() {
            process
                .signal(Signal::SIGKILL, proto::terminal_signal::Target::Shell)
                .ok();
        }
    }
}

fn parse_id(terminal_id: &str) -> Result<Uuid> {
    Uuid::parse_str(terminal_id).with_context(|| format!("invalid terminal id {terminal_id:?}"))
}

/// Halves the history of `process` while `over_budget`, down to a minimum.
fn shorten_history(process: &Process, over_budget: impl Fn() -> bool) {
    while over_budget() {
        let history_limit = process.history_limit();
        if history_limit <= MIN_HISTORY_LIMIT {
            return;
        }
        let shorter = (history_limit / 2).max(MIN_HISTORY_LIMIT);
        log::info!(
            "terminal {}: history shortened to {shorter} lines for memory",
            process.id
        );
        process.set_history_limit(shorter);
    }
}

/// The size a client requested, within bounds.
fn clamp_size(size: PtySize) -> PtySize {
    let clamp = |value: u16, min: u32, max: u32| (value as u32).clamp(min, max) as u16;
    PtySize {
        cols: clamp(size.cols, MIN_COLS, MAX_COLS),
        rows: clamp(size.rows, 1, MAX_ROWS),
        cell_width: clamp(size.cell_width, 0, MAX_CELL_PIXELS),
        cell_height: clamp(size.cell_height, 0, MAX_CELL_PIXELS),
    }
}

/// The size a client sent on a process stream, within bounds, or a default size.
pub(crate) fn size_from_proto(size: Option<&proto::TerminalSize>) -> PtySize {
    let Some(size) = size else {
        return DEFAULT_SIZE;
    };
    let to_u16 = |value: u32| value.min(u16::MAX as u32) as u16;
    clamp_size(PtySize {
        cols: to_u16(size.cols),
        rows: to_u16(size.rows),
        cell_width: to_u16(size.cell_width),
        cell_height: to_u16(size.cell_height),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_clamped() {
        assert_eq!(size_from_proto(None), DEFAULT_SIZE);
        assert_eq!(
            size_from_proto(Some(&proto::TerminalSize {
                cols: 100_000,
                rows: 0,
                cell_width: 9,
                cell_height: u32::MAX,
            })),
            PtySize {
                cols: 1024,
                rows: 1,
                cell_width: 9,
                cell_height: 8192,
            }
        );
        assert_eq!(
            size_from_proto(Some(&proto::TerminalSize {
                cols: 1,
                rows: 40,
                cell_width: 0,
                cell_height: 0,
            })),
            PtySize {
                cols: 2,
                rows: 40,
                cell_width: 0,
                cell_height: 0,
            }
        );
    }
}
