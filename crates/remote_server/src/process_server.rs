//! The terminals of the project server: programs on pseudo-terminals, opened by a request on the
//! control stream and reached through a process stream each. A terminal outlives the streams
//! attached to it, and the client that opened it, until it has been detached for too long.

mod attachment;
mod environment;
mod process;
mod pty;

use std::{
    os::unix::{fs::PermissionsExt as _, net::UnixListener},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, Entity, Task};
use gpui_tokio::Tokio;
use nix::sys::signal::Signal;
use parking_lot::Mutex;
use project::{ProjectEnvironment, WorktreeId, worktree_store::WorktreeStore};
use remote::command::RemoteCommand;
use rpc::proto;
use settings::{Settings as _, SettingsLocation};
use terminal::terminal_settings::TerminalSettings;
use util::rel_path::RelPath;
use uuid::Uuid;

use process::Process;
use pty::PtySize;

/// Running terminals, beyond which opening one fails.
const MAX_RUNNING_TERMINALS: usize = 32;
/// Read by the server to bound how long a terminal runs without an attachment.
const DETACHED_TIMEOUT_ENV_VAR: &str = "ZED_REMOTE_SERVER_TERMINAL_DETACHED_SECS";
const DEFAULT_DETACHED_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long the final screen and exit status of a terminal can still be attached to.
const EXITED_RETENTION: Duration = Duration::from_secs(5 * 60);
/// Between the hangup of a terminal and its kill, for programs that ignore the hangup.
const KILL_DELAY: Duration = Duration::from_secs(5);
/// Between the hangup of every terminal and their kill, when the server quits, within the time
/// the app gives to quit handlers.
const SHUTDOWN_KILL_DELAY: Duration = Duration::from_millis(100);
/// Read by the server to bound the memory of all terminals, in MiB.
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

type OpenResult = Result<proto::TerminalOpenResponse, Arc<anyhow::Error>>;

pub(crate) struct ProcessServer {
    processes: Mutex<HashMap<Uuid, Arc<Process>>>,
    /// Terminals being opened, so that a request repeated meanwhile waits for the same one.
    opening: Mutex<HashMap<Uuid, Shared<Task<OpenResult>>>>,
    next_attachment_id: AtomicU64,
    detached_timeout: Duration,
    /// Bounds the memory that all terminals can take for their clients, their logs and mirrors.
    memory_budget: usize,
}

