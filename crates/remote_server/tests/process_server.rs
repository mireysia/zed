//! End-to-end tests of the terminals of the project server, through `remote-server serve` on
//! loopback: opened by a request on the control stream, used through a process stream.

#![cfg(unix)]

#[path = "support/test_server.rs"]
mod test_server;

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use remote::{
    process_stream::{MAX_INPUT_LEN, MAX_SERVER_FRAME_LEN, read_frame, write_frame},
    web_transport,
};
use rpc::proto::{
    self, EnvelopedMessage as _, REMOTE_SERVER_PROJECT_ID, terminal_client_frame,
    terminal_closed::Reason as CloseReason, terminal_server_frame, terminal_signal,
};
use uuid::Uuid;

use test_server::{Session, TIMEOUT, TestServer};

/// A session to the project server, through which terminals are opened.
struct TerminalSession {
    session: Session,
    next_message_id: u32,
}

impl TerminalSession {
    async fn start(server: &TestServer, identifier: &str) -> Result<Self> {
        let mut session = server.open(identifier, false).await?;
        session
            .send(proto::RemoteStarted {}.into_envelope(0, None, None))
            .await?;
        session.receive_ack(0).await?;
        Ok(Self {
            session,
            next_message_id: 1,
        })
    }

    async fn open(&mut self, request: proto::TerminalOpen) -> Result<proto::TerminalOpenResponse> {
        let id = self.next_message_id;
        self.next_message_id += 1;
        self.session
            .send(request.into_envelope(id, None, None))
            .await?;
        loop {
            let envelope = self.session.receive().await?;
            if envelope.responding_to != Some(id) {
                continue;
            }
            match envelope.payload {
                Some(proto::envelope::Payload::TerminalOpenResponse(response)) => {
                    return Ok(response);
                }
                Some(proto::envelope::Payload::Error(error)) => {
                    anyhow::bail!("{}", error.message)
                }
                payload => anyhow::bail!("unexpected response {payload:?}"),
            }
        }
    }

    async fn attach(&self, terminal_id: &str, resume_offset: Option<u64>) -> Result<Terminal> {
        let (send, recv) = web_transport::open_process_stream(&self.session.connection).await?;
        let mut terminal = Terminal {
            send,
            recv,
            buffer: Vec::new(),
            output: Vec::new(),
            next_offset: None,
        };
        terminal
            .send(terminal_client_frame::Frame::Attach(
                proto::TerminalAttach {
                    terminal_id: terminal_id.to_string(),
                    resume_offset,
                    history_lines: None,
                    size: None,
                },
            ))
            .await?;
        Ok(terminal)
    }
}

fn shell_command(terminal_id: &str, script: &str) -> proto::TerminalOpen {
    proto::TerminalOpen {
        project_id: REMOTE_SERVER_PROJECT_ID,
        terminal_id: terminal_id.to_string(),
        pty: true,
        program: Some("/bin/sh".to_string()),
        args: vec!["-c".to_string(), script.to_string()],
        ..Default::default()
    }
}

fn interactive_shell(terminal_id: &str, cols: u32, rows: u32) -> proto::TerminalOpen {
    proto::TerminalOpen {
        project_id: REMOTE_SERVER_PROJECT_ID,
        terminal_id: terminal_id.to_string(),
        pty: true,
        program: Some("/bin/sh".to_string()),
        size: Some(size(cols, rows)),
        ..Default::default()
    }
}

fn size(cols: u32, rows: u32) -> proto::TerminalSize {
    proto::TerminalSize {
        cols,
        rows,
        cell_width: 8,
        cell_height: 16,
    }
}

fn new_terminal_id() -> String {
    Uuid::new_v4().to_string()
}

/// A process stream attached to a terminal.
struct Terminal {
    send: wtransport::SendStream,
    recv: wtransport::RecvStream,
    buffer: Vec<u8>,
    output: Vec<u8>,
    next_offset: Option<u64>,
}

enum Event {
    Output,
    Exit(proto::TerminalExit),
    Closed(CloseReason),
    End,
}

impl Terminal {
    async fn send(&mut self, frame: terminal_client_frame::Frame) -> Result<()> {
        let mut buffer = Vec::new();
        write_frame(
            &mut self.send,
            &mut buffer,
            &proto::TerminalClientFrame { frame: Some(frame) },
        )
        .await
    }

    async fn input(&mut self, text: &str) -> Result<()> {
        self.send(terminal_client_frame::Frame::Input(proto::TerminalInput {
            data: text.as_bytes().to_vec(),
            input_seq: 0,
        }))
        .await
    }

    async fn signal(
        &mut self,
        signal: terminal_signal::Signal,
        target: terminal_signal::Target,
    ) -> Result<()> {
        self.send(terminal_client_frame::Frame::Signal(
            proto::TerminalSignal {
                signal: signal.into(),
                target: target.into(),
            },
        ))
        .await
    }

