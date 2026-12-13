//! The project server of the workspace that `serve` serves, which outlives its clients: a new
//! client, from a page reload or a restarted Zed, finds the language servers running.
//!
//! `serve` starts it, before any client with `--prewarm`, starts it again for a new client once
//! it died, and stops it on exit. Every session reaches it through `proxy --reconnect`, which
//! never starts nor kills one; the project server itself tells a new client from one resuming
//! its session. `serve` only decides which client may resume: the one it serves, as long as no
//! other client took it over.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use remote::{proxy::ProxyLaunchError, web_transport::SessionCloseReason};
use sha2::{Digest as _, Sha256};
use tokio::process::{Child, Command};

use crate::ServerPaths;

const START_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long a project server has to exit on `SIGTERM` before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const PROCESS_HOST_TIMEOUT: Duration = Duration::from_secs(2);

/// The identifier of the project server of `workspace`. Short, since it names socket paths, and
/// the same from one `serve` to the next.
pub(super) fn project_server_identifier(workspace: &Path) -> String {
    let digest = Sha256::digest(workspace.to_string_lossy().as_bytes());
    format!("web-{}", hex::encode(&digest[..4]))
}

pub(super) struct ProjectServer {
    identifier: String,
    workspace: PathBuf,
    environment: BTreeMap<OsString, OsString>,
    /// The languages that the project server starts the language servers of, before any client.
    prewarm: Option<String>,
    process: Option<Child>,
    /// Counts the starts of the project server.
    generation: u64,
    /// The client that the project server serves, which alone may resume its session.
    owner: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Admission {
    Admitted,
    Refused(SessionCloseReason),
}

impl ProjectServer {
    pub(super) fn new(
        workspace: PathBuf,
        environment: BTreeMap<OsString, OsString>,
        prewarm: Option<String>,
    ) -> Self {
        Self {
            identifier: project_server_identifier(&workspace),
            workspace,
            environment,
            prewarm,
            process: None,
            generation: 0,
            owner: None,
        }
    }

    pub(super) fn identifier(&self) -> &str {
        &self.identifier
    }

    pub(super) fn prewarms(&self) -> bool {
        self.prewarm.is_some()
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn pid(&mut self) -> Option<u32> {
        if self.is_running() {
            self.process.as_ref().and_then(Child::id)
        } else {
            None
        }
    }

    /// Decides whether `client` may open a session, starting the project server for a new
    /// client when it does not run.
    ///
    /// A client resumes its session only on the project server that it was served by: if
    /// another client took it over meanwhile, the project server holds that client's state; if
    /// the project server started again, it holds nobody's.
    pub(super) async fn admit(&mut self, client: &str, reconnect: bool) -> Result<Admission> {
        let running = self.is_running();
        if reconnect {
            return Ok(match &self.owner {
                Some(owner) if running && owner == client => Admission::Admitted,
                Some(_) if running => Admission::Refused(SessionCloseReason::TakenOver),
                _ => Admission::Refused(SessionCloseReason::ProxyExited(
                    ProxyLaunchError::ServerNotRunning.to_exit_code(),
                )),
            });
        }
        if !running {
            self.start().await?;
        }
        self.owner = Some(client.to_string());
        Ok(Admission::Admitted)
    }

    fn is_running(&mut self) -> bool {
        let Some(process) = &mut self.process else {
            return false;
        };
        match process.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                log::warn!(
                    "the project server {:?} exited: {status}; the next client starts another",
                    self.identifier
                );
                self.process = None;
                self.owner = None;
                false
            }
            Err(error) => {
                log::warn!("checking the project server {:?}: {error}", self.identifier);
                true
            }
        }
    }

