//! The terminals of the project server, opened by a request on the control stream. The project
//! server works out what each terminal runs, with the environment and settings of the project,
//! and its process host (`process_host`) runs it, so that terminals outlive the project server.

mod environment;

use std::{
    io,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, AsyncApp, Entity, Task};
use gpui_tokio::Tokio;
use parking_lot::Mutex;
use project::{ProjectEnvironment, WorktreeId, worktree_store::WorktreeStore};
use remote::command::RemoteCommand;
use rpc::proto;
use settings::{Settings as _, SettingsLocation};
use terminal::terminal_settings::TerminalSettings;
use util::rel_path::RelPath;
use uuid::Uuid;

use crate::process_host::{
    self,
    control::{self, CloseOutcome, HostRequest, HostResponse, OpenedTerminal, SpawnRequest},
};

/// How long a process host that was just started may take to listen.
const HOST_START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a project server that quits waits for its process host to hear that the client
/// left.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(1);
const HOST_START_POLL_INTERVAL: Duration = Duration::from_millis(20);

type OpenResult = Result<proto::TerminalOpenResponse, Arc<anyhow::Error>>;

pub(crate) struct ProcessServer {
    /// Set once the project server knows its identifier, which names its process host.
    host: OnceLock<Arc<ProcessHostClient>>,
    /// Terminals being opened, so that a request repeated meanwhile waits for the same one.
    opening: Mutex<HashMap<Uuid, Shared<Task<OpenResult>>>>,
}

impl ProcessServer {
    pub(crate) fn new() -> Self {
        Self {
            host: OnceLock::new(),
            opening: Mutex::default(),
        }
    }

    /// Runs the terminals in the process host of the project server `identifier`.
    pub(crate) fn use_process_host(&self, identifier: String) {
        let client = ProcessHostClient {
            socket: process_host::host_socket_path(&identifier),
            identifier,
            start_lock: tokio::sync::Mutex::new(()),
        };
        if self.host.set(Arc::new(client)).is_err() {
            log::error!("the process host of the project server is already set");
        }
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
        if let Some(opening) = self.opening.lock().get(&id) {
            return opening.clone();
        }
        let this = self.clone();
        let environment = environment.clone();
        let worktree_store = worktree_store.clone();
        let task = cx
            .spawn(async move |cx| {
                let opened = this
                    .find_or_start(id, request, environment, worktree_store, cx)
                    .await;
                this.opening.lock().remove(&id);
                opened.map(Into::into).map_err(Arc::new)
            })
            .shared();
        self.opening.lock().insert(id, task.clone());
        task
    }

    async fn find_or_start(
        &self,
        id: Uuid,
        request: proto::TerminalOpen,
        environment: Entity<ProjectEnvironment>,
        worktree_store: Entity<WorktreeStore>,
        cx: &mut AsyncApp,
    ) -> Result<OpenedTerminal> {
        let host = self.host()?;
        let open = HostRequest::Open {
            terminal_id: id.to_string(),
            client_id: request.client_id.clone(),
            persistent: request.persistent,
        };
        match host.send(open, Start::IfNeeded, cx).await? {
            HostResponse::Opened(opened) => return Ok(opened),
            HostResponse::NotFound => {}
            response => return Err(response.into_error()),
        }
        let spawn =
            cx.update(|cx| spawn_request(id, request, &environment, &worktree_store, cx))?;
        let spawn = spawn.await;
        match host
            .send(HostRequest::Spawn(spawn), Start::IfNeeded, cx)
            .await?
        {
            HostResponse::Opened(opened) => Ok(opened),
            response => Err(response.into_error()),
        }
    }

    fn host(&self) -> Result<Arc<ProcessHostClient>> {
        Ok(self
            .host
            .get()
            .context("this project server runs no terminals")?
            .clone())
    }

    /// Ends a terminal for the client that owns it.
    pub(crate) fn close(
        &self,
        request: proto::TerminalClose,
        cx: &mut App,
    ) -> Task<Result<proto::TerminalCloseResponse>> {
        let host = match self.host() {
            Ok(host) => host,
            Err(error) => return Task::ready(Err(error)),
        };
        cx.spawn(async move |cx| {
            let close = HostRequest::Close {
                terminal_id: request.terminal_id,
                client_id: request.client_id,
                force: request.force,
            };
            match host.send(close, Start::Never, cx).await? {
                HostResponse::Closed(outcome) => Ok(outcome.into()),
                HostResponse::NotFound => Ok(CloseOutcome::Unknown.into()),
                response => Err(response.into_error()),
            }
        })
    }

