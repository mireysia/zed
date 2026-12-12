//! End-to-end tests of `remote-server serve`, over real WebTransport sessions on loopback.

#[path = "support/test_server.rs"]
mod test_server;

use std::path::Path;

use anyhow::{Context as _, Result};
use remote::web_transport::{
    self, InvalidToken, MAX_ENVELOPE_LEN, OriginNotAllowed, SessionCloseReason, StreamResetReason,
};
use rpc::proto::{self, EnvelopedMessage as _};

use test_server::{TIMEOUT, TOKEN, TestServer, is_remote_started};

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
async fn probe_echoes_datagrams() -> Result<()> {
    let server = TestServer::start().await?;
    let ticket = server.ticket().await?;
    let (connection, _send, _recv) = web_transport::open_session_with_query(
        &server.options,
        Some(&server.origin),
        &[("ticket", ticket.as_str()), ("probe", "1")],
    )
    .await?;
    // Datagrams can be lost even on loopback: send again until an echo comes back.
    let echo = tokio::time::timeout(TIMEOUT, async {
        loop {
            connection.send_datagram(b"ping")?;
            let wait = std::time::Duration::from_millis(500);
            if let Ok(datagram) = tokio::time::timeout(wait, connection.receive_datagram()).await {
                return anyhow::Ok(datagram?.payload());
            }
        }
    })
    .await
    .context("no datagram came back")??;
    assert_eq!(&echo[..], b"ping");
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