impl ProcessServer {
    pub(crate) fn new() -> Self {
        let detached_timeout = std::env::var(DETACHED_TIMEOUT_ENV_VAR)
            .ok()
            .and_then(|seconds| seconds.parse().ok())
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_DETACHED_TIMEOUT);
        let memory_budget_mb = std::env::var(MEMORY_BUDGET_ENV_VAR)
            .ok()
            .and_then(|megabytes| megabytes.parse::<u64>().ok())
            .unwrap_or(DEFAULT_MEMORY_BUDGET_MB);
        Self {
            processes: Mutex::default(),
            opening: Mutex::default(),
            next_attachment_id: AtomicU64::new(1),
            detached_timeout,
            memory_budget: (memory_budget_mb as usize).saturating_mul(1024 * 1024),
        }
    }

    fn process(&self, id: Uuid) -> Option<Arc<Process>> {
        self.processes.lock().get(&id).cloned()
    }

    fn next_attachment_id(&self) -> u64 {
        self.next_attachment_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Opens the terminal `request.terminal_id`, or finds it if it is open already.
    pub(crate) fn open(
        self: &Arc<Self>,
        request: proto::TerminalOpen,
        environment: &Entity<ProjectEnvironment>,
        worktree_store: &Entity<WorktreeStore>,
        cx: &mut App,
    ) -> Shared<Task<OpenResult>> {
        let Ok(id) = Uuid::parse_str(&request.terminal_id) else {
            return Task::ready(Err(Arc::new(anyhow!(
                "invalid terminal id {:?}",
                request.terminal_id
            ))))
            .shared();
        };
        if let Some(process) = self.process(id) {
            return Task::ready(Ok(process.open_response(false))).shared();
        }
        if let Some(opening) = self.opening.lock().get(&id) {
            return opening.clone();
        }
        let task = match self.start(id, request, environment, worktree_store, cx) {
            Ok(task) => task.shared(),
            Err(error) => return Task::ready(Err(Arc::new(error))).shared(),
        };
        self.opening.lock().insert(id, task.clone());
        task
    }

    fn start(
        self: &Arc<Self>,
        id: Uuid,
        request: proto::TerminalOpen,
        environment: &Entity<ProjectEnvironment>,
        worktree_store: &Entity<WorktreeStore>,
        cx: &mut App,
    ) -> Result<Task<OpenResult>> {
        anyhow::ensure!(
            request.pty,
            "terminals without a pseudo-terminal are not supported yet"
        );
        proto::TerminalKind::try_from(request.kind)
            .map_err(|_| anyhow!("unknown terminal kind {}", request.kind))?;
        {
            let running = self
                .processes
                .lock()
                .values()
                .filter(|process| !process.has_exited())
                .count();
            let opening = self.opening.lock().len();
            anyhow::ensure!(
                running + opening < MAX_RUNNING_TERMINALS,
                "too many terminals: {MAX_RUNNING_TERMINALS} are running already"
            );
        }

        let worktree_id = request.worktree_id.map(WorktreeId::from_proto);
        let shell = TerminalSettings::get(
            worktree_id.map(|worktree_id| SettingsLocation {
                worktree_id,
                path: RelPath::empty(),
            }),
            cx,
        )
        .shell
        .clone();
        let program = environment::terminal_program(
            request.program,
            request.args,
            &shell,
            crate::web_server::login_shell,
        )?;
        let worktree_root = worktree_store
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .map(|worktree| worktree.read(cx).abs_path());
        let cwd = environment::terminal_cwd(
            request.cwd.as_deref(),
            worktree_root.as_deref(),
            paths::home_dir(),
        )?;
        let size = clamp_size(request.size.as_ref());
        self.make_room(Process::memory_capacity_for(size, HISTORY_LIMIT))?;
        let version = release_channel::AppVersion::global(cx);
        let base_environment = environment.update(cx, |environment, cx| {
            environment.local_directory_environment(&shell, cwd.clone().into(), cx)
        });

        let this = self.clone();
        Ok(cx.spawn(async move |cx| {
            let started = async {
                let base_environment = base_environment.await;
                if base_environment.is_none() {
                    log::warn!("terminal {id}: no environment for {cwd:?}, using the server's own");
                }
                let command = RemoteCommand {
                    env: environment::terminal_environment(
                        base_environment,
                        std::env::vars_os().filter_map(|(name, value)| {
                            Some((name.into_string().ok()?, value.into_string().ok()?))
                        }),
                        request.env,
                        &cwd,
                        &id.to_string(),
                        &version,
                    ),
                    program: program.program,
                    args: program.args,
                    working_dir: Some(cwd.to_string_lossy().into_owned()),
                };
                cx.background_spawn(async move {
                    Process::start(
                        id,
                        &command,
                        program.arg0.as_deref(),
                        &cwd,
                        size,
                        HISTORY_LIMIT,
                    )
                })
                .await
            }
            .await;
            this.opening.lock().remove(&id);
            let process = started.map_err(Arc::new)?;
            log::info!(
                "terminal {id} started {:?} with PID {}",
                process.program,
                process.pid
            );
            this.processes.lock().insert(id, process.clone());
            Ok(process.open_response(true))
        }))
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

    /// Accepts process streams on `listener`, and frees terminals in time.
    pub(crate) fn listen(self: &Arc<Self>, listener: UnixListener, cx: &mut App) -> Result<()> {
        let handle = Tokio::handle(cx);
        let listener = {
            let _guard = handle.enter();
            listener.set_nonblocking(true)?;
            tokio::net::UnixListener::from_std(listener)?
        };
        handle.spawn(self.clone().accept_connections(listener));
        handle.spawn(self.clone().reap_periodically());
        let this = self.clone();
        cx.on_app_quit(move |cx| {
            let this = this.clone();
            let executor = cx.background_executor().clone();
            async move {
                this.hang_up_all();
                executor.timer(SHUTDOWN_KILL_DELAY).await;
                this.kill_all();
            }
        })
        .detach();
        Ok(())
    }

    async fn accept_connections(self: Arc<Self>, listener: tokio::net::UnixListener) {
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

    async fn reap_periodically(self: Arc<Self>) {
        let period =
            (self.detached_timeout / 4).clamp(Duration::from_millis(100), Duration::from_secs(10));
        let mut interval = tokio::time::interval(period);
        loop {
            interval.tick().await;
            self.reap(Instant::now());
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

/// Binds the process socket, which only the user running the server may use.
pub(crate) fn bind(path: &Path) -> Result<UnixListener> {
    let listener =
        UnixListener::bind(path).with_context(|| format!("binding the process socket {path:?}"))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restricting the process socket {path:?}"))?;
    Ok(listener)
}

/// The requested size within bounds, or a default size.
fn clamp_size(size: Option<&proto::TerminalSize>) -> PtySize {
    let Some(size) = size else {
        return DEFAULT_SIZE;
    };
    let clamp = |value: u32, min: u32, max: u32| value.clamp(min, max) as u16;
    PtySize {
        cols: clamp(size.cols, MIN_COLS, MAX_COLS),
        rows: clamp(size.rows, 1, MAX_ROWS),
        cell_width: clamp(size.cell_width, 0, MAX_CELL_PIXELS),
        cell_height: clamp(size.cell_height, 0, MAX_CELL_PIXELS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_clamped() {
        assert_eq!(clamp_size(None), DEFAULT_SIZE);
        assert_eq!(
            clamp_size(Some(&proto::TerminalSize {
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
            clamp_size(Some(&proto::TerminalSize {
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