    pub(crate) fn list(&self, cx: &mut App) -> Task<Result<proto::TerminalListResponse>> {
        let host = match self.host() {
            Ok(host) => host,
            Err(error) => return Task::ready(Err(error)),
        };
        cx.spawn(
            async move |cx| match host.send(HostRequest::List, Start::Never, cx).await? {
                HostResponse::Terminals(terminals) => Ok(proto::TerminalListResponse {
                    terminals: terminals.into_iter().map(Into::into).collect(),
                }),
                HostResponse::NotFound => Ok(proto::TerminalListResponse::default()),
                response => Err(response.into_error()),
            },
        )
    }

    /// Tells the process host that the client left, so that the terminals it will not look for
    /// again end sooner. Gives up quickly: the project server is quitting.
    pub(crate) fn say_goodbye(&self, cx: &mut App) -> Task<()> {
        let Ok(host) = self.host() else {
            return Task::ready(());
        };
        let goodbye = cx.spawn(async move |cx| {
            match host.send(HostRequest::Goodbye, Start::Never, cx).await {
                Ok(HostResponse::Done | HostResponse::NotFound) => {}
                Ok(response) => log::warn!("saying goodbye: {:#}", response.into_error()),
                Err(error) => log::warn!("saying goodbye: {error:#}"),
            }
        });
        let timeout = cx.background_executor().timer(GOODBYE_TIMEOUT);
        cx.background_spawn(async move {
            futures::future::select(goodbye, timeout).await;
        })
    }
}

impl HostResponse {
    fn into_error(self) -> anyhow::Error {
        match self {
            HostResponse::Failed(error) => anyhow!(error),
            response => anyhow!("unexpected response of the process host: {response:?}"),
        }
    }
}

/// Whether a request starts the process host when none runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    /// For opening a terminal.
    IfNeeded,
    /// For the other requests: without a host, there is no terminal.
    Never,
}

/// What the terminal of `request` runs, with which environment and where.
fn spawn_request(
    id: Uuid,
    request: proto::TerminalOpen,
    environment: &Entity<ProjectEnvironment>,
    worktree_store: &Entity<WorktreeStore>,
    cx: &mut App,
) -> Result<Task<SpawnRequest>> {
    anyhow::ensure!(
        request.pty,
        "terminals without a pseudo-terminal are not supported yet"
    );
    proto::TerminalKind::try_from(request.kind)
        .map_err(|_| anyhow!("unknown terminal kind {}", request.kind))?;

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
    let size = process_host::size_from_proto(request.size.as_ref());
    let version = release_channel::AppVersion::global(cx);
    let base_environment = environment.update(cx, |environment, cx| {
        environment.local_directory_environment(&shell, cwd.clone().into(), cx)
    });
    Ok(cx.background_spawn(async move {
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
        SpawnRequest {
            terminal_id: id.to_string(),
            client_id: request.client_id,
            persistent: request.persistent,
            command,
            arg0: program.arg0,
            cwd,
            size,
        }
    }))
}

/// Reaches the process host of a project server, starting it when none listens.
struct ProcessHostClient {
    identifier: String,
    socket: PathBuf,
    /// Starts one process host at a time.
    start_lock: tokio::sync::Mutex<()>,
}

impl ProcessHostClient {
    /// Sends `request`. Without a process host, starts one or answers `NotFound`.
    async fn send(
        self: &Arc<Self>,
        request: HostRequest,
        start: Start,
        cx: &mut AsyncApp,
    ) -> Result<HostResponse> {
        let this = self.clone();
        Tokio::spawn_result(cx, async move { this.send_on_tokio(request, start).await }).await
    }

    async fn send_on_tokio(&self, request: HostRequest, start: Start) -> Result<HostResponse> {
        match control::send(&self.socket, &request).await {
            Err(error) if is_not_listening(&error) => {
                if start == Start::Never {
                    return Ok(HostResponse::NotFound);
                }
            }
            response => return response,
        }
        let _starting = self.start_lock.lock().await;
        // Started by another request meanwhile.
        match control::send(&self.socket, &request).await {
            Err(error) if is_not_listening(&error) => {}
            response => return response,
        }
        self.start()?;
        let started = tokio::time::Instant::now();
        loop {
            tokio::time::sleep(HOST_START_POLL_INTERVAL).await;
            match control::send(&self.socket, &request).await {
                Err(error) if is_not_listening(&error) => {
                    if started.elapsed() > HOST_START_TIMEOUT {
                        return Err(error.context("the process host did not start"));
                    }
                }
                response => return response,
            }
        }
    }

    /// Starts the process host in a session of its own, so that it outlives this server.
    fn start(&self) -> Result<()> {
        log::info!("starting the process host of {:?}", self.identifier);
        let mut command =
            tokio::process::Command::new(std::env::current_exe().context("locating the server")?);
        command
            .arg("process-host")
            .arg("--identifier")
            .arg(&self.identifier)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe functions run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                process_host::pty::reset_signals()
            });
        }
        // Tokio reaps it once it exits.
        command.spawn().context("starting the process host")?;
        Ok(())
    }
}

pub(crate) fn is_not_listening(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        )
    })
}
