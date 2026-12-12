//! End-to-end tests of `remote-server serve`, over real WebTransport sessions on loopback.

use std::{net::TcpListener, path::Path, process::Stdio, time::Duration};

use anyhow::{Context as _, Result};
use remote::web_transport::{
    self, InvalidToken, MAX_ENVELOPE_LEN, SessionCloseReason, WebTransportConnectionOptions,
    read_envelope, write_envelope,
};
use rpc::proto::{self, Envelope, EnvelopedMessage as _};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt as _, BufReader},
    process::{Child, Command},
};

const TOKEN: &str = "integration-test-token";
const TIMEOUT: Duration = Duration::from_secs(30);

struct TestServer {
    options: WebTransportConnectionOptions,
    health_port: u16,
    // Killed on drop.
    _child: Child,
    _home: TempDir,
    _workspace: TempDir,
}

impl TestServer {
    /// Retries with other ports: between `free_port` and the server binding it, an outgoing
    /// connection of another test can take the port.
    async fn start() -> Result<Self> {
        const ATTEMPTS: usize = 5;
        let mut attempt = 1;
        loop {
            match Self::try_start().await {
                Err(error) if attempt < ATTEMPTS => {
                    eprintln!("the test server did not start, retrying: {error:#}");
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    async fn try_start() -> Result<Self> {
        // The project server puts its sockets under the home directory, in
        // `Library/Application Support` on macOS, which limits socket paths to 104 bytes: the
        // default temporary directory there is too deep.
        let home = tempfile::tempdir_in("/tmp")?;
        let workspace = tempfile::tempdir()?;
        std::fs::write(workspace.path().join("main.rs"), "fn main() {}\n")?;
        let token_path = home.path().join("token");
        std::fs::write(&token_path, format!("{TOKEN}\n"))?;
        let port = free_port()?;
        let health_port = free_port()?;

        let mut child = Command::new(env!("CARGO_BIN_EXE_remote-server"))
            .arg("serve")
            .arg("--listen")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--health-listen")
            .arg(format!("127.0.0.1:{health_port}"))
            .arg("--workspace")
            .arg(workspace.path())
            .arg("--auth")
            .arg(format!("token-file:{}", token_path.display()))
            .arg("--self-signed")
            .arg("--idle-timeout")
            .arg("10")
            .env("HOME", home.path())
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("starting remote-server serve")?;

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

        Ok(Self {
            _child: child,
            options: WebTransportConnectionOptions::new(
                &format!("https://127.0.0.1:{port}"),
                Some(certificate_hash),
            )?,
            health_port,
            _home: home,
            _workspace: workspace,
        })
    }

    async fn ticket(&self) -> Result<String> {
        let http_client = reqwest_client::ReqwestClient::new();
        Ok(
            web_transport::request_ticket(&http_client, &self.options, TOKEN)
                .await?
                .ticket,
        )
    }

    async fn open(&self, identifier: &str, reconnect: bool) -> Result<Session> {
        let ticket = self.ticket().await?;
        let (connection, send, recv) =
            web_transport::open_session(&self.options, &ticket, identifier, reconnect).await?;
        Ok(Session {
            connection,
            send,
            recv,
            buffer: Vec::new(),
        })
    }
}

struct Session {
    connection: wtransport::Connection,
    send: wtransport::SendStream,
    recv: wtransport::RecvStream,
    buffer: Vec<u8>,
}

impl Session {
    async fn send(&mut self, envelope: Envelope) -> Result<()> {
        let mut buffer = Vec::new();
        write_envelope(&mut self.send, &mut buffer, envelope).await
    }

    async fn receive(&mut self) -> Result<Envelope> {
        tokio::time::timeout(TIMEOUT, read_envelope(&mut self.recv, &mut self.buffer))
            .await
            .context("timed out waiting for a message")??
            .context("the server closed the control stream")
    }

    async fn receive_ack(&mut self, request_id: u32) -> Result<Vec<Envelope>> {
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

    async fn close_reason(&self) -> Option<SessionCloseReason> {
        let error = tokio::time::timeout(TIMEOUT, self.connection.closed())
            .await
            .ok()?;
        SessionCloseReason::from_connection_error(&error)
    }
}

fn free_port() -> Result<u16> {
    Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

fn is_remote_started(envelope: &Envelope) -> bool {
    matches!(
        envelope.payload,
        Some(proto::envelope::Payload::RemoteStarted(_))
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn health_and_ticket_routes() -> Result<()> {
    let server = TestServer::start().await?;
    let health = reqwest_get(&format!("http://127.0.0.1:{}/healthz", server.health_port)).await?;
    assert_eq!(health.trim(), "ok");

    let http_client = reqwest_client::ReqwestClient::new();
    let error = web_transport::request_ticket(&http_client, &server.options, "wrong-token")
        .await
        .expect_err("a wrong token must be refused");
    assert!(error.is::<InvalidToken>(), "unexpected error: {error:#}");

    let ticket = web_transport::request_ticket(&http_client, &server.options, TOKEN).await?;
    assert_eq!(ticket.expires_in_seconds, 60);
    assert!(Path::new(&ticket.workspace).is_dir());
    Ok(())
}

async fn reqwest_get(url: &str) -> Result<String> {
    use futures::AsyncReadExt as _;
    use http_client::HttpClient as _;
    let http_client = reqwest_client::ReqwestClient::new();
    let mut response = http_client
        .get(url, http_client::AsyncBody::empty(), false)
        .await?;
    let mut body = String::new();
    response.body_mut().read_to_string(&mut body).await?;
    Ok(body)
}

#[tokio::test(flavor = "multi_thread")]
async fn probe_echoes_without_starting_a_project() -> Result<()> {
    let server = TestServer::start().await?;
    let ticket = server.ticket().await?;
    let (connection, mut send, mut recv) = web_transport::open_session_with_query(
        &server.options,
        &[("ticket", ticket.as_str()), ("probe", "1")],
    )
    .await?;
    send.write_all(b"ping").await?;
    let mut echo = [0; 4];
    recv.read_exact(&mut echo).await?;
    assert_eq!(&echo, b"ping");
    connection.close(wtransport::VarInt::from_u32(0), b"done");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn tickets_are_single_use() -> Result<()> {
    let server = TestServer::start().await?;
    let ticket = server.ticket().await?;
    let first = web_transport::open_session_with_query(
        &server.options,
        &[("ticket", ticket.as_str()), ("probe", "1")],
    )
    .await;
    assert!(first.is_ok());
    let second = web_transport::open_session_with_query(
        &server.options,
        &[("ticket", ticket.as_str()), ("probe", "1")],
    )
    .await;
    assert!(second.is_err(), "a ticket must not be accepted twice");
    let forged = web_transport::open_session(&server.options, "forged", "session-1", false).await;
    assert!(forged.is_err(), "a forged ticket must be refused");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnecting_resumes_the_same_project_server() -> Result<()> {
    let server = TestServer::start().await?;

    let mut session = server.open("it-reconnect", false).await?;
    session
        .send(proto::RemoteStarted {}.into_envelope(0, None, None))
        .await?;
    let before_ack = session.receive_ack(0).await?;
    assert!(
        before_ack.iter().any(is_remote_started),
        "a new project server announces itself"
    );
    session
        .send(proto::Ping {}.into_envelope(1, None, None))
        .await?;
    session.receive_ack(1).await?;

    // Drop the session the way a network outage would, without a clean stream shutdown.
    session
        .connection
        .close(wtransport::VarInt::from_u32(0), b"simulated outage");
    drop(session);

    let mut session = server.open("it-reconnect", true).await?;
    session
        .send(proto::RemoteStarted {}.into_envelope(2, None, None))
        .await?;
    let before_ack = session.receive_ack(2).await?;
    assert!(
        !before_ack.iter().any(is_remote_started),
        "reconnecting must reach the running project server, not a new one"
    );
    session
        .send(proto::FlushBufferedMessages {}.into_envelope(3, None, None))
        .await?;
    session.receive_ack(3).await?;
    session
        .send(proto::Ping {}.into_envelope(4, None, None))
        .await?;
    session.receive_ack(4).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnecting_to_an_unknown_session_reports_server_not_running() -> Result<()> {
    let server = TestServer::start().await?;
    let session = server.open("it-unknown", true).await?;
    assert_eq!(
        session.close_reason().await,
        Some(SessionCloseReason::ProxyExited(
            remote::proxy::ProxyLaunchError::ServerNotRunning.to_exit_code()
        ))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_takes_over_the_previous_one() -> Result<()> {
    let server = TestServer::start().await?;

    let mut first = server.open("it-first", false).await?;
    first
        .send(proto::RemoteStarted {}.into_envelope(0, None, None))
        .await?;
    first.receive_ack(0).await?;

    let mut second = server.open("it-second", false).await?;
    assert_eq!(
        first.close_reason().await,
        Some(SessionCloseReason::TakenOver)
    );

    second
        .send(proto::RemoteStarted {}.into_envelope(0, None, None))
        .await?;
    second.receive_ack(0).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_messages_close_the_session() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = server.open("it-oversized", false).await?;
    session
        .send
        .write_all(&(MAX_ENVELOPE_LEN + 1).to_le_bytes())
        .await?;
    assert_eq!(
        session.close_reason().await,
        Some(SessionCloseReason::ProtocolError)
    );
    Ok(())
}
