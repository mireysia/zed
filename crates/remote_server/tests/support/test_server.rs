//! A `remote-server serve` on loopback, and sessions to it, for the end-to-end tests.

#![allow(dead_code)]

use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context as _, Result};
use remote::web_transport::{
    self, SessionCloseReason, WebTransportConnectionOptions, read_envelope, write_envelope,
};
use rpc::proto::{self, Envelope};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, Command},
};

pub const TOKEN: &str = "integration-test-token";
pub const TIMEOUT: Duration = Duration::from_secs(30);

pub struct TestServer {
    pub options: WebTransportConnectionOptions,
    pub origin: String,
    pub health_port: u16,
    // Killed on drop. Its pid is only read on Linux, where the tests inspect `/proc`.
    pub child: Child,
    /// The home directory of the project servers and their process hosts.
    pub home: TempDir,
    pub workspace: TempDir,
}

impl TestServer {
    /// Retries with other ports: between `free_port` and the server binding it, an outgoing
    /// connection of another test can take the port.
    pub async fn start() -> Result<Self> {
        Self::start_with(&[], &[]).await
    }

    /// Starts a server whose project servers get the variables `env` too.
    pub async fn start_with_env(env: &[(&str, &str)]) -> Result<Self> {
        Self::start_with(env, &[]).await
    }

