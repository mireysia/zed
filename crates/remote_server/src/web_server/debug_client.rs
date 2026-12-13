//! `zed-web-server debug-client`: checks a `serve` endpoint from the command line, without Zed.

use std::{
    collections::HashSet,
    io::{IsTerminal as _, Write as _},
    os::fd::AsRawFd as _,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use futures::FutureExt as _;
use nix::sys::termios::{self, SetArg, Termios};
use remote::{
    process_stream::{FrameDecoder, MAX_INPUT_LEN, MAX_SERVER_FRAME_LEN, write_frame},
    proxy::ProxyLaunchError,
    web_transport::{
        self, SessionCloseReason, WebTransportConnectionOptions, read_envelope, write_envelope,
    },
};
use rpc::proto::{
    self, EnvelopedMessage as _, REMOTE_SERVER_PROJECT_ID, terminal_client_frame,
    terminal_closed::Reason as CloseReason, terminal_server_frame,
};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;
use wtransport::VarInt;

/// The project server of the debug client, apart from those of Zed.
const SESSION_IDENTIFIER: &str = "debug-client";
/// Detaches from a terminal, as in `telnet`.
const DETACH_KEY: u8 = 0x1d;
/// Output parsed since the last acknowledgment, beyond which the client acknowledges at once.
const ACK_THRESHOLD: u64 = 32 * 1024;
/// How long an acknowledgment of less output can wait, so that consecutive outputs share one.
const ACK_DELAY: Duration = Duration::from_millis(5);
/// Clears the local terminal before a full snapshot: its state is unknown.
const RESET_TERMINAL: &[u8] = b"\x1bc";

#[derive(clap::Args, Debug)]
pub struct DebugClientArgs {
    /// Base URL of the server, e.g. `https://localhost:4433`.
    #[arg(long, env = "ZED_WEB_URL")]
    url: String,
    /// Hash of the server's self-signed certificate, as printed at startup.
    #[arg(long, env = "ZED_WEB_CERT_HASH")]
    cert_hash: Option<String>,
    /// Access token, read from `ZED_WEB_TOKEN` when absent.
    #[arg(long, env = "ZED_WEB_TOKEN", hide_env_values = true)]
    token: String,
    /// `Origin` sent with the ticket request and the session, `none` to send none. Defaults to
    /// the origin of the server's own web client.
    #[arg(long)]
    origin: Option<String>,
    /// `Origin` sent with the session only, to check that a ticket only opens a session from
    /// the origin it was issued to. `none` sends none.
    #[arg(long)]
    session_origin: Option<String>,
    #[command(subcommand)]
    command: DebugClientCommand,
}

#[derive(clap::Subcommand, Debug)]
enum DebugClientCommand {
    /// Measures the round trip time over a session that does not start a project server.
    Probe {
        #[arg(long, default_value_t = 5)]
        count: u32,
    },
    /// Opens a project session, adds the workspace as a worktree and counts its entries.
    /// Takes over the active session, like any new client.
    Handshake {
        /// Directory to add as a worktree, defaults to the server's workspace.
        #[arg(long)]
        path: Option<String>,
    },
    /// Opens a terminal on the server and attaches this terminal to it, until the program
    /// exits or Ctrl-] detaches. Takes over the active session, like any new client.
    Term(TermArgs),
}

#[derive(clap::Args, Debug)]
struct TermArgs {
    /// Attaches to this terminal, opening it under this id when it does not exist.
    #[arg(long)]
    terminal_id: Option<Uuid>,
    /// Attaches to a terminal of the project server of another session, such as Zed's
    /// (`dev-workspace-3`, in the log of `serve`), without opening it. Takes that session over:
    /// its client takes the terminal back when it reconnects.
    #[arg(long, requires = "terminal_id")]
    identifier: Option<String>,
    /// Working directory, defaults to the first worktree or the home directory.
    #[arg(long)]
    cwd: Option<String>,
    /// Variable added to the environment of the terminal.
    #[arg(long = "env", value_name = "NAME=VALUE", value_parser = parse_env_var)]
    env: Vec<(String, String)>,
    /// Program and arguments to run, the terminal shell of the server when absent.
    #[arg(last = true)]
    command: Vec<String>,
}

fn parse_env_var(variable: &str) -> Result<(String, String), String> {
    match variable.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.to_string(), value.to_string())),
        _ => Err(format!("expected NAME=VALUE, got {variable:?}")),
    }
}

pub fn execute_debug_client(args: DebugClientArgs) -> Result<()> {
    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Warn)
        .parse_default_env()
        .init();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the Tokio runtime")?;
    let result = runtime.block_on(debug_client(args));
    // A read of stdin may still be blocking a thread of the runtime.
    runtime.shutdown_background();
    result
}

