//! A process stream attached to a terminal: the frames of the client, applied to the process,
//! and the output of the process, sent back.

use std::{
    pin::pin,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use anyhow::Result;
use nix::sys::signal::Signal;
use parking_lot::Mutex;
use remote::process_stream::{
    MAX_CLIENT_FRAME_LEN, MAX_INPUT_LEN, MAX_OUTPUT_LEN, read_frame, write_frame,
};
use rpc::proto::{
    self, terminal_client_frame, terminal_closed::Reason as CloseReason, terminal_server_frame,
    terminal_signal,
};
use tokio::{
    io::AsyncWriteExt as _,
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::Notify,
};
use util::ResultExt as _;
use uuid::Uuid;

use super::{ProcessServer, clamp_size, process::Process};

const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a protocol error waits for the sender to tell the client, which may not read.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct Attachment {
    pub(super) id: u64,
    wake: Notify,
    close_reason: Mutex<Option<CloseReason>>,
}

impl Attachment {
    fn new(id: u64) -> Self {
        Self {
            id,
            wake: Notify::new(),
            close_reason: Mutex::new(None),
        }
    }

    /// Tells the sender that something changed: output, exit, or the end of the attachment.
    pub(super) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Ends the attachment, the sender telling the client why.
    pub(super) fn close(&self, reason: CloseReason) {
        self.close_reason.lock().get_or_insert(reason);
        self.wake();
    }

    fn close_reason(&self) -> Option<CloseReason> {
        *self.close_reason.lock()
    }
}

/// Serves a connection to the process socket, relayed from a process stream.
pub(super) async fn serve(server: Arc<ProcessServer>, stream: UnixStream) -> Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let mut read_buffer = Vec::new();
    let mut write_buffer = Vec::new();

    let attach = tokio::time::timeout(
        ATTACH_TIMEOUT,
        read_frame::<proto::TerminalClientFrame, _>(
            &mut reader,
            &mut read_buffer,
            MAX_CLIENT_FRAME_LEN,
        ),
    )
    .await;
    let attach = match attach {
        Ok(Ok(Some(proto::TerminalClientFrame {
            frame: Some(terminal_client_frame::Frame::Attach(attach)),
        }))) => attach,
        Ok(Ok(None)) => return Ok(()),
        attach => {
            close(&mut writer, &mut write_buffer, CloseReason::ProtocolError).await?;
            anyhow::bail!("expected an attach frame first, got {attach:?}");
        }
    };
    let process = Uuid::parse_str(&attach.terminal_id)
        .ok()
        .and_then(|id| server.process(id));
    let Some(process) = process else {
        log::info!(
            "refused to attach to unknown terminal {:?}",
            attach.terminal_id
        );
        return close(&mut writer, &mut write_buffer, CloseReason::UnknownTerminal).await;
    };
    let attachment = Arc::new(Attachment::new(server.next_attachment_id()));
    process.attach(attachment.clone());
    log::info!("attached to terminal {}", process.id);
    if let Some(size) = &attach.size {
        process.resize(clamp_size(Some(size))).log_err();
    }

    let result = {
        let mut sender = pin!(send_frames(
            &mut writer,
            &mut write_buffer,
            &process,
            &attachment,
            attach.resume_offset,
        ));
        let receiver = receive_frames(&mut reader, &mut read_buffer, &process);
        tokio::select! {
            result = receiver => match result {
                // The client is done with the terminal, and reads nothing more.
                Ok(()) => Ok(()),
                Err(error) => {
                    attachment.close(CloseReason::ProtocolError);
                    tokio::time::timeout(CLOSE_TIMEOUT, sender).await.ok();
                    Err(error)
                }
            },
            result = &mut sender => result,
        }
    };
    process.detach(&attachment);
    log::info!("detached from terminal {}", process.id);
    writer.shutdown().await.ok();
    result
}

async fn close(
    writer: &mut OwnedWriteHalf,
    buffer: &mut Vec<u8>,
    reason: CloseReason,
) -> Result<()> {
    write_frame(writer, buffer, &server_frame(closed_frame(reason))).await?;
    writer.shutdown().await?;
    Ok(())
}

fn server_frame(frame: terminal_server_frame::Frame) -> proto::TerminalServerFrame {
    proto::TerminalServerFrame { frame: Some(frame) }
}

fn closed_frame(reason: CloseReason) -> terminal_server_frame::Frame {
    terminal_server_frame::Frame::Closed(proto::TerminalClosed {
        reason: reason.into(),
    })
}