    /// Starts a server with the arguments `args` besides the usual ones, whose project servers
    /// get the variables `env` too.
    pub async fn start_with(env: &[(&str, &str)], args: &[&str]) -> Result<Self> {
        const ATTEMPTS: usize = 5;
        let mut attempt = 1;
        loop {
            match Self::try_start(env, args).await {
                Err(error) if attempt < ATTEMPTS => {
                    eprintln!("the test server did not start, retrying: {error:#}");
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    async fn try_start(env: &[(&str, &str)], args: &[&str]) -> Result<Self> {
        let (home, workspace) = Self::home_and_workspace()?;
        Self::spawn(home, workspace, env, args).await
    }

    /// A home directory for the project servers and a workspace with one file.
    pub fn home_and_workspace() -> Result<(TempDir, TempDir)> {
        // The project server puts its sockets under the home directory, in
        // `Library/Application Support` on macOS, which limits socket paths to 104 bytes: the
        // default temporary directory there is too deep.
        let home = tempfile::tempdir_in("/tmp")?;
        let workspace = tempfile::tempdir()?;
        std::fs::write(workspace.path().join("main.rs"), "fn main() {}\n")?;
        Ok((home, workspace))
    }

    /// Starts a server on an existing home directory and workspace.
    pub async fn start_in(home: TempDir, workspace: TempDir) -> Result<Self> {
        Self::spawn(home, workspace, &[], &[]).await
    }

    async fn spawn(
        home: TempDir,
        workspace: TempDir,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> Result<Self> {
        let port = free_port()?;
        let health_port = free_port()?;

        let mut command = Command::new(env!("CARGO_BIN_EXE_remote-server"));
        command.arg("serve").args(args);
        for (name, value) in env {
            command.arg("--pass-env").arg(name).env(name, value);
        }
        let mut child = command
            .arg("--listen")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--health-listen")
            .arg(format!("127.0.0.1:{health_port}"))
            .arg("--workspace")
            .arg(workspace.path())
            // The token hash comes on stdin, as the Docker image passes it.
            .arg("--auth")
            .arg("token-file:-")
            .arg("--self-signed")
            .env("HOME", home.path())
            .env("RUST_LOG", "info")
            .env("ZED_WEB_UNUSED_SETTING", "server only")
            .env("UNLISTED_SECRET", "server only")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting remote-server serve")?;
        let mut stdin = child.stdin.take().context("server stdin")?;
        stdin
            .write_all(format!("sha256:{}\n", hex::encode(Sha256::digest(TOKEN))).as_bytes())
            .await?;
        drop(stdin);

        let stdout = child.stdout.take().context("server stdout")?;
        let mut lines = BufReader::new(stdout).lines();
        let certificate_hash = tokio::time::timeout(TIMEOUT, async {
            const MARKER: &str = "self-signed certificate SHA-256: ";
            while let Some(line) = lines.next_line().await? {
                if let Some(index) = line.find(MARKER) {
                    return Ok(line[index + MARKER.len()..]
                        .chars()
                        .take_while(char::is_ascii_hexdigit)
                        .collect::<String>());
                }
            }
            anyhow::bail!("the server exited before printing its certificate hash")
        })
        .await
        .context("the server did not print its certificate hash")??;
        // Keeps the pipe drained so that the server never blocks on a full stdout.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

        let options = WebTransportConnectionOptions::new(
            &format!("https://127.0.0.1:{port}"),
            Some(certificate_hash),
        )?;
        Ok(Self {
            child,
            origin: options.origin(),
            options,
            health_port,
            home,
            workspace,
        })
    }

    /// Where the project servers keep their sockets and PID files, under `home`.
    pub fn server_state_dir(home: &Path) -> PathBuf {
        if cfg!(target_os = "macos") {
            home.join("Library/Application Support/Zed/server_state")
        } else {
            home.join(".local/share/zed/server_state")
        }
    }

    /// The PID file of the workspace's project server, once it started.
    pub fn project_server_pid_file(&self) -> Option<PathBuf> {
        find_file(self.home.path(), "server.pid")
    }

    pub fn project_server_pid(&self) -> Option<u32> {
        std::fs::read_to_string(self.project_server_pid_file()?)
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    pub async fn ticket(&self) -> Result<String> {
        let http_client = reqwest_client::ReqwestClient::new();
        Ok(
            web_transport::request_ticket(&http_client, &self.options, TOKEN, Some(&self.origin))
                .await?
                .ticket,
        )
    }

    pub async fn open(&self, identifier: &str, reconnect: bool) -> Result<Session> {
        let ticket = self.ticket().await?;
        let (connection, send, recv) = web_transport::open_session(
            &self.options,
            Some(&self.origin),
            &ticket,
            identifier,
            reconnect,
        )
        .await?;
        Ok(Session {
            connection,
            send,
            recv,
            buffer: Vec::new(),
        })
    }
}

pub struct Session {
    pub connection: wtransport::Connection,
    pub send: wtransport::SendStream,
    pub recv: wtransport::RecvStream,
    buffer: Vec<u8>,
}

impl Session {
    pub async fn send(&mut self, envelope: Envelope) -> Result<()> {
        let mut buffer = Vec::new();
        write_envelope(&mut self.send, &mut buffer, envelope).await
    }

    pub async fn receive(&mut self) -> Result<Envelope> {
        tokio::time::timeout(TIMEOUT, read_envelope(&mut self.recv, &mut self.buffer))
            .await
            .context("timed out waiting for a message")??
            .context("the server closed the control stream")
    }

    pub async fn receive_ack(&mut self, request_id: u32) -> Result<Vec<Envelope>> {
        let mut before = Vec::new();
        loop {
            let envelope = self.receive().await?;
            if envelope.responding_to == Some(request_id)
                && matches!(envelope.payload, Some(proto::envelope::Payload::Ack(_)))
            {
                return Ok(before);
            }
            before.push(envelope);
        }
    }

    pub async fn close_reason(&self) -> Option<SessionCloseReason> {
        let error = tokio::time::timeout(TIMEOUT, self.connection.closed())
            .await
            .ok()?;
        SessionCloseReason::from_connection_error(&error)
    }
}

fn find_file(directory: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(directory).ok()?.flatten() {
        let path = entry.path();
        let file_type = entry.file_type().ok()?;
        if file_type.is_file() && entry.file_name() == name {
            return Some(path);
        }
        if file_type.is_dir()
            && let Some(found) = find_file(&path, name)
        {
            return Some(found);
        }
    }
    None
}

pub fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

pub fn is_remote_started(envelope: &Envelope) -> bool {
    matches!(
        envelope.payload,
        Some(proto::envelope::Payload::RemoteStarted(_))
    )
}
