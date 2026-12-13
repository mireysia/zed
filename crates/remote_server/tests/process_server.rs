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
    self, EnvelopedMessage as _, REMOTE_SERVER_PROJECT_ID, RequestMessage, terminal_client_frame,
    terminal_close_response::Outcome as CloseOutcome, terminal_closed::Reason as CloseReason,
    terminal_server_frame, terminal_signal,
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

    async fn request<T: RequestMessage>(&mut self, request: T) -> Result<T::Response> {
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
            if let Some(proto::envelope::Payload::Error(error)) = &envelope.payload {
                anyhow::bail!("{}", error.message)
            }
            return T::Response::from_envelope(envelope).context("unexpected response");
        }
    }

    async fn open(&mut self, request: proto::TerminalOpen) -> Result<proto::TerminalOpenResponse> {
        self.request(request).await
    }

    async fn close(
        &mut self,
        terminal_id: &str,
        client_id: &str,
        force: bool,
    ) -> Result<CloseOutcome> {
        let response = self
            .request(proto::TerminalClose {
                project_id: REMOTE_SERVER_PROJECT_ID,
                terminal_id: terminal_id.to_string(),
                client_id: client_id.to_string(),
                force,
            })
            .await?;
        Ok(response.outcome())
    }

    async fn list(&mut self) -> Result<Vec<proto::TerminalInfo>> {
        Ok(self
            .request(proto::TerminalList {
                project_id: REMOTE_SERVER_PROJECT_ID,
            })
            .await?
            .terminals)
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
        self.attach_as(terminal_id, resume_offset, "").await
    }

    /// Attaches as the client `client_id`, which then owns the terminal unless it is empty.
    async fn attach_as(
        &self,
        terminal_id: &str,
        resume_offset: Option<u64>,
        client_id: &str,
    ) -> Result<Terminal> {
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
                    client_id: client_id.to_string(),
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
        self.input_numbered(text, 0).await
    }

    async fn input_numbered(&mut self, text: &str, input_seq: u64) -> Result<()> {
        self.send(terminal_client_frame::Frame::Input(proto::TerminalInput {
            data: text.as_bytes().to_vec(),
            input_seq,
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

    /// Waits for the first frame, metadata, which the server sends once the attachment took
    /// effect: a request on the control stream may otherwise reach the server before it.
    async fn wait_until_attached(&mut self) -> Result<()> {
        let frame = tokio::time::timeout(
            TIMEOUT,
            read_frame::<proto::TerminalServerFrame, _>(
                &mut self.recv,
                &mut self.buffer,
                MAX_SERVER_FRAME_LEN,
            ),
        )
        .await
        .context("timed out waiting for the attachment")??
        .context("the stream ended before the attachment")?;
        match frame.frame {
            Some(terminal_server_frame::Frame::Metadata(metadata)) => {
                self.metadata.push(metadata);
                Ok(())
            }
            frame => anyhow::bail!("expected metadata first, got {frame:?}"),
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

/// The client that opened or attached a terminal last owns it, and only the owner closes it:
/// a client never ends a terminal that another one took over.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_owner_closes_a_terminal() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-close").await?;
    let terminal_id = new_terminal_id();
    session
        .open(proto::TerminalOpen {
            client_id: "first".to_string(),
            ..shell_command(&terminal_id, "sleep 60")
        })
        .await?;
    let mut watcher = session.attach(&terminal_id, Some(0)).await?;
    assert_eq!(
        session.close(&terminal_id, "second", false).await?,
        CloseOutcome::OwnedElsewhere
    );
    assert_eq!(
        session.close(&terminal_id, "first", false).await?,
        CloseOutcome::Closed
    );
    assert_eq!(watcher.wait_for_exit().await?.signal, Some(libc::SIGHUP));
    assert_eq!(
        session.close(&new_terminal_id(), "first", false).await?,
        CloseOutcome::Unknown
    );

    let taken_id = new_terminal_id();
    session
        .open(proto::TerminalOpen {
            client_id: "first".to_string(),
            ..shell_command(&taken_id, "sleep 60")
        })
        .await?;
    let mut taker = session.attach_as(&taken_id, Some(0), "second").await?;
    taker.wait_until_attached().await?;
    assert_eq!(
        session.close(&taken_id, "first", false).await?,
        CloseOutcome::OwnedElsewhere,
        "the terminal was taken over"
    );
    assert_eq!(
        session.close(&taken_id, "first", true).await?,
        CloseOutcome::Closed,
        "forced"
    );
    assert_eq!(taker.wait_for_exit().await?.signal, Some(libc::SIGHUP));

    let ignoring_id = new_terminal_id();
    session
        .open(proto::TerminalOpen {
            client_id: "first".to_string(),
            ..shell_command(&ignoring_id, "trap '' HUP; echo ready; sleep 60")
        })
        .await?;
    let mut ignoring = session.attach(&ignoring_id, Some(0)).await?;
    ignoring.read_until("ready").await?;
    session.close(&ignoring_id, "first", false).await?;
    assert_eq!(
        ignoring.wait_for_exit().await?.signal,
        Some(libc::SIGKILL),
        "killed when it ignores the hangup"
    );

    assert!(
        session.list().await?.is_empty(),
        "closed terminals are not listed"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn terminals_are_listed() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-list").await?;
    let running_id = new_terminal_id();
    let running = session
        .open(proto::TerminalOpen {
            client_id: "client".to_string(),
            persistent: true,
            ..shell_command(&running_id, "sleep 60")
        })
        .await?;
    let exited_id = new_terminal_id();
    let exited = session
        .open(proto::TerminalOpen {
            client_id: "client".to_string(),
            ..shell_command(&exited_id, "exit 3")
        })
        .await?;
    let mut attached = session.attach(&running_id, Some(0)).await?;
    attached.wait_until_attached().await?;
    let mut terminal = session.attach(&exited_id, Some(0)).await?;
    assert_eq!(terminal.wait_for_exit().await?.code, Some(3));
    drop(terminal);

    let deadline = Instant::now() + TIMEOUT;
    let terminals = loop {
        let terminals = session.list().await?;
        // The detachment from the exited terminal reaches the host on its own time.
        if terminals
            .iter()
            .all(|terminal| terminal.terminal_id == running_id || terminal.detached_secs.is_some())
            || Instant::now() > deadline
        {
            break terminals;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let describe = |terminal: &proto::TerminalInfo| {
        (
            terminal.terminal_id.clone(),
            terminal.pid,
            terminal.attached,
            terminal.detached_secs.is_some(),
            terminal.exit.and_then(|exit| exit.code),
            terminal.persistent,
        )
    };
    let mut expected = vec![
        (running_id, running.pid, true, false, None, true),
        (exited_id, exited.pid, false, true, Some(3), false),
    ];
    expected.sort_by_key(|(_, pid, ..)| *pid);
    assert_eq!(terminals.iter().map(describe).collect::<Vec<_>>(), expected);
    Ok(())
}

/// A client that quits says goodbye: the terminals it will look for again keep running, the
/// others end sooner than after a network failure.
#[tokio::test(flavor = "multi_thread")]
async fn terminals_left_by_their_client_end_sooner() -> Result<()> {
    let server =
        TestServer::start_with_env(&[("ZED_REMOTE_SERVER_TERMINAL_GOODBYE_SECS", "1")]).await?;
    let identifier = "it-goodbye";
    let mut session = TerminalSession::start(&server, identifier).await?;
    let persistent_id = new_terminal_id();
    let open_persistent = proto::TerminalOpen {
        client_id: "client".to_string(),
        persistent: true,
        ..shell_command(&persistent_id, "sleep 60")
    };
    session.open(open_persistent.clone()).await?;
    let left_id = new_terminal_id();
    session
        .open(proto::TerminalOpen {
            client_id: "client".to_string(),
            ..shell_command(&left_id, "sleep 60")
        })
        .await?;
    session.shut_down().await?;

    tokio::time::sleep(Duration::from_secs(3)).await;
    let mut session = TerminalSession::start(&server, identifier).await?;
    let mut left = session.attach(&left_id, None).await?;
    assert_eq!(left.wait_for_exit().await?.signal, Some(libc::SIGHUP));
    assert!(
        !session.open(open_persistent).await?.created,
        "the persistent terminal still runs"
    );
    Ok(())
}

/// A client sends again the input it was not sure the program got, after a lost connection:
/// the host skips what it received already from that client.
#[tokio::test(flavor = "multi_thread")]
async fn input_sent_again_is_not_repeated() -> Result<()> {
    let server = TestServer::start().await?;
    let mut session = TerminalSession::start(&server, "it-input").await?;
    let terminal_id = new_terminal_id();
    session
        .open(proto::TerminalOpen {
            client_id: "client".to_string(),
            ..shell_command(&terminal_id, "while read line; do echo \"got:$line\"; done")
        })
        .await?;
    let mut first = session.attach_as(&terminal_id, Some(0), "client").await?;
    first.input_numbered("one\n", 1).await?;
    first.input_numbered("two\n", 2).await?;
    first.read_until("got:two").await?;
    let resume_offset = first.next_offset;
    drop(first);

    let mut second = session
        .attach_as(&terminal_id, resume_offset, "client")
        .await?;
    second.input_numbered("one\n", 1).await?;
    second.input_numbered("two\n", 2).await?;
    second.input_numbered("three\n", 3).await?;
    second.read_until("got:three").await?;
    let output = second.output_text();
    assert!(
        !output.contains("got:one") && !output.contains("got:two"),
        "input received already is skipped: {output:?}"
    );
    drop(second);

    let mut other = session.attach_as(&terminal_id, None, "other").await?;
    other.input_numbered("four\n", 1).await?;
    other.read_until("got:four").await?;
    drop(other);

    // The first client takes the terminal back, with input it sent before.
    let mut back = session.attach_as(&terminal_id, None, "client").await?;
    back.input_numbered("three\n", 3).await?;
    back.input_numbered("five\n", 4).await?;
    back.read_until("got:five").await?;
    let output = back.output_text();
    assert_eq!(
        output.matches("got:three").count(),
        1,
        "the snapshot shows it once, and it is not repeated: {output:?}"
    );
    Ok(())
}

/// A process host without terminals exits, and one whose sockets were removed ends its
/// terminals and exits: nothing can reach it anymore.
#[tokio::test(flavor = "multi_thread")]
async fn process_hosts_exit_when_unused() -> Result<()> {
    let server = TestServer::start_with_env(&[
        ("ZED_REMOTE_SERVER_PROCESS_HOST_IDLE_SECS", "1"),
        ("ZED_REMOTE_SERVER_TERMINAL_EXITED_SECS", "0"),
    ])
    .await?;
    let mut session = TerminalSession::start(&server, "it-idle-host").await?;
    let terminal_id = new_terminal_id();
    session.open(shell_command(&terminal_id, "exit 0")).await?;
    let host_socket = find_file(server.home.path(), "host.sock").context("a host socket")?;
    wait_for(TIMEOUT, || !host_socket.exists())
        .await
        .context("the idle process host did not exit")?;

    let terminal_id = new_terminal_id();
    session
        .open(shell_command(&terminal_id, "sleep 60"))
        .await?;
    let mut terminal = session.attach(&terminal_id, Some(0)).await?;
    let host_socket = find_file(server.home.path(), "host.sock").context("a host socket")?;
    std::fs::remove_file(&host_socket)?;
    assert_eq!(terminal.wait_for_closed().await?, CloseReason::Shutdown);
    let process_socket = host_socket.with_file_name("process.sock");
    wait_for(TIMEOUT, || !process_socket.exists())
        .await
        .context("the orphaned process host did not exit")?;
    Ok(())
}

fn find_file(directory: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    for entry in std::fs::read_dir(directory).ok()?.flatten() {
        let path = entry.path();
        if path.file_name().is_some_and(|file_name| file_name == name) {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_file(&path, name)
        {
            return Some(found);
        }
    }
    None
}

async fn wait_for(timeout: Duration, condition: impl Fn() -> bool) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while !condition() {
        anyhow::ensure!(Instant::now() < deadline, "timed out");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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

/// Zed in the tests: a remote client over WebTransport, and terminals in windows of the test
/// app, attached to terminals of the server through the same code as the editor.
mod zed {
    use std::{path::PathBuf, sync::Arc};

    use anyhow::Result;
    use askpass::EncryptedPassword;
    use futures::channel::oneshot;
    use gpui::{
        AppContext as _, AsyncApp, Entity, Task, TestAppContext, VisualTestContext, bounds, point,
        px, size,
    };
    use gpui_tokio::Tokio;
    use project::terminals::{ProcessServerTerminalRequest, open_process_server_terminal};
    use release_channel::ReleaseChannel;
    use remote::{
        ConnectionIdentifier, RemoteClient, RemoteClientDelegate, RemoteConnectionOptions,
        RemotePlatform,
    };
    use semver::Version;
    use terminal::{
        MouseInputMode, Terminal, TerminalBounds, TerminalBuilder, TerminalMode,
        remote_process::RemoteProcessStatus,
        terminal_settings::{AlternateScroll, CursorShape},
    };
    use util::paths::PathStyle;

    use super::{Duration, Instant, TIMEOUT, TestServer, test_server};

    /// Answers the prompt for the access token, as the user would.
    struct TokenDelegate;

    impl RemoteClientDelegate for TokenDelegate {
        fn ask_password(
            &self,
            _prompt: String,
            tx: oneshot::Sender<EncryptedPassword>,
            _cancellation: oneshot::Receiver<()>,
            _cx: &mut AsyncApp,
        ) {
            let token = EncryptedPassword::try_from(test_server::TOKEN).expect("a token");
            tx.send(token).ok();
        }

        fn get_download_url(
            &self,
            _platform: RemotePlatform,
            _release_channel: ReleaseChannel,
            _version: Option<Version>,
            _cx: &mut AsyncApp,
        ) -> Task<Result<Option<String>>> {
            Task::ready(Ok(None))
        }

        fn download_server_binary_locally(
            &self,
            _platform: RemotePlatform,
            _release_channel: ReleaseChannel,
            _version: Option<Version>,
            _cx: &mut AsyncApp,
        ) -> Task<Result<PathBuf>> {
            Task::ready(Err(anyhow::anyhow!("the server runs already")))
        }

        fn set_status(&self, _status: Option<&str>, _cx: &mut AsyncApp) {}
    }

    pub(super) fn init(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(|cx| {
            gpui_tokio::init(cx);
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            release_channel::init(Version::new(0, 0, 0), cx);
            let http_client = {
                let _guard = Tokio::handle(cx).enter();
                reqwest_client::ReqwestClient::new()
            };
            cx.set_http_client(Arc::new(http_client));
        });
    }

    pub(super) async fn start_server(cx: &mut TestAppContext) -> TestServer {
        cx.update(|cx| Tokio::spawn_result(cx, TestServer::start()))
            .await
            .expect("starting the server")
    }

    /// Connects Zed to `server`, as the workspace `workspace_id`.
    pub(super) async fn connect(
        server: &TestServer,
        workspace_id: i64,
        cx: &mut TestAppContext,
    ) -> Entity<RemoteClient> {
        let delegate: Arc<dyn RemoteClientDelegate> = Arc::new(TokenDelegate);
        let options = RemoteConnectionOptions::WebTransport(server.options.clone());
        let connection = remote::connect(options, delegate.clone(), &mut cx.to_async())
            .await
            .expect("connecting to the server");
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        cx.update(|cx| {
            RemoteClient::new(
                ConnectionIdentifier::Workspace(workspace_id),
                connection,
                cancel_rx,
                delegate,
                cx,
            )
        })
        .await
        .expect("starting the remote client")
        .expect("not cancelled")
    }

    /// A terminal of the server, opened or found again, in a window.
    pub(super) async fn open_terminal<'a>(
        client: &Entity<RemoteClient>,
        request: ProcessServerTerminalRequest,
        mode: TerminalMode,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Terminal>, bool, &'a mut VisualTestContext) {
        let opened = cx
            .update(|cx| open_process_server_terminal(client, request, cx))
            .await
            .expect("opening a terminal");
        let created = opened.created;
        let window = cx.add_empty_window();
        let builder = window.update(|_, cx| {
            TerminalBuilder::new_remote(
                opened.process,
                mode,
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
        (terminal, created, window)
    }

    /// Checks `condition` every millisecond, timed by Tokio: a timer of the test scheduler only
    /// fires when the scheduler wakes up, up to 100 ms late while it waits for other threads,
    /// and so does the task that reports new output.
    pub(super) async fn wait_until(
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

    pub(super) fn input(terminal: &Entity<Terminal>, text: &str, cx: &mut VisualTestContext) {
        let text = text.as_bytes().to_vec();
        terminal.update(cx, |terminal, _| terminal.input(text));
    }

    pub(super) fn resize(
        terminal: &Entity<Terminal>,
        columns: f32,
        lines: f32,
        cx: &mut VisualTestContext,
    ) {
        let terminal_bounds = TerminalBounds::new(
            px(20.),
            px(10.),
            bounds(
                point(px(0.), px(0.)),
                size(px(10. * columns), px(20. * lines)),
            ),
        );
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.set_size(terminal_bounds);
            terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
        });
    }

    pub(super) fn is_attached(terminal: &Terminal) -> bool {
        terminal.remote_process_status() == Some(RemoteProcessStatus::Attached)
    }

    pub(super) async fn stop(server: TestServer, cx: &mut TestAppContext) {
        cx.update(|cx| Tokio::spawn(cx, async move { drop(server) }))
            .await
            .expect("stopping the server");
    }
}

/// Zed's own terminal, opened on the server through a remote client: commands, echo, size,
/// foreground process, Ctrl-C and exit status.
#[gpui::test]
async fn zed_terminals_run_on_the_server(cx: &mut gpui::TestAppContext) {
    use project::terminals::ProcessServerTerminalRequest;
    use terminal::TerminalMode;

    zed::init(cx);
    let server = zed::start_server(cx).await;
    let client = zed::connect(&server, 1, cx).await;
    let (completion_tx, completion_rx) = async_channel::bounded(1);
    let (terminal, created, window) = zed::open_terminal(
        &client,
        ProcessServerTerminalRequest {
            program: Some("/bin/sh".to_string()),
            ..ProcessServerTerminalRequest::default()
        },
        TerminalMode::interactive_with_completion(completion_tx),
        cx,
    )
    .await;
    assert!(created);
    let pid = terminal.read_with(window, |terminal, _| {
        assert!(terminal.is_pty());
        terminal.process_id().expect("a process id")
    });

    zed::input(&terminal, "echo zed-$((6 * 7))\r", window);
    let command = zed::wait_until(
        &terminal,
        "a command",
        |terminal| terminal.get_content().contains("zed-42"),
        window,
    )
    .await;
    zed::input(&terminal, "k", window);
    let echo = zed::wait_until(
        &terminal,
        "the echo of a key",
        |terminal| terminal.get_content().trim_end().ends_with('k'),
        window,
    )
    .await;
    eprintln!("on loopback: command answered in {command:?}, key echoed in {echo:?}");
    // Erases the key from the line.
    zed::input(&terminal, "\x15", window);

    zed::resize(&terminal, 100., 30., window);
    zed::input(&terminal, "stty size\r", window);
    zed::wait_until(
        &terminal,
        "the new size",
        |terminal| terminal.get_content().contains("30 100"),
        window,
    )
    .await;

    zed::input(&terminal, "sleep 100\r", window);
    zed::wait_until(
        &terminal,
        "the foreground process",
        |terminal| terminal.foreground_process_command_name().as_deref() == Some("sleep"),
        window,
    )
    .await;
    zed::input(&terminal, "\x03", window);
    zed::input(&terminal, "echo interrupted-$((1 + 1))\r", window);
    let interrupt = zed::wait_until(
        &terminal,
        "the prompt after Ctrl-C",
        |terminal| terminal.get_content().contains("interrupted-2"),
        window,
    )
    .await;
    eprintln!("on loopback: Ctrl-C on sleep answered in {interrupt:?}");

    zed::input(&terminal, "exit 3\r", window);
    let status = completion_rx
        .recv()
        .await
        .expect("the terminal reports its exit")
        .expect("an exit status");
    assert_eq!(status.code(), Some(3));
    terminal.read_with(window, |terminal, _| {
        assert!(terminal.has_active_pty_resources());
        assert_eq!(terminal.process_id(), Some(pid));
    });

    drop(terminal);
    drop(client);
    zed::stop(server, cx).await;
}

/// A terminal of Zed attaches again after a lost connection, without losing or repeating the
/// output produced meanwhile, and a Zed that restarts finds it again with its screen.
#[gpui::test]
async fn zed_terminals_survive_a_lost_connection_and_a_restart(cx: &mut gpui::TestAppContext) {
    use project::terminals::ProcessServerTerminalRequest;
    use terminal::TerminalMode;

    zed::init(cx);
    let server = zed::start_server(cx).await;
    let client = zed::connect(&server, 2, cx).await;
    let (terminal, _, window) = zed::open_terminal(
        &client,
        ProcessServerTerminalRequest {
            program: Some("/bin/sh".to_string()),
            persistent: true,
            ..ProcessServerTerminalRequest::default()
        },
        TerminalMode::interactive(),
        cx,
    )
    .await;
    let (terminal_id, pid) = terminal.read_with(window, |terminal, _| {
        (
            terminal
                .remote_process_id()
                .expect("a terminal id")
                .to_string(),
            terminal.process_id().expect("a process id"),
        )
    });
    zed::input(&terminal, "echo ready-$((1 + 1))\r", window);
    zed::wait_until(
        &terminal,
        "the shell",
        |terminal| terminal.get_content().contains("ready-2"),
        window,
    )
    .await;

    // Output produced before, during and after the reconnection.
    zed::input(
        &terminal,
        "for i in 1 2 3 4 5 6 7 8; do echo tick-$((i * 11)); sleep 0.2; done\r",
        window,
    );
    zed::wait_until(
        &terminal,
        "the first tick",
        |terminal| terminal.get_content().contains("tick-11"),
        window,
    )
    .await;
    let statuses = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let _observation = window.update(|_, cx| {
        let statuses = statuses.clone();
        cx.observe(&terminal, move |terminal, cx| {
            let status = terminal.read(cx).remote_process_status();
            let mut statuses = statuses.borrow_mut();
            if statuses.last() != Some(&status) {
                statuses.push(status);
            }
        })
    });
    client.update(window, |client, cx| client.force_heartbeat_timeout(0, cx));
    let reconnected = zed::wait_until(
        &terminal,
        "the last tick",
        |terminal| terminal.get_content().contains("tick-88") && zed::is_attached(terminal),
        window,
    )
    .await;
    eprintln!("on loopback: reattached and caught up in {reconnected:?}");
    assert!(
        statuses.borrow().contains(&Some(
            terminal::remote_process::RemoteProcessStatus::Reconnecting
        )),
        "the connection was lost: {:?}",
        statuses.borrow()
    );
    let content = terminal.read_with(window, |terminal, _| terminal.get_content());
    for tick in 1..=8 {
        assert_eq!(
            content.matches(&format!("tick-{}\n", tick * 11)).count(),
            1,
            "tick {tick} exactly once: {content}"
        );
    }

    // Zed restarts: the window goes, its terminal is kept, and a new client replaces the
    // project server.
    terminal.update(window, |terminal, _| {
        terminal.set_keep_remote_process_on_release(true)
    });
    drop(terminal);
    drop(client);
    let client = zed::connect(&server, 2, cx).await;
    let (terminal, created, window) = zed::open_terminal(
        &client,
        ProcessServerTerminalRequest {
            terminal_id: Some(terminal_id.clone()),
            program: Some("/bin/sh".to_string()),
            persistent: true,
            ..ProcessServerTerminalRequest::default()
        },
        TerminalMode::interactive(),
        cx,
    )
    .await;
    assert!(!created, "the terminal is found again");
    zed::wait_until(
        &terminal,
        "the screen of the terminal",
        |terminal| terminal.get_content().contains("tick-88"),
        window,
    )
    .await;
    terminal.read_with(window, |terminal, _| {
        assert_eq!(terminal.process_id(), Some(pid));
        assert_eq!(terminal.remote_process_id(), Some(terminal_id.as_str()));
    });
    zed::input(&terminal, "echo again-$((2 + 2))\r", window);
    zed::wait_until(
        &terminal,
        "a command after the restart",
        |terminal| terminal.get_content().contains("again-4"),
        window,
    )
    .await;

    drop(terminal);
    drop(client);
    zed::stop(server, cx).await;
}
