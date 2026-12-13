//! A `remote-server serve` on loopback, and sessions to it, for the end-to-end tests.

#![allow(dead_code)]

use std::{net::TcpListener, process::Stdio, time::Duration};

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
    _workspace: TempDir,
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
        // The project server puts its sockets under the home directory, in
        // `Library/Application Support` on macOS, which limits socket paths to 104 bytes: the
        // default temporary directory there is too deep.
        let home = tempfile::tempdir_in("/tmp")?;
        let workspace = tempfile::tempdir()?;
        std::fs::write(workspace.path().join("main.rs"), "fn main() {}\n")?;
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
            .arg("--idle-timeout")
            .arg("10")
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
            _workspace: workspace,
        })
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

pub fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

pub fn is_remote_started(envelope: &Envelope) -> bool {
    matches!(
        envelope.payload,
        Some(proto::envelope::Payload::RemoteStarted(_))
    )
}
