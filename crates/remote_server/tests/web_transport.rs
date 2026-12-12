//! End-to-end tests of `remote-server serve`, over real WebTransport sessions on loopback.

use std::{net::TcpListener, path::Path, process::Stdio, time::Duration};

use anyhow::{Context as _, Result};
use remote::web_transport::{
    self, InvalidToken, MAX_ENVELOPE_LEN, OriginNotAllowed, SessionCloseReason, StreamResetReason,
    WebTransportConnectionOptions, read_envelope, write_envelope,
};
use rpc::proto::{self, Envelope, EnvelopedMessage as _};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, Command},
};

const TOKEN: &str = "integration-test-token";
const TIMEOUT: Duration = Duration::from_secs(30);

struct TestServer {
    options: WebTransportConnectionOptions,
    origin: String,
    health_port: u16,
    // Killed on drop. Its pid is only read on Linux, where the tests inspect `/proc`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    child: Child,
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
            _home: home,
            _workspace: workspace,
        })
    }

    async fn ticket(&self) -> Result<String> {
        let http_client = reqwest_client::ReqwestClient::new();
        Ok(
            web_transport::request_ticket(&http_client, &self.options, TOKEN, Some(&self.origin))
                .await?
                .ticket,
        )
    }

    async fn open(&self, identifier: &str, reconnect: bool) -> Result<Session> {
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
    let origin = Some(server.origin.as_str());
    let error = web_transport::request_ticket(&http_client, &server.options, "wrong-token", origin)
        .await
        .expect_err("a wrong token must be refused");
    assert!(error.is::<InvalidToken>(), "unexpected error: {error:#}");

    let ticket =
        web_transport::request_ticket(&http_client, &server.options, TOKEN, origin).await?;
    assert_eq!(ticket.expires_in_seconds, 60);
    assert!(Path::new(&ticket.workspace).is_dir());
    #[cfg(unix)]
    if let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::current()) {
        assert_eq!(
            Path::new(&ticket.shell),
            user.shell,
            "the shell of the user database"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn ticket_requests_need_an_allowed_origin() -> Result<()> {
    let server = TestServer::start().await?;
    let http_client = reqwest_client::ReqwestClient::new();
    for origin in [None, Some("https://evil.example"), Some("null")] {
        // Refused before the token is even checked.
        let error = web_transport::request_ticket(&http_client, &server.options, TOKEN, origin)
            .await
            .expect_err("the origin must be refused");
        assert!(
            error.is::<OriginNotAllowed>(),
            "unexpected error for {origin:?}: {error:#}"
        );
    }
    let other_allowed_origin = server.origin.replace("127.0.0.1", "localhost");
    web_transport::request_ticket(
        &http_client,
        &server.options,
        TOKEN,
        Some(&other_allowed_origin),
    )
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_need_the_origin_of_their_ticket() -> Result<()> {
    let server = TestServer::start().await?;
    let other_allowed_origin = server.origin.replace("127.0.0.1", "localhost");
    for origin in [
        None,
        Some("https://evil.example"),
        Some(other_allowed_origin.as_str()),
    ] {
        let ticket = server.ticket().await?;
        let result = web_transport::open_session_with_query(
            &server.options,
            origin,
            &[("ticket", ticket.as_str()), ("probe", "1")],
        )
        .await;
        assert!(
            result.is_err(),
            "the session from {origin:?} must be refused"
        );
    }
    let ticket = server.ticket().await?;
    web_transport::open_session_with_query(
        &server.options,
        Some(&server.origin),
        &[("ticket", ticket.as_str()), ("probe", "1")],
    )
    .await?;
    Ok(())
}

/// Reads the environment of the `proxy` serving a session from `/proc`.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn proxies_do_not_inherit_the_server_configuration() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = server.open("it-environment", false).await?;
    session
        .send(proto::RemoteStarted {}.into_envelope(0, None, None))
        .await?;
    session.receive_ack(0).await?;

    let server_pid = server.child.id().context("server pid")?;
    let mut proxy_environments = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{server_pid}/task"))? {
        let children = std::fs::read_to_string(task?.path().join("children"))?;
        for child in children.split_whitespace() {
            let command_line = std::fs::read(format!("/proc/{child}/cmdline"))?;
            if command_line
                .split(|byte| *byte == 0)
                .any(|arg| arg == b"proxy")
            {
                proxy_environments.push(std::fs::read(format!("/proc/{child}/environ"))?);
            }
        }
    }
    assert_eq!(proxy_environments.len(), 1, "one proxy serves the session");
    let variables = proxy_environments[0]
        .split(|byte| *byte == 0)
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>();
    assert!(
        !variables
            .iter()
            .any(|variable| variable.starts_with("ZED_WEB_") || variable.contains("server only")),
        "the proxy inherited the server configuration: {variables:?}"
    );
    assert!(
        variables
            .iter()
            .any(|variable| variable.starts_with("SHELL=/"))
    );
    assert!(
        variables
            .iter()
            .any(|variable| variable.starts_with("HOME="))
    );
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
        Some(&server.origin),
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
    let origin = Some(server.origin.as_str());
    let first = web_transport::open_session_with_query(
        &server.options,
        origin,
        &[("ticket", ticket.as_str()), ("probe", "1")],
    )
    .await;
    assert!(first.is_ok());
    let second = web_transport::open_session_with_query(
        &server.options,
        origin,
        &[("ticket", ticket.as_str()), ("probe", "1")],
    )
    .await;
    assert!(second.is_err(), "a ticket must not be accepted twice");
    let forged =
        web_transport::open_session(&server.options, origin, "forged", "session-1", false).await;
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

/// Opens a stream that starts with `type_byte`, and returns how the server reset it.
async fn reset_reason_of_stream(
    connection: &wtransport::Connection,
    type_byte: u8,
) -> Result<Option<StreamResetReason>> {
    let (mut send, mut recv) = connection.open_bi().await?.await?;
    send.write_all(&[type_byte]).await?;
    let mut buffer = [0; 16];
    match tokio::time::timeout(TIMEOUT, recv.read(&mut buffer))
        .await
        .context("timed out waiting for the stream to be reset")?
    {
        Err(wtransport::error::StreamReadError::Reset(code)) => {
            Ok(StreamResetReason::from_code(code))
        }
        result => anyhow::bail!("the stream was not reset: {result:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_of_unknown_types_are_refused() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = server.open("it-stream-types", false).await?;
    session
        .send(proto::RemoteStarted {}.into_envelope(0, None, None))
        .await?;
    session.receive_ack(0).await?;

    for type_byte in [0x00, 0x03, 0xff] {
        assert_eq!(
            reset_reason_of_stream(&session.connection, type_byte).await?,
            Some(StreamResetReason::UnknownType),
            "type {type_byte:#04x}"
        );
    }
    assert_eq!(
        reset_reason_of_stream(&session.connection, 0x01).await?,
        Some(StreamResetReason::UnexpectedControl),
        "a session has a single control stream"
    );

    // The control stream keeps working.
    session
        .send(proto::Ping {}.into_envelope(1, None, None))
        .await?;
    session.receive_ack(1).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_start_with_a_control_stream() -> Result<()> {
    let server = TestServer::start().await?;
    let ticket = server.ticket().await?;
    let (connection, mut send, _recv) = web_transport::open_session_with_query(
        &server.options,
        Some(&server.origin),
        &[
            ("ticket", ticket.as_str()),
            ("session", "it-untyped"),
            ("reconnect", "0"),
        ],
    )
    .await?;
    send.write_all(&[0x02]).await?;
    let error = tokio::time::timeout(TIMEOUT, connection.closed()).await?;
    assert_eq!(
        SessionCloseReason::from_connection_error(&error),
        Some(SessionCloseReason::ProtocolError)
    );
    Ok(())
}