async fn debug_client(args: DebugClientArgs) -> Result<()> {
    let options = WebTransportConnectionOptions::new(&args.url, args.cert_hash.clone())?;
    let origin = match args.origin.as_deref() {
        None => Some(options.origin()),
        Some("none") => None,
        Some(origin) => Some(origin.to_string()),
    };
    let session_origin = match args.session_origin.as_deref() {
        None => origin.clone(),
        Some("none") => None,
        Some(origin) => Some(origin.to_string()),
    };
    let http_client = reqwest_client::ReqwestClient::new();
    let request_ticket =
        || web_transport::request_ticket(&http_client, &options, &args.token, origin.as_deref());
    let ticket = request_ticket().await?;
    println!(
        "ticket issued to {}: workspace {} on {} {}, shell {}",
        origin.as_deref().unwrap_or("no origin"),
        ticket.workspace,
        ticket.os,
        ticket.arch,
        ticket.shell
    );
    let session_origin = session_origin.as_deref();
    match args.command {
        DebugClientCommand::Probe { count } => {
            debug_probe(&options, session_origin, &ticket.ticket, count).await
        }
        DebugClientCommand::Handshake { path } => {
            let path = path.unwrap_or(ticket.workspace);
            debug_handshake(&options, session_origin, &ticket.ticket, &path).await
        }
        DebugClientCommand::Term(term_args) => {
            let session = match &term_args.identifier {
                Some(identifier) => {
                    TermSession::attach_only(&options, session_origin, &ticket.ticket, identifier)
                        .await?
                }
                None => match TermSession::open(&options, session_origin, &ticket.ticket, true)
                    .await
                {
                    Err(error) if is_server_not_running(&error) => {
                        let ticket = request_ticket().await?;
                        TermSession::open(&options, session_origin, &ticket.ticket, false).await?
                    }
                    session => session?,
                },
            };
            debug_term(session, term_args).await
        }
    }
}

async fn debug_probe(
    options: &WebTransportConnectionOptions,
    origin: Option<&str>,
    ticket: &str,
    count: u32,
) -> Result<()> {
    let (connection, mut send, mut recv) = web_transport::open_session_with_query(
        options,
        origin,
        &[("ticket", ticket), ("probe", "1")],
    )
    .await?;
    let mut buffer = [0; 8];
    for index in 0..count {
        let started = Instant::now();
        send.write_all(&u64::from(index).to_le_bytes()).await?;
        recv.read_exact(&mut buffer).await?;
        anyhow::ensure!(
            u64::from_le_bytes(buffer) == u64::from(index),
            "the probe echoed unexpected bytes"
        );
        println!(
            "echo {index}: {:.1} ms (QUIC RTT {:.1} ms)",
            started.elapsed().as_secs_f64() * 1000.0,
            connection.rtt().as_secs_f64() * 1000.0
        );
    }
    connection.close(VarInt::from_u32(0), b"probe done");
    Ok(())
}