/// Applies the frames of the client until it finishes its side of the stream.
async fn receive_frames(
    reader: &mut OwnedReadHalf,
    buffer: &mut Vec<u8>,
    process: &Process,
) -> Result<()> {
    while let Some(frame) =
        read_frame::<proto::TerminalClientFrame, _>(reader, buffer, MAX_CLIENT_FRAME_LEN).await?
    {
        match frame.frame {
            Some(terminal_client_frame::Frame::Input(input)) => {
                anyhow::ensure!(
                    input.data.len() <= MAX_INPUT_LEN,
                    "input of {} bytes exceeds the {MAX_INPUT_LEN} bytes limit",
                    input.data.len()
                );
                process.write_input(input.data, input.input_seq);
            }
            Some(terminal_client_frame::Frame::Resize(size)) => {
                process.resize(clamp_size(Some(&size))).log_err();
            }
            Some(terminal_client_frame::Frame::Clear(_)) => process.clear(),
            Some(terminal_client_frame::Frame::Signal(signal)) => {
                let (Ok(kind), Ok(target)) = (
                    terminal_signal::Signal::try_from(signal.signal),
                    terminal_signal::Target::try_from(signal.target),
                ) else {
                    log::warn!("ignored an unknown signal: {signal:?}");
                    continue;
                };
                if let Err(error) = process.signal(unix_signal(kind), target) {
                    log::info!("signal to terminal {} not sent: {error:#}", process.id);
                }
            }
            Some(terminal_client_frame::Frame::Ack(_)) => {}
            Some(terminal_client_frame::Frame::Attach(_)) => {
                anyhow::bail!("attached twice on the same stream")
            }
            None => log::debug!("ignored a frame of an unknown kind"),
        }
    }
    Ok(())
}

fn unix_signal(signal: terminal_signal::Signal) -> Signal {
    match signal {
        terminal_signal::Signal::Hangup => Signal::SIGHUP,
        terminal_signal::Signal::Interrupt => Signal::SIGINT,
        terminal_signal::Signal::Terminate => Signal::SIGTERM,
        terminal_signal::Signal::Kill => Signal::SIGKILL,
        terminal_signal::Signal::Quit => Signal::SIGQUIT,
        terminal_signal::Signal::Stop => Signal::SIGTSTP,
        terminal_signal::Signal::Continue => Signal::SIGCONT,
    }
}

enum Step {
    Send(terminal_server_frame::Frame),
    Close(CloseReason),
    Wait,
}

/// Sends the output of the process from `resume_offset`, then its exit, until the attachment
/// is closed.
async fn send_frames(
    writer: &mut OwnedWriteHalf,
    buffer: &mut Vec<u8>,
    process: &Process,
    attachment: &Attachment,
    resume_offset: Option<u64>,
) -> Result<()> {
    let metadata = proto::TerminalMetadata {
        pid: Some(process.pid),
        ..Default::default()
    };
    write_frame(
        writer,
        buffer,
        &server_frame(terminal_server_frame::Frame::Metadata(metadata)),
    )
    .await?;

    let mut sent = {
        let state = process.state.lock();
        match resume_offset {
            Some(offset) if (state.log.start()..=state.log.head()).contains(&offset) => offset,
            _ => state.log.start(),
        }
    };
    let mut exit_sent = false;
    loop {
        let step = next_step(process, attachment, &mut sent, exit_sent);
        match step {
            Step::Send(frame) => {
                exit_sent |= matches!(frame, terminal_server_frame::Frame::Exit(_));
                write_frame(writer, buffer, &server_frame(frame)).await?;
            }
            Step::Close(reason) => {
                return write_frame(writer, buffer, &server_frame(closed_frame(reason))).await;
            }
            Step::Wait => attachment.wake.notified().await,
        }
    }
}

fn next_step(process: &Process, attachment: &Attachment, sent: &mut u64, exit_sent: bool) -> Step {
    if let Some(reason) = attachment.close_reason() {
        return Step::Close(reason);
    }
    let state = process.state.lock();
    if *sent < state.log.start() {
        log::debug!(
            "terminal {}: {} bytes of output dropped before they were sent",
            process.id,
            state.log.start() - *sent
        );
        *sent = state.log.start();
    }
    if let Some(data) = state.log.read(*sent, MAX_OUTPUT_LEN)
        && !data.is_empty()
    {
        let offset = *sent;
        *sent += data.len() as u64;
        return Step::Send(terminal_server_frame::Frame::Output(
            proto::TerminalOutput {
                offset,
                data,
                input_ack: process.input_ack.load(Ordering::Acquire),
            },
        ));
    }
    match &state.exit {
        Some(exit) if !exit_sent => Step::Send(terminal_server_frame::Frame::Exit(*exit)),
        _ => Step::Wait,
    }
}