    async fn next_event(&mut self, deadline: Instant) -> Result<Event> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let frame = tokio::time::timeout(
                remaining,
                read_frame::<proto::TerminalServerFrame, _>(
                    &mut self.recv,
                    &mut self.buffer,
                    MAX_SERVER_FRAME_LEN,
                ),
            )
            .await
            .with_context(|| {
                format!(
                    "timed out, output so far: {:?}",
                    String::from_utf8_lossy(&self.output)
                )
            })??;
            let Some(frame) = frame else {
                return Ok(Event::End);
            };
            match frame.frame.context("a frame of an unknown kind")? {
                terminal_server_frame::Frame::Output(output) => {
                    if let Some(next_offset) = self.next_offset {
                        assert_eq!(output.offset, next_offset, "output offsets are contiguous");
                    }
                    self.next_offset = Some(output.offset + output.data.len() as u64);
                    self.output.extend_from_slice(&output.data);
                    return Ok(Event::Output);
                }
                terminal_server_frame::Frame::Exit(exit) => return Ok(Event::Exit(exit)),
                terminal_server_frame::Frame::Closed(closed) => {
                    return Ok(Event::Closed(
                        CloseReason::try_from(closed.reason).context("unknown close reason")?,
                    ));
                }
                terminal_server_frame::Frame::Metadata(_)
                | terminal_server_frame::Frame::Snapshot(_) => {}
            }
        }
    }

    fn output_text(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }

    /// Reads output until it contains `needle` after the output already read.
    async fn read_until(&mut self, needle: &str) -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        let start = self.output.len();
        loop {
            if String::from_utf8_lossy(&self.output[start..]).contains(needle) {
                return Ok(());
            }
            match self.next_event(deadline).await? {
                Event::Output => {}
                Event::Exit(exit) => anyhow::bail!(
                    "exited with {exit:?} before {needle:?}: {:?}",
                    self.output_text()
                ),
                Event::Closed(reason) => anyhow::bail!("closed ({reason:?}) before {needle:?}"),
                Event::End => anyhow::bail!("stream ended before {needle:?}"),
            }
        }
    }

    async fn wait_for_exit(&mut self) -> Result<proto::TerminalExit> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.next_event(deadline).await? {
                Event::Output => {}
                Event::Exit(exit) => return Ok(exit),
                Event::Closed(reason) => anyhow::bail!("closed ({reason:?}) before exiting"),
                Event::End => anyhow::bail!("stream ended before exiting"),
            }
        }
    }

    async fn wait_for_closed(&mut self) -> Result<CloseReason> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.next_event(deadline).await? {
                Event::Output | Event::Exit(_) => {}
                Event::Closed(reason) => return Ok(reason),
                Event::End => anyhow::bail!("stream ended without being closed"),
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_are_opened_once_per_id() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-open").await?;
    let terminal_id = new_terminal_id();

    let opened = session
        .open(shell_command(&terminal_id, "sleep 60"))
        .await?;
    assert!(opened.created);
    assert!(opened.pid > 0);
    assert_eq!(opened.program, "/bin/sh");

    let reopened = session.open(shell_command(&terminal_id, "exit 1")).await?;
    assert!(!reopened.created, "the same id finds the same terminal");
    assert_eq!(reopened.pid, opened.pid);

    let other = session
        .open(shell_command(&new_terminal_id(), "sleep 60"))
        .await?;
    assert!(other.created);
    assert_ne!(other.pid, opened.pid);

    for invalid in [
        proto::TerminalOpen {
            terminal_id: "not-a-uuid".to_string(),
            ..shell_command("", "true")
        },
        proto::TerminalOpen {
            pty: false,
            ..shell_command(&new_terminal_id(), "true")
        },
        proto::TerminalOpen {
            cwd: Some("/nonexistent/directory".to_string()),
            ..shell_command(&new_terminal_id(), "true")
        },
        proto::TerminalOpen {
            program: Some("/nonexistent/program".to_string()),
            ..shell_command(&new_terminal_id(), "true")
        },
    ] {
        assert!(
            session.open(invalid.clone()).await.is_err(),
            "{invalid:?} must be refused"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_report_how_they_exit() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-exit").await?;

    let terminal_id = new_terminal_id();
    session
        .open(shell_command(
            &terminal_id,
            "echo hello from the terminal; exit 3",
        ))
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    let exit = terminal.wait_for_exit().await?;
    assert_eq!(exit.code, Some(3));
    assert_eq!(exit.signal, None);
    assert!(
        terminal.output_text().contains("hello from the terminal"),
        "the output comes before the exit: {:?}",
        terminal.output_text()
    );

    let reopened = session.open(shell_command(&terminal_id, "true")).await?;
    assert!(!reopened.created);
    assert_eq!(reopened.exit.and_then(|exit| exit.code), Some(3));

    let terminal_id = new_terminal_id();
    session
        .open(shell_command(&terminal_id, "echo ready; sleep 60"))
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.read_until("ready").await?;
    terminal
        .signal(
            terminal_signal::Signal::Kill,
            terminal_signal::Target::Shell,
        )
        .await?;
    let exit = terminal.wait_for_exit().await?;
    assert_eq!(exit.signal, Some(libc::SIGKILL));
    assert_eq!(exit.code, None);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_are_resized_within_bounds() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-resize").await?;
    let terminal_id = new_terminal_id();
    session
        .open(interactive_shell(&terminal_id, 120, 40))
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;

    terminal.input("stty size\n").await?;
    terminal.read_until("40 120").await?;

    terminal
        .send(terminal_client_frame::Frame::Resize(size(100, 30)))
        .await?;
    terminal.input("stty size\n").await?;
    terminal.read_until("30 100").await?;

    terminal
        .send(terminal_client_frame::Frame::Resize(size(100_000, 0)))
        .await?;
    terminal.input("stty size\n").await?;
    terminal.read_until("1 1024").await?;

    terminal.input("exit 0\n").await?;
    assert_eq!(terminal.wait_for_exit().await?.code, Some(0));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_outlive_their_streams() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-reattach").await?;
    let terminal_id = new_terminal_id();
    session
        .open(shell_command(
            &terminal_id,
            "echo first; read line; echo \"got $line\"",
        ))
        .await?;

    let mut first = session.attach(&terminal_id, Some(0)).await?;
    first.read_until("first").await?;
    let mut second = session.attach(&terminal_id, Some(0)).await?;
    assert_eq!(
        first.wait_for_closed().await?,
        CloseReason::TakenOver,
        "the latest attachment wins"
    );
    second.read_until("first").await?;
    drop(second);

    let mut third = session.attach(&terminal_id, Some(0)).await?;
    third.read_until("first").await?;
    third.input("second\n").await?;
    third.read_until("got second").await?;
    assert_eq!(third.wait_for_exit().await?.code, Some(0));

    let mut unknown = session.attach(&new_terminal_id(), None).await?;
    assert_eq!(
        unknown.wait_for_closed().await?,
        CloseReason::UnknownTerminal
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn programs_that_ignore_their_input_do_not_block_the_terminal() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-flooded-input").await?;
    let terminal_id = new_terminal_id();
    session
        .open(shell_command(
            &terminal_id,
            "trap 'stty size' WINCH; echo ready; while :; do sleep 0.1; done",
        ))
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.read_until("ready").await?;

    let chunk = vec![b'x'; MAX_INPUT_LEN];
    for input_seq in 0..16 {
        terminal
            .send(terminal_client_frame::Frame::Input(proto::TerminalInput {
                data: chunk.clone(),
                input_seq,
            }))
            .await?;
    }
    terminal
        .send(terminal_client_frame::Frame::Resize(size(77, 33)))
        .await?;
    terminal.read_until("33 77").await?;

    let other_id = new_terminal_id();
    session
        .open(shell_command(&other_id, "echo still responsive"))
        .await?;
    let mut other = session.attach(&other_id, Some(0)).await?;
    other.read_until("still responsive").await?;

    terminal
        .signal(
            terminal_signal::Signal::Interrupt,
            terminal_signal::Target::Foreground,
        )
        .await?;
    let exit = terminal.wait_for_exit().await?;
    assert!(
        exit.signal == Some(libc::SIGINT) || exit.code == Some(128 + libc::SIGINT),
        "interrupted: {exit:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_build_their_environment() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-environment").await?;
    let terminal_id = new_terminal_id();
    session
        .open(proto::TerminalOpen {
            env: [("FROM_CLIENT".to_string(), "client value".to_string())].into(),
            ..shell_command(&terminal_id, "env; echo END_OF_ENV")
        })
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.read_until("END_OF_ENV").await?;
    let output = terminal.output_text();
    let variables = output.lines().map(str::trim_end).collect::<Vec<_>>();
    for expected in [
        format!("ZED_TERM_ID={terminal_id}"),
        "FROM_CLIENT=client value".to_string(),
        "TERM=xterm-256color".to_string(),
        "TERM_PROGRAM=zed".to_string(),
    ] {
        assert!(
            variables.contains(&expected.as_str()),
            "{expected} missing from {variables:?}"
        );
    }
    assert!(
        !variables.iter().any(|variable| {
            variable.starts_with("ZED_WEB_")
                || variable.starts_with("ZED_REMOTE_SERVER_")
                || variable.contains("server only")
        }),
        "the terminal sees the configuration of the servers: {variables:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_detached_for_too_long_are_hung_up() -> Result<()> {
    let server =
        TestServer::start_with_env(&[("ZED_REMOTE_SERVER_TERMINAL_DETACHED_SECS", "1")]).await?;
    let mut session = TerminalSession::start(&server, "it-detached").await?;
    let terminal_id = new_terminal_id();
    session
        .open(shell_command(&terminal_id, "sleep 60"))
        .await?;

    tokio::time::sleep(Duration::from_secs(3)).await;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    let exit = terminal.wait_for_exit().await?;
    assert_eq!(exit.signal, Some(libc::SIGHUP));
    Ok(())
}