async fn debug_handshake(
    options: &WebTransportConnectionOptions,
    origin: Option<&str>,
    ticket: &str,
    path: &str,
) -> Result<()> {
    let started = Instant::now();
    let (connection, mut send, mut recv) =
        web_transport::open_session(options, origin, ticket, "debug-client", false).await?;
    let mut write_buffer = Vec::new();
    let mut read_buffer = Vec::new();

    write_envelope(
        &mut send,
        &mut write_buffer,
        proto::RemoteStarted {}.into_envelope(0, None, None),
    )
    .await?;
    write_envelope(
        &mut send,
        &mut write_buffer,
        proto::Ping {}.into_envelope(1, None, None),
    )
    .await?;
    write_envelope(
        &mut send,
        &mut write_buffer,
        proto::AddWorktree {
            path: path.to_string(),
            project_id: REMOTE_SERVER_PROJECT_ID,
            visible: true,
        }
        .into_envelope(2, None, None),
    )
    .await?;

    // A scan can send an entry again, such as a directory once its own children are known:
    // entries count once, as in the worktree of a client.
    let mut entry_ids = HashSet::new();
    let mut next_message_id = 3;
    let mut next_worktree_id = 0;
    let result = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let envelope = read_envelope(&mut recv, &mut read_buffer)
                .await?
                .context("the server closed the control stream")?;
            if log::log_enabled!(log::Level::Debug) {
                let description = format!("{:?}", envelope.payload);
                log::debug!(
                    "received {}",
                    description.chars().take(160).collect::<String>()
                );
            }
            match (&envelope.payload, envelope.responding_to) {
                (Some(proto::envelope::Payload::RemoteStarted(_)), _) => {
                    println!("server started after {:?}", started.elapsed());
                }
                (Some(proto::envelope::Payload::Ack(_)), Some(1)) => {
                    println!("ping answered after {:?}", started.elapsed());
                }
                (Some(proto::envelope::Payload::AddWorktreeResponse(response)), Some(2)) => {
                    println!(
                        "worktree {} added: {}",
                        response.worktree_id, response.canonicalized_path
                    );
                }
                (Some(proto::envelope::Payload::AllocateWorktreeId(_)), _) => {
                    next_worktree_id += 1;
                    write_envelope(
                        &mut send,
                        &mut write_buffer,
                        proto::AllocateWorktreeIdResponse {
                            worktree_id: next_worktree_id,
                        }
                        .into_envelope(
                            next_message_id,
                            Some(envelope.id),
                            None,
                        ),
                    )
                    .await?;
                    next_message_id += 1;
                }
                (Some(proto::envelope::Payload::Error(error)), _) => {
                    anyhow::bail!("server error: {}", error.message);
                }
                (Some(proto::envelope::Payload::UpdateWorktree(update)), _) => {
                    entry_ids.extend(update.updated_entries.iter().map(|entry| entry.id));
                    for id in &update.removed_entries {
                        entry_ids.remove(id);
                    }
                    if update.is_last_update {
                        println!(
                            "worktree {:?} scanned: {} entries after {:?}",
                            update.root_name,
                            entry_ids.len(),
                            started.elapsed()
                        );
                        return anyhow::Ok(());
                    }
                }
                _ => {}
            }
        }
    })
    .await;
    connection.close(VarInt::from_u32(0), b"handshake done");
    result.context("timed out waiting for the worktree scan")?
}

/// A project session that only opens terminals.
struct TermSession {
    connection: wtransport::Connection,
    send: wtransport::SendStream,
    recv: wtransport::RecvStream,
    write_buffer: Vec<u8>,
    read_buffer: Vec<u8>,
    next_message_id: u32,
    /// Attaches to terminals without opening them: the project server belongs to another
    /// client, whose messages this session must not disturb.
    attach_only: bool,
}

impl TermSession {
    /// Joins the running project server of another session, only to attach to its terminals.
    /// Nothing goes on the control stream: the project server keeps the messages of its client
    /// until that client reconnects and asks for them again.
    async fn attach_only(
        options: &WebTransportConnectionOptions,
        origin: Option<&str>,
        ticket: &str,
        identifier: &str,
    ) -> Result<Self> {
        let (connection, send, recv) =
            web_transport::open_session(options, origin, ticket, identifier, true).await?;
        Ok(Self {
            connection,
            send,
            recv,
            write_buffer: Vec::new(),
            read_buffer: Vec::new(),
            next_message_id: 0,
            attach_only: true,
        })
    }

    /// Opens a session to the project server of the debug client. Reconnecting keeps the
    /// terminals of a running project server, which a new one would replace.
    async fn open(
        options: &WebTransportConnectionOptions,
        origin: Option<&str>,
        ticket: &str,
        reconnect: bool,
    ) -> Result<Self> {
        let (connection, send, recv) =
            web_transport::open_session(options, origin, ticket, SESSION_IDENTIFIER, reconnect)
                .await?;
        let mut session = Self {
            connection,
            send,
            recv,
            write_buffer: Vec::new(),
            read_buffer: Vec::new(),
            next_message_id: 0,
            attach_only: false,
        };
        let started = session.request(proto::RemoteStarted {}).await;
        if let Err(error) = started {
            let close_reason = session
                .connection
                .closed()
                .now_or_never()
                .and_then(|error| SessionCloseReason::from_connection_error(&error));
            return Err(match close_reason {
                Some(reason) => anyhow::Error::new(ClosedSession(reason)),
                None => error,
            });
        }
        Ok(session)
    }

