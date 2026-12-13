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
    // The proxy of the session, and the project server, which `serve` starts itself.
    let mut environments = Vec::new();
    for task in std::fs::read_dir(format!("/proc/{server_pid}/task"))? {
        let children = std::fs::read_to_string(task?.path().join("children"))?;
        for child in children.split_whitespace() {
            let command_line = std::fs::read(format!("/proc/{child}/cmdline"))?;
            if let Some(command) = command_line
                .split(|byte| *byte == 0)
                .find(|arg| *arg == b"proxy" || *arg == b"run")
            {
                environments.push((
                    String::from_utf8_lossy(command).into_owned(),
                    std::fs::read(format!("/proc/{child}/environ"))?,
                ));
            }
        }
    }
    let mut commands = environments
        .iter()
        .map(|(command, _)| command.as_str())
        .collect::<Vec<_>>();
    commands.sort();
    assert_eq!(
        commands,
        ["proxy", "run"],
        "one proxy and one project server"
    );
    for (command, environment) in &environments {
        let variables = environment
            .split(|byte| *byte == 0)
            .map(String::from_utf8_lossy)
            .collect::<Vec<_>>();
        assert!(
            !variables.iter().any(
                |variable| variable.starts_with("ZED_WEB_") || variable.contains("server only")
            ),
            "{command} inherited the server configuration: {variables:?}"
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
    }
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

/// Opens a session as a new client, and waits for the project server to greet it.
async fn greet(server: &TestServer, identifier: &str) -> Result<test_server::Session> {
    let mut session = server.open(identifier, false).await?;
    session
        .send(proto::RemoteStarted {}.into_envelope(0, None, None))
        .await?;
    let before_ack = session.receive_ack(0).await?;
    anyhow::ensure!(
        before_ack.iter().any(is_remote_started),
        "a new client is greeted by the project server: {before_ack:?}"
    );
    Ok(session)
}

/// Whether `pid` runs: a zombie, which its parent did not reap yet, does not.
fn is_running(pid: u32) -> bool {
    use sysinfo::{ProcessRefreshKind, ProcessStatus, RefreshKind};

    let system = sysinfo::System::new_with_specifics(
        RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
    );
    system
        .process(sysinfo::Pid::from_u32(pid))
        .is_some_and(|process| process.status() != ProcessStatus::Zombie)
}

#[cfg(unix)]
fn send_signal(pid: u32, signal: nix::sys::signal::Signal) -> Result<()> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), signal)?;
    Ok(())
}