    pub(super) async fn start(&mut self) -> Result<()> {
        let paths = ServerPaths::new(&self.identifier)?;
        for socket in [
            &paths.stdin_socket,
            &paths.stdout_socket,
            &paths.stderr_socket,
        ] {
            match std::fs::remove_file(socket) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("removing the socket {socket:?}"));
                }
            }
        }

        let mut command =
            Command::new(std::env::current_exe().context("locating the server binary")?);
        command
            .arg("run")
            .arg("--log-file")
            .arg(&paths.log_file)
            .arg("--pid-file")
            .arg(&paths.pid_file)
            .arg("--stdin-socket")
            .arg(&paths.stdin_socket)
            .arg("--stdout-socket")
            .arg(&paths.stdout_socket)
            .arg("--stderr-socket")
            .arg(&paths.stderr_socket)
            .arg("--identifier")
            .arg(&self.identifier)
            .arg("--workspace")
            .arg(&self.workspace);
        if let Some(prewarm) = &self.prewarm {
            command.arg("--prewarm").arg(prewarm);
        }
        command
            // The environment of the sessions' proxies, which a project server started by a
            // proxy would get.
            .env_clear()
            .envs(&self.environment)
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // Ends with `serve`, even one that panics.
            .kill_on_drop(true);
        // SAFETY: only async-signal-safe functions run between fork and exec.
        #[cfg(unix)]
        unsafe {
            // The threads of `serve` may block signals, which a child would inherit.
            command.pre_exec(|| crate::process_host::pty::reset_signals());
        }
        let process = command.spawn().context("starting the project server")?;
        self.generation += 1;
        self.owner = None;
        log::info!(
            "started the project server {:?} with PID {:?}, logging to {:?}",
            self.identifier,
            process.id(),
            paths.log_file
        );
        self.process = Some(process);

        let started = Instant::now();
        while !(paths.stdin_socket.exists()
            && paths.stdout_socket.exists()
            && paths.stderr_socket.exists())
        {
            anyhow::ensure!(
                self.is_running(),
                "the project server exited as it started, see {:?}",
                paths.log_file
            );
            anyhow::ensure!(
                started.elapsed() < START_TIMEOUT,
                "the project server did not open its sockets within {START_TIMEOUT:?}"
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        Ok(())
    }

    /// Stops the project server: `SIGTERM`, then `SIGKILL` if it lingers.
    pub(super) async fn stop(&mut self) {
        let Some(mut process) = self.process.take() else {
            return;
        };
        self.owner = None;
        #[cfg(unix)]
        if let Some(pid) = process.id() {
            terminate(pid);
        }
        if tokio::time::timeout(STOP_TIMEOUT, process.wait())
            .await
            .is_err()
        {
            log::warn!(
                "the project server {:?} did not exit within {STOP_TIMEOUT:?}: killing it",
                self.identifier
            );
            if let Err(error) = process.kill().await {
                log::warn!("killing the project server: {error}");
            }
        }
        log::info!("stopped the project server {:?}", self.identifier);
    }

    /// Replaces what an earlier `serve` may have left: its project server, which this one does
    /// not adopt since it may come from another build, and the process host of the terminals if
    /// it is of another version, since it would refuse the new project server.
    pub(super) async fn replace_leftovers(&self) -> Result<()> {
        let paths = ServerPaths::new(&self.identifier)?;
        if let Some(pid) = leftover_project_server(&paths.pid_file) {
            log::info!(
                "stopping the project server {:?} (PID {pid}) of an earlier serve",
                self.identifier
            );
            #[cfg(unix)]
            stop_leftover(pid).await;
        }
        #[cfg(unix)]
        retire_incompatible_process_host(&self.identifier).await;
        Ok(())
    }
}

/// The PID of a project server that runs with `pid_file`, if any. The PID alone could name any
/// process: the file may come from another container, whose PIDs this one reuses.
fn leftover_project_server(pid_file: &Path) -> Option<u32> {
    use sysinfo::{ProcessRefreshKind, RefreshKind, UpdateKind};

    let pid = std::fs::read_to_string(pid_file)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    let system = sysinfo::System::new_with_specifics(
        RefreshKind::nothing()
            .with_processes(ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always)),
    );
    let arguments = system.process(sysinfo::Pid::from_u32(pid))?.cmd();
    let is_project_server = arguments.iter().any(|argument| argument == "run")
        && arguments
            .iter()
            .any(|argument| Path::new(argument) == pid_file);
    is_project_server.then_some(pid)
}

#[cfg(unix)]
fn terminate(pid: u32) {
    use nix::{sys::signal, unistd::Pid};

    if let Err(error) = signal::kill(Pid::from_raw(pid as i32), signal::Signal::SIGTERM) {
        log::debug!("terminating PID {pid}: {error}");
    }
}

#[cfg(unix)]
async fn stop_leftover(pid: u32) {
    use nix::{sys::signal, unistd::Pid};

    let pid = Pid::from_raw(pid as i32);
    let is_alive = || signal::kill(pid, None).is_ok();
    terminate(pid.as_raw() as u32);
    let started = Instant::now();
    while is_alive() && started.elapsed() < STOP_TIMEOUT {
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    if is_alive() {
        if let Err(error) = signal::kill(pid, signal::Signal::SIGKILL) {
            log::debug!("killing PID {pid}: {error}");
        }
    }
}

/// A process host of the same version keeps its terminals for the new project server. One of
/// another version refuses it: its sockets are removed, and it exits once it notices, ending
/// its terminals, so that the new project server can start another.
#[cfg(unix)]
async fn retire_incompatible_process_host(identifier: &str) {
    use crate::process_host::control::{self, HostRequest, HostResponse};

    let host_socket = crate::process_host::host_socket_path(identifier);
    let response = tokio::time::timeout(
        PROCESS_HOST_TIMEOUT,
        control::send(&host_socket, &HostRequest::List),
    )
    .await;
    let reason = match response {
        Ok(Ok(HostResponse::Terminals(terminals))) => {
            log::info!(
                "the process host of {identifier:?} keeps its {} terminals",
                terminals.len()
            );
            return;
        }
        Ok(Err(error)) if crate::process_server::is_not_listening(&error) => return,
        // The socket cannot be reached: no answer says that the host is of another version.
        Ok(Err(error)) if error.downcast_ref::<std::io::Error>().is_some() => {
            log::warn!("reaching the process host of {identifier:?}: {error:#}");
            return;
        }
        Ok(Ok(response)) => format!("it answered {response:?}"),
        Ok(Err(error)) => format!("{error:#}"),
        Err(_) => {
            log::warn!(
                "the process host of {identifier:?} did not answer within \
                 {PROCESS_HOST_TIMEOUT:?}: keeping it"
            );
            return;
        }
    };
    log::warn!("retiring the process host of {identifier:?}, whose terminals end: {reason}");
    for socket in [host_socket, crate::process_socket_path(identifier)] {
        if let Err(error) = std::fs::remove_file(&socket) {
            log::warn!("removing {socket:?}: {error}");
        }
    }
}