    /// Sends a request and waits for its response, skipping the other messages.
    async fn request(
        &mut self,
        request: impl proto::EnvelopedMessage,
    ) -> Result<proto::envelope::Payload> {
        let id = self.next_message_id;
        self.next_message_id += 1;
        write_envelope(
            &mut self.send,
            &mut self.write_buffer,
            request.into_envelope(id, None, None),
        )
        .await?;
        loop {
            let envelope = read_envelope(&mut self.recv, &mut self.read_buffer)
                .await?
                .context("the server closed the control stream")?;
            if envelope.responding_to != Some(id) {
                continue;
            }
            return match envelope.payload {
                Some(proto::envelope::Payload::Error(error)) => {
                    Err(anyhow::anyhow!("server error: {}", error.message))
                }
                Some(payload) => Ok(payload),
                None => Err(anyhow::anyhow!("an empty response")),
            };
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the server closed the session: {0:?}")]
struct ClosedSession(SessionCloseReason);

fn is_server_not_running(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ClosedSession>().is_some_and(|closed| {
        closed.0
            == SessionCloseReason::ProxyExited(ProxyLaunchError::ServerNotRunning.to_exit_code())
    })
}

async fn debug_term(mut session: TermSession, args: TermArgs) -> Result<()> {
    let terminal_id = args.terminal_id.unwrap_or_else(Uuid::new_v4).to_string();
    // Owns the terminal while attached: the client it took the terminal from can no longer
    // close it.
    let client_id = Uuid::new_v4().to_string();
    let size = local_terminal_size();
    if session.attach_only {
        eprintln!("attaching to terminal {terminal_id}\r");
    } else {
        open_terminal(&mut session, &terminal_id, &client_id, size, args).await?;
    }
    attach_terminal(session, terminal_id, client_id, size).await
}

async fn open_terminal(
    session: &mut TermSession,
    terminal_id: &str,
    client_id: &str,
    size: proto::TerminalSize,
    args: TermArgs,
) -> Result<()> {
    let mut command = args.command.into_iter();
    let response = session
        .request(proto::TerminalOpen {
            project_id: REMOTE_SERVER_PROJECT_ID,
            terminal_id: terminal_id.to_string(),
            kind: proto::TerminalKind::Shell.into(),
            pty: true,
            program: command.next(),
            args: command.collect(),
            env: args.env.into_iter().collect(),
            cwd: args.cwd,
            worktree_id: None,
            size: Some(size),
            client_id: client_id.to_string(),
            persistent: false,
        })
        .await?;
    let proto::envelope::Payload::TerminalOpenResponse(response) = response else {
        anyhow::bail!("unexpected response {response:?}");
    };
    eprintln!(
        "{} terminal {terminal_id}: {} with PID {}\r",
        if response.created {
            "opened"
        } else {
            "attached to"
        },
        response.program,
        response.pid
    );
    Ok(())
}

async fn attach_terminal(
    session: TermSession,
    terminal_id: String,
    client_id: String,
    size: proto::TerminalSize,
) -> Result<()> {
    // Keeps reading the control stream, so that the server never waits on it.
    let mut control = session.recv;
    let drain_control = tokio::spawn(async move {
        let mut buffer = Vec::new();
        while let Ok(Some(_)) = read_envelope(&mut control, &mut buffer).await {}
    });

    let (mut send, mut recv) = web_transport::open_process_stream(&session.connection).await?;
    let mut write_buffer = Vec::new();
    let send_frame = |frame| proto::TerminalClientFrame { frame: Some(frame) };
    write_frame(
        &mut send,
        &mut write_buffer,
        &send_frame(terminal_client_frame::Frame::Attach(
            proto::TerminalAttach {
                terminal_id: terminal_id.clone(),
                resume_offset: Some(0),
                history_lines: None,
                size: Some(size),
                client_id,
            },
        )),
    )
    .await?;

    let raw_mode = RawMode::enable()?;
    let mut window_changes =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let mut stdin = tokio::io::stdin();
    let mut input = vec![0; 4096];
    let mut input_seq = 0;
    let mut decoder = FrameDecoder::new(MAX_SERVER_FRAME_LEN);
    let mut received = vec![0; 64 * 1024];
    let mut parsed_offset = 0;
    let mut acked_offset = 0;
    let mut ack_deadline: Option<tokio::time::Instant> = None;
    let outcome = 'session: loop {
        // Every branch is cancel safe: none loses data when another one wins.
        tokio::select! {
            count = stdin.read(&mut input) => {
                let count = count.context("reading the input")?;
                if count == 0 {
                    break Outcome::Detached;
                }
                let input = &input[..count];
                let (input, detach) = match input.iter().position(|byte| *byte == DETACH_KEY) {
                    Some(index) => (&input[..index], true),
                    None => (input, false),
                };
                if !input.is_empty() {
                    input_seq += 1;
                    let data = input[..input.len().min(MAX_INPUT_LEN)].to_vec();
                    let frame = terminal_client_frame::Frame::Input(proto::TerminalInput {
                        data,
                        input_seq,
                    });
                    write_frame(&mut send, &mut write_buffer, &send_frame(frame)).await?;
                }
                if detach {
                    break Outcome::Detached;
                }
            }
            _ = window_changes.recv() => {
                let frame = terminal_client_frame::Frame::Resize(local_terminal_size());
                write_frame(&mut send, &mut write_buffer, &send_frame(frame)).await?;
            }
            () = sleep_until(ack_deadline) => {
                ack_deadline = None;
                acked_offset = parsed_offset;
                let frame = terminal_client_frame::Frame::Ack(proto::TerminalAck {
                    parsed_offset,
                });
                write_frame(&mut send, &mut write_buffer, &send_frame(frame)).await?;
            }
            count = recv.read(&mut received) => {
                let Some(count) = count.context("reading the terminal stream")? else {
                    decoder.finish()?;
                    break Outcome::StreamEnded;
                };
                decoder.push(&received[..count]);
                while let Some(frame) = decoder.next_frame::<proto::TerminalServerFrame>()? {
                    match frame.frame {
                        Some(terminal_server_frame::Frame::Output(output)) => {
                            write_output(&output.data)?;
                            parsed_offset = output.offset + output.data.len() as u64;
                        }
                        Some(terminal_server_frame::Frame::Snapshot(snapshot)) => {
                            write_output(RESET_TERMINAL)?;
                            write_output(&snapshot.vt)?;
                            parsed_offset = snapshot.offset;
                        }
                        Some(terminal_server_frame::Frame::Exit(exit)) => {
                            break 'session Outcome::Exited(exit);
                        }
                        Some(terminal_server_frame::Frame::Closed(closed)) => {
                            break 'session Outcome::Closed(closed.reason());
                        }
                        Some(terminal_server_frame::Frame::Metadata(_)) | None => {}
                    }
                }
                if parsed_offset - acked_offset >= ACK_THRESHOLD {
                    ack_deadline = Some(tokio::time::Instant::now());
                } else if parsed_offset > acked_offset && ack_deadline.is_none() {
                    ack_deadline = Some(tokio::time::Instant::now() + ACK_DELAY);
                }
            }
        }
    };
    drop(raw_mode);

    match outcome {
        Outcome::Detached => eprintln!(
            "detached from terminal {terminal_id}, reattach with --terminal-id {terminal_id}"
        ),
        Outcome::Exited(exit) => match (exit.code, exit.signal) {
            (Some(code), _) => eprintln!("terminal {terminal_id} exited with code {code}"),
            (None, Some(signal)) => eprintln!("terminal {terminal_id} killed by signal {signal}"),
            (None, None) => eprintln!("terminal {terminal_id} exited"),
        },
        Outcome::Closed(reason) => eprintln!("terminal {terminal_id} closed: {reason:?}"),
        Outcome::StreamEnded => eprintln!("the server ended the stream of terminal {terminal_id}"),
    }
    send.finish().await.ok();
    drain_control.abort();
    session
        .connection
        .close(VarInt::from_u32(0), b"terminal done");
    Ok(())
}

enum Outcome {
    Detached,
    Exited(proto::TerminalExit),
    Closed(CloseReason),
    StreamEnded,
}

async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn write_output(data: &[u8]) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(data)?;
    stdout.flush()?;
    Ok(())
}

/// The size of the local terminal, or a default one when the output is not a terminal.
fn local_terminal_size() -> proto::TerminalSize {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `size` outlives the call, which only writes it.
    let result = unsafe { libc::ioctl(std::io::stdout().as_raw_fd(), libc::TIOCGWINSZ, &mut size) };
    if result < 0 || size.ws_col == 0 || size.ws_row == 0 {
        return proto::TerminalSize {
            cols: 80,
            rows: 24,
            cell_width: 0,
            cell_height: 0,
        };
    }
    proto::TerminalSize {
        cols: size.ws_col.into(),
        rows: size.ws_row.into(),
        cell_width: (size.ws_xpixel / size.ws_col).into(),
        cell_height: (size.ws_ypixel / size.ws_row).into(),
    }
}

/// Passes every key to the remote terminal, Ctrl-C included, until dropped.
struct RawMode {
    original: Termios,
}

impl RawMode {
    fn enable() -> Result<Option<Self>> {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Ok(None);
        }
        let original = termios::tcgetattr(&stdin).context("reading the terminal attributes")?;
        let mut raw = original.clone();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(&stdin, SetArg::TCSANOW, &raw)
            .context("switching the terminal to raw mode")?;
        Ok(Some(Self { original }))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Err(error) = termios::tcsetattr(std::io::stdin(), SetArg::TCSANOW, &self.original) {
            log::error!("restoring the terminal attributes: {error}");
        }
    }
}