async fn wait_until(mut condition: impl FnMut() -> bool, what: &str) -> Result<()> {
    let started = std::time::Instant::now();
    while !condition() {
        anyhow::ensure!(
            started.elapsed() < TIMEOUT,
            "timed out waiting until {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn new_clients_share_the_project_server_of_the_workspace() -> Result<()> {
    let server = TestServer::start().await?;
    let mut first = greet(&server, "it-first").await?;
    first
        .send(proto::Ping {}.into_envelope(1, None, None))
        .await?;
    first.receive_ack(1).await?;
    let pid = server
        .project_server_pid()
        .context("the project server started")?;

    // A page reload, another browser, a restarted Zed: a new client of the running server.
    let _second = greet(&server, "it-second").await?;
    assert_eq!(
        first.close_reason().await,
        Some(SessionCloseReason::TakenOver)
    );
    assert_eq!(server.project_server_pid(), Some(pid));
    assert!(is_running(pid));

    // The first client cannot resume a session that now holds the second one's state.
    let resumed = server.open("it-first", true).await?;
    assert_eq!(
        resumed.close_reason().await,
        Some(SessionCloseReason::TakenOver)
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_project_server_ends_with_serve() -> Result<()> {
    let mut server = TestServer::start().await?;
    let _session = greet(&server, "it-ends").await?;
    let pid = server
        .project_server_pid()
        .context("the project server started")?;

    send_signal(
        server.child.id().context("server pid")?,
        nix::sys::signal::Signal::SIGTERM,
    )?;
    tokio::time::timeout(TIMEOUT, server.child.wait())
        .await
        .context("serve did not exit")??;
    assert!(!is_running(pid), "the project server outlived serve");
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_project_server_starts_again_for_a_new_client() -> Result<()> {
    let server = TestServer::start().await?;
    let session = greet(&server, "it-dead").await?;
    let pid = server
        .project_server_pid()
        .context("the project server started")?;
    send_signal(pid, nix::sys::signal::Signal::SIGKILL)?;
    drop(session);

    // Its state is gone: the client cannot resume it.
    let resumed = server.open("it-dead", true).await?;
    assert_eq!(
        resumed.close_reason().await,
        Some(SessionCloseReason::ProxyExited(
            remote::proxy::ProxyLaunchError::ServerNotRunning.to_exit_code()
        ))
    );
    let _session = greet(&server, "it-dead").await?;
    let new_pid = server
        .project_server_pid()
        .context("the project server started again")?;
    assert_ne!(new_pid, pid);
    assert!(is_running(new_pid));
    Ok(())
}

/// Killed at once, as by a crash or the OOM killer, `serve` cannot stop its project server, which
/// exits by itself once it sees its parent gone.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn the_project_server_of_a_killed_serve_exits() -> Result<()> {
    let mut server = TestServer::start().await?;
    let _session = greet(&server, "it-killed").await?;
    let pid = server
        .project_server_pid()
        .context("the project server started")?;
    server.child.kill().await?;
    wait_until(|| !is_running(pid), "the project server exits").await?;
    Ok(())
}

/// A project server that an earlier `serve` left running, of an earlier build or for the second
/// it takes to notice that its `serve` is gone, is replaced rather than adopted.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn serve_replaces_a_project_server_left_behind() -> Result<()> {
    use sha2::{Digest as _, Sha256};

    let (home, workspace) = TestServer::home_and_workspace()?;
    let canonical_workspace = std::fs::canonicalize(workspace.path())?;
    let identifier = format!(
        "web-{}",
        hex::encode(&Sha256::digest(canonical_workspace.to_string_lossy().as_bytes())[..4])
    );
    let directory = TestServer::server_state_dir(home.path()).join(&identifier);
    std::fs::create_dir_all(&directory)?;
    let pid_file = directory.join("server.pid");
    // Its parent is this test, which outlives `serve`: only `serve` can stop it.
    let mut leftover = tokio::process::Command::new(env!("CARGO_BIN_EXE_remote-server"))
        .arg("run")
        .arg("--log-file")
        .arg(home.path().join("leftover.log"))
        .arg("--pid-file")
        .arg(&pid_file)
        .arg("--stdin-socket")
        .arg(directory.join("stdin.sock"))
        .arg("--stdout-socket")
        .arg(directory.join("stdout.sock"))
        .arg("--stderr-socket")
        .arg(directory.join("stderr.sock"))
        .arg("--identifier")
        .arg(&identifier)
        .arg("--workspace")
        .arg(&canonical_workspace)
        .env("HOME", home.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let leftover_pid = leftover.id().context("the leftover's PID")?;
    wait_until(
        || {
            std::fs::read_to_string(&pid_file)
                .is_ok_and(|contents| contents.trim() == leftover_pid.to_string())
        },
        "the leftover project server starts",
    )
    .await?;

    let server = TestServer::start_in(home, workspace).await?;
    tokio::time::timeout(TIMEOUT, leftover.wait())
        .await
        .context("serve did not stop the leftover project server")??;
    let _session = greet(&server, "it-after-leftover").await?;
    let pid = server
        .project_server_pid()
        .context("serve started its own project server")?;
    assert_ne!(pid, leftover_pid);
    Ok(())
}

/// The path of SSH, Docker and WSL, which `serve` never takes: a proxy without `--reconnect`
/// replaces the project server, whoever started it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn proxies_without_reconnect_still_replace_the_project_server() -> Result<()> {
    let server = TestServer::start().await?;
    let _session = greet(&server, "it-ssh").await?;
    let pid_file = server
        .project_server_pid_file()
        .context("the project server started")?;
    let pid = server
        .project_server_pid()
        .context("the project server wrote its PID")?;
    let identifier = pid_file
        .parent()
        .and_then(Path::file_name)
        .context("the directory of the project server")?;

    let mut proxy = tokio::process::Command::new(env!("CARGO_BIN_EXE_remote-server"))
        .arg("proxy")
        .arg("--identifier")
        .arg(identifier)
        .env("HOME", server.home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    wait_until(
        || {
            server
                .project_server_pid()
                .is_some_and(|new_pid| new_pid != pid)
        },
        "the proxy starts a project server of its own",
    )
    .await?;
    wait_until(|| !is_running(pid), "the proxy stops the previous one").await?;

    proxy.kill().await?;
    if let Some(new_pid) = server.project_server_pid() {
        send_signal(new_pid, nix::sys::signal::Signal::SIGTERM)?;
    }
    Ok(())
}

/// With `--prewarm`, the project server starts with `serve` and opens the workspace before any
/// client: the first one finds it running, the worktree scanned.
#[tokio::test(flavor = "multi_thread")]
async fn prewarmed_project_server_is_ready_before_any_client() -> Result<()> {
    // No language matches, so that the test downloads no language server.
    let server = TestServer::start_with(&[], &["--prewarm", "no-such-language"]).await?;
    let readiness_url = format!("http://127.0.0.1:{}/readyz", server.health_port);
    let mut readiness = serde_json::Value::Null;
    wait_until_async(
        async || {
            readiness = serde_json::from_str(&reqwest_get(&readiness_url).await?)?;
            Ok(readiness["ready"] == true)
        },
        "the prewarmed project server is ready",
    )
    .await?;
    let pid = server
        .project_server_pid()
        .context("the project server started before any client")?;
    assert_eq!(readiness["project_server"]["pid"], pid);
    assert_eq!(readiness["prewarm"]["state"], "done");

    let mut session = greet(&server, "it-prewarm").await?;
    session
        .send(
            proto::AddWorktree {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                path: server.workspace.path().to_string_lossy().into_owned(),
                visible: true,
            }
            .into_envelope(1, None, None),
        )
        .await?;
    let mut entries = std::collections::HashSet::new();
    let mut answered = false;
    loop {
        let envelope = session.receive().await?;
        match envelope.payload {
            Some(proto::envelope::Payload::AddWorktreeResponse(_))
                if envelope.responding_to == Some(1) =>
            {
                answered = true;
            }
            Some(proto::envelope::Payload::UpdateWorktree(update)) => {
                entries.extend(update.updated_entries.iter().map(|entry| entry.id));
                if update.is_last_update {
                    break;
                }
            }
            Some(proto::envelope::Payload::Error(error)) => {
                anyhow::bail!("server error: {}", error.message)
            }
            _ => {}
        }
    }
    assert!(
        answered,
        "the worktree is added before its snapshot is sent"
    );
    assert_eq!(entries.len(), 2, "the workspace and its main.rs");
    assert_eq!(server.project_server_pid(), Some(pid));
    Ok(())
}

async fn wait_until_async(
    mut condition: impl AsyncFnMut() -> Result<bool>,
    what: &str,
) -> Result<()> {
    let started = std::time::Instant::now();
    loop {
        match condition().await {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) if started.elapsed() > TIMEOUT => return Err(error),
            Err(_) => {}
        }
        anyhow::ensure!(
            started.elapsed() < TIMEOUT,
            "timed out waiting until {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}
