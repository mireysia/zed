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

    /// Shuts the project server down, as a client that quits does, and waits for the end of the
    /// session.
    async fn shut_down(mut self) -> Result<()> {
        let id = self.next_message_id;
        self.next_message_id += 1;
        self.session
            .send(proto::ShutdownRemoteServer {}.into_envelope(id, None, None))
            .await?;
        self.session.close_reason().await;
        Ok(())
    }

    async fn attach(&self, terminal_id: &str, resume_offset: Option<u64>) -> Result<Terminal> {
        let (send, recv) = web_transport::open_process_stream(&self.session.connection).await?;
        let mut terminal = Terminal {
            send,
            recv,
            buffer: Vec::new(),
            output: Vec::new(),
            next_offset: None,
            snapshots: Vec::new(),
            metadata: Vec::new(),
            parse_delay: Duration::ZERO,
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

/// A process stream attached to a terminal, which acknowledges the output as it reads it.
struct Terminal {
    send: wtransport::SendStream,
    recv: wtransport::RecvStream,
    buffer: Vec<u8>,
    /// The output read, and the escape sequences of snapshots.
    output: Vec<u8>,
    next_offset: Option<u64>,
    snapshots: Vec<proto::TerminalSnapshot>,
    metadata: Vec<proto::TerminalMetadata>,
    /// How long parsing each frame takes, for clients slower than the output.
    parse_delay: Duration,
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
                    let next_offset = output.offset + output.data.len() as u64;
                    self.next_offset = Some(next_offset);
                    self.output.extend_from_slice(&output.data);
                    self.acknowledge(next_offset).await?;
                    return Ok(Event::Output);
                }
                terminal_server_frame::Frame::Snapshot(snapshot) => {
                    self.next_offset = Some(snapshot.offset);
                    self.output.extend_from_slice(&snapshot.vt);
                    self.acknowledge(snapshot.offset).await?;
                    self.snapshots.push(snapshot);
                    return Ok(Event::Output);
                }
                terminal_server_frame::Frame::Exit(exit) => return Ok(Event::Exit(exit)),
                terminal_server_frame::Frame::Closed(closed) => {
                    return Ok(Event::Closed(
                        CloseReason::try_from(closed.reason).context("unknown close reason")?,
                    ));
                }
                terminal_server_frame::Frame::Metadata(metadata) => self.metadata.push(metadata),
            }
        }
    }

    async fn acknowledge(&mut self, parsed_offset: u64) -> Result<()> {
        if !self.parse_delay.is_zero() {
            tokio::time::sleep(self.parse_delay).await;
        }
        self.send(terminal_client_frame::Frame::Ack(proto::TerminalAck {
            parsed_offset,
        }))
        .await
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

/// The process host keeps the terminals of a project server when a new client replaces the
/// project server, which kills it, and when the client quits, which shuts it down. Either way,
/// the next client finds them by their id.
#[tokio::test(flavor = "multi_thread")]
async fn terminals_outlive_their_project_server() -> Result<()> {
    let server = TestServer::start().await?;
    let identifier = "it-host";
    let mut session = TerminalSession::start(&server, identifier).await?;
    let terminal_id = new_terminal_id();
    let opened = session
        .open(interactive_shell(&terminal_id, 80, 24))
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.input("echo before-$((1 + 1))\n").await?;
    terminal.read_until("before-2").await?;
    drop(terminal);

    let mut session = TerminalSession::start(&server, identifier).await?;
    let reopened = session
        .open(interactive_shell(&terminal_id, 80, 24))
        .await?;
    assert!(
        !reopened.created,
        "the terminal survived the project server"
    );
    assert_eq!(reopened.pid, opened.pid);
    let mut terminal = session.attach(&terminal_id, None).await?;
    terminal.read_until("before-2").await?;
    assert_eq!(terminal.snapshots.len(), 1, "a new client gets a snapshot");
    drop(terminal);

    session.shut_down().await?;
    let mut session = TerminalSession::start(&server, identifier).await?;
    let reopened = session
        .open(interactive_shell(&terminal_id, 80, 24))
        .await?;
    assert!(
        !reopened.created,
        "the terminal survived the shutdown of the project server"
    );
    assert_eq!(reopened.pid, opened.pid);
    let mut terminal = session.attach(&terminal_id, None).await?;
    terminal.input("echo after-$((2 + 2))\n").await?;
    terminal.read_until("after-4").await?;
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

#[tokio::test(flavor = "multi_thread")]
async fn attaching_late_gets_a_snapshot_of_a_long_output() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-million-lines").await?;
    let terminal_id = new_terminal_id();
    session
        .open(shell_command(
            &terminal_id,
            "seq -f '%.0f' 1 1000000; echo END_OF_OUTPUT; sleep 60",
        ))
        .await?;

    // Waits for the end of the output without attaching, which would read it all.
    let mut terminal = loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut terminal = session.attach(&terminal_id, None).await?;
        terminal.next_event(Instant::now() + TIMEOUT).await?;
        if terminal.output_text().contains("END_OF_OUTPUT") {
            break terminal;
        }
    };
    let snapshot = terminal.snapshots.first().context("a full snapshot")?;
    assert_eq!(
        proto::terminal_snapshot::Kind::try_from(snapshot.kind)?,
        proto::terminal_snapshot::Kind::Full
    );
    let text = String::from_utf8_lossy(&snapshot.vt);
    // Each line ends with an erase of the rest of the line.
    assert!(text.contains("\r\n1000000\x1b[K"));
    assert!(text.contains("\r\n995000\x1b[K"), "in the history");
    assert!(
        !text.contains("\r\n980000\x1b[K"),
        "beyond the 10 000 lines of history"
    );
    assert!(
        snapshot.vt.len() < 2 * 1024 * 1024,
        "{} bytes",
        snapshot.vt.len()
    );
    assert!(snapshot.offset > 6_000_000, "after a million lines");

    // The output then resumes from the snapshot.
    terminal
        .signal(
            terminal_signal::Signal::Kill,
            terminal_signal::Target::Shell,
        )
        .await?;
    assert_eq!(terminal.wait_for_exit().await?.signal, Some(libc::SIGKILL));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshots_restore_the_alternate_screen() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-alternate-screen").await?;
    let terminal_id = new_terminal_id();
    session
        .open(shell_command(
            &terminal_id,
            "printf 'main screen\\n'; printf '\\033[?1049h\\033[2;3Halternate content'; \
             read line; printf '\\033[?1049lback'; sleep 60",
        ))
        .await?;
    let mut first = session.attach(&terminal_id, Some(0)).await?;
    first.read_until("alternate content").await?;
    drop(first);

    let mut terminal = session.attach(&terminal_id, None).await?;
    terminal.next_event(Instant::now() + TIMEOUT).await?;
    let snapshot = terminal.snapshots.first().context("a full snapshot")?;
    let text = String::from_utf8_lossy(&snapshot.vt).into_owned();
    let main = text.find("main screen").context("the primary screen")?;
    let switch = text.find("\x1b[?1049h").context("the switch")?;
    let alternate = text
        .find("alternate content")
        .context("the alternate screen")?;
    assert!(main < switch && switch < alternate, "{text:?}");

    terminal.input("\n").await?;
    terminal.read_until("back").await?;
    assert!(terminal.output_text().contains("\x1b[?1049l"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupting_a_flood_shows_the_prompt_quickly() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-flood").await?;
    let terminal_id = new_terminal_id();
    session
        .open(proto::TerminalOpen {
            env: [("PS1".to_string(), "READY> ".to_string())].into(),
            ..interactive_shell(&terminal_id, 120, 40)
        })
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.input("yes\n").await?;
    let flood_end = Instant::now() + Duration::from_secs(1);
    while Instant::now() < flood_end {
        terminal.next_event(flood_end + TIMEOUT).await?;
    }

    let interrupted = Instant::now();
    terminal.input("\x03echo DONE_$((40+2))\n").await?;
    terminal.read_until("DONE_42").await?;
    let delay = interrupted.elapsed();
    eprintln!(
        "prompt {delay:?} after the interrupt, {} refreshes",
        terminal.snapshots.len()
    );
    assert!(delay < Duration::from_secs(5), "{delay:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_forgets_the_output() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-clear").await?;
    let terminal_id = new_terminal_id();
    session
        .open(shell_command(
            &terminal_id,
            "echo the-secret-value; echo; read line; echo after-clear; sleep 60",
        ))
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.read_until("the-secret-value").await?;
    terminal
        .send(terminal_client_frame::Frame::Clear(proto::TerminalClear {}))
        .await?;
    terminal.input("\n").await?;
    terminal.read_until("after-clear").await?;
    drop(terminal);

    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.next_event(Instant::now() + TIMEOUT).await?;
    assert!(
        !terminal.snapshots.is_empty(),
        "the log no longer starts at 0"
    );
    let deadline = Instant::now() + Duration::from_secs(1);
    while let Ok(Event::Output) = terminal.next_event(deadline).await {}
    let text = terminal.output_text();
    assert!(text.contains("after-clear"), "{text:?}");
    assert!(!text.contains("the-secret-value"), "{text:?}");
    Ok(())
}

/// The terminal answers nothing: the client does, and it does not here.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_never_answers_the_program() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-no-answer").await?;
    let terminal_id = new_terminal_id();
    session
        .open(proto::TerminalOpen {
            program: Some("/bin/bash".to_string()),
            args: vec![
                "-c".to_string(),
                "stty raw -echo; printf '\\033[c\\033[5n\\033[6n\\033[14t\\033]10;?\\007\
                 \\033]4;1;?\\007\\033[?25$p'; read -t 1 -d '' answer; stty sane; \
                 printf 'got:%q\\n' \"$answer\""
                    .to_string(),
            ],
            ..shell_command(&terminal_id, "")
        })
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.read_until("got:").await?;
    terminal.wait_for_exit().await?;
    let text = terminal.output_text();
    assert!(text.contains("got:''"), "{text:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn huge_operating_system_commands_are_bounded() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-huge-osc").await?;
    let terminal_id = new_terminal_id();
    session
        .open(shell_command(
            &terminal_id,
            "printf '\\033]2;'; head -c 10485760 /dev/zero | tr '\\0' a; printf '\\007'; \
             echo after-the-title; sleep 60",
        ))
        .await?;
    let mut terminal = loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut terminal = session.attach(&terminal_id, None).await?;
        terminal.next_event(Instant::now() + TIMEOUT).await?;
        if terminal.output_text().contains("after-the-title") {
            break terminal;
        }
    };
    let snapshot = terminal.snapshots.first().context("a full snapshot")?;
    assert!(snapshot.vt.len() < 64 * 1024, "{} bytes", snapshot.vt.len());
    // The server still answers.
    terminal.input("").await?;
    let other_id = new_terminal_id();
    session
        .open(shell_command(&other_id, "echo responsive"))
        .await?;
    session
        .attach(&other_id, Some(0))
        .await?
        .read_until("responsive")
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn metadata_follows_the_terminal() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-metadata").await?;
    let terminal_id = new_terminal_id();
    let opened = session
        .open(shell_command(
            &terminal_id,
            "printf '\\033]2;my\\001 title\\007'; echo titled; sleep 60",
        ))
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.read_until("titled").await?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !terminal
        .metadata
        .iter()
        .any(|metadata| metadata.title.is_some())
    {
        if terminal.next_event(deadline).await.is_err() {
            break;
        }
    }
    assert_eq!(terminal.metadata[0].pid, Some(opened.pid));
    let title = terminal
        .metadata
        .iter()
        .find_map(|metadata| metadata.title.clone());
    assert_eq!(title.as_deref(), Some("my title"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_share_a_memory_budget() -> Result<()> {
    // A terminal of 200 columns takes about 50 MB once its history is full.
    let server = TestServer::start_with(&[], &["--terminal-memory-mb", "64"]).await?;
    let mut session = TerminalSession::start(&server, "it-budget").await?;
    let mut opened = 0;
    let mut refusal = None;
    for _ in 0..32 {
        let terminal_id = new_terminal_id();
        match session
            .open(proto::TerminalOpen {
                size: Some(size(200, 50)),
                ..shell_command(&terminal_id, "sleep 60")
            })
            .await
        {
            Ok(_) => opened += 1,
            Err(error) => {
                refusal = Some(error);
                break;
            }
        }
    }
    let refusal = refusal.context("the budget refuses terminals at some point")?;
    assert!(
        refusal.to_string().contains("not enough memory"),
        "{refusal:#}"
    );
    // Shortening the history of the detached terminals makes room for more than one.
    assert!(opened > 1, "{opened} terminals opened");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_clients_get_refreshes_instead_of_the_whole_output() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-slow-client").await?;
    let terminal_id = new_terminal_id();
    session
        .open(interactive_shell(&terminal_id, 120, 40))
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    terminal.parse_delay = Duration::from_millis(20);
    terminal.input("yes\n").await?;
    let flood_end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < flood_end {
        terminal.next_event(flood_end + TIMEOUT).await?;
    }
    terminal.parse_delay = Duration::ZERO;
    terminal.input("\x03echo DONE_$((40+2))\n").await?;
    terminal.read_until("DONE_42").await?;
    assert!(
        !terminal.snapshots.is_empty(),
        "a client slower than the output gets refreshes"
    );
    assert!(terminal.snapshots.iter().all(|snapshot| {
        proto::terminal_snapshot::Kind::try_from(snapshot.kind)
            == Ok(proto::terminal_snapshot::Kind::Refresh)
    }));
    // Far less than what `yes` wrote meanwhile.
    assert!(
        terminal.output.len() < 64 * 1024 * 1024,
        "{} bytes",
        terminal.output.len()
    );
    Ok(())
}

/// Zed's own terminal, in a window of the test app, attached to a terminal of the server
/// through the same code as the editor: process stream, translation of its frames, and
/// remote terminal.
#[gpui::test]
async fn zed_terminals_run_on_the_server(cx: &mut gpui::TestAppContext) {
    use gpui::{AppContext as _, Entity, VisualTestContext, bounds, point, px, size};
    use gpui_tokio::Tokio;
    use project::terminals::attach_process_server_terminal;
    use remote::process_stream;
    use terminal::{
        MouseInputMode, Terminal, TerminalBounds, TerminalBuilder, TerminalMode,
        terminal_settings::{AlternateScroll, CursorShape},
    };
    use util::paths::PathStyle;

    /// Checks `condition` every millisecond, timed by Tokio: a timer of the test scheduler only
    /// fires when the scheduler wakes up, up to 100 ms late while it waits for other threads,
    /// and so does the task that reports new output.
    async fn wait_until(
        terminal: &Entity<Terminal>,
        what: &str,
        condition: impl Fn(&Terminal) -> bool,
        cx: &mut VisualTestContext,
    ) -> Duration {
        let started = Instant::now();
        loop {
            let (done, content) = terminal.read_with(cx, |terminal, _| {
                (condition(terminal), terminal.get_content())
            });
            if done {
                return started.elapsed();
            }
            assert!(
                started.elapsed() < TIMEOUT,
                "timed out waiting for {what}: {content}"
            );
            cx.update(|_, cx| {
                Tokio::spawn(cx, async {
                    tokio::time::sleep(Duration::from_millis(1)).await
                })
            })
            .await
            .expect("sleeping on Tokio");
        }
    }

    fn input(terminal: &Entity<Terminal>, text: &str, cx: &mut VisualTestContext) {
        let text = text.as_bytes().to_vec();
        terminal.update(cx, |terminal, _| terminal.input(text));
    }

    cx.executor().allow_parking();
    cx.update(|cx| {
        gpui_tokio::init(cx);
        let settings_store = settings::SettingsStore::test(cx);
        cx.set_global(settings_store);
    });
    let terminal_id = new_terminal_id();
    let (server, session, response, stream) = cx
        .update(|cx| {
            let terminal_id = terminal_id.clone();
            Tokio::spawn_result(cx, async move {
                let server = TestServer::start().await?;
                let mut session = TerminalSession::start(&server, "it-zed").await?;
                let response = session
                    .open(interactive_shell(&terminal_id, 80, 24))
                    .await?;
                let (send, recv) =
                    web_transport::open_process_stream(&session.session.connection).await?;
                let (stream, io) = process_stream::connect(recv, send);
                tokio::spawn(io);
                anyhow::Ok((server, session, response, stream))
            })
        })
        .await
        .expect("opening a terminal on the server");

    let (completion_tx, completion_rx) = async_channel::bounded(1);
    let window = cx.add_empty_window();
    let builder = window.update(|_, cx| {
        TerminalBuilder::new_remote(
            attach_process_server_terminal(stream, terminal_id, &response),
            TerminalMode::interactive_with_completion(completion_tx),
            CursorShape::default(),
            AlternateScroll::On,
            None,
            Vec::new(),
            Duration::ZERO,
            0,
            Vec::new(),
            PathStyle::Unix,
            cx,
        )
    });
    let terminal = window.new(|cx| builder.subscribe(cx));
    terminal.read_with(window, |terminal, _| {
        assert!(terminal.is_pty());
        assert_eq!(terminal.process_id(), Some(response.pid));
    });

    input(&terminal, "echo zed-$((6 * 7))\r", window);
    let command = wait_until(
        &terminal,
        "a command",
        |terminal| terminal.get_content().contains("zed-42"),
        window,
    )
    .await;
    input(&terminal, "k", window);
    let echo = wait_until(
        &terminal,
        "the echo of a key",
        |terminal| terminal.get_content().trim_end().ends_with('k'),
        window,
    )
    .await;
    eprintln!("on loopback: command answered in {command:?}, key echoed in {echo:?}");
    // Erases the key from the line.
    input(&terminal, "\x15", window);

    let terminal_bounds = TerminalBounds::new(
        px(20.),
        px(10.),
        bounds(point(px(0.), px(0.)), size(px(1000.), px(600.))),
    );
    terminal.update_in(window, |terminal, window, cx| {
        terminal.set_size(terminal_bounds);
        terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
    });
    input(&terminal, "stty size\r", window);
    wait_until(
        &terminal,
        "the new size",
        |terminal| terminal.get_content().contains("30 100"),
        window,
    )
    .await;

    input(&terminal, "sleep 100\r", window);
    wait_until(
        &terminal,
        "the foreground process",
        |terminal| terminal.foreground_process_command_name().as_deref() == Some("sleep"),
        window,
    )
    .await;
    input(&terminal, "\x03", window);
    input(&terminal, "echo interrupted-$((1 + 1))\r", window);
    let interrupt = wait_until(
        &terminal,
        "the prompt after Ctrl-C",
        |terminal| terminal.get_content().contains("interrupted-2"),
        window,
    )
    .await;
    eprintln!("on loopback: Ctrl-C on sleep answered in {interrupt:?}");

    input(&terminal, "exit 3\r", window);
    let status = completion_rx
        .recv()
        .await
        .expect("the terminal reports its exit")
        .expect("an exit status");
    assert_eq!(status.code(), Some(3));
    terminal.read_with(window, |terminal, _| {
        assert!(terminal.has_active_pty_resources());
    });

    drop(terminal);
    window
        .update(|_, cx| Tokio::spawn(cx, async move { drop((server, session)) }))
        .await
        .expect("stopping the server");
}
