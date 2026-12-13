//! A process stream attached to a terminal: the frames of the client, applied to the process,
//! and the output of the process, sent back as fast as the client parses it.

use std::{
    collections::VecDeque,
    pin::pin,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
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
use terminal::mirror::{SNAPSHOT_FORMAT_VERSION, Snapshot, SnapshotKind};
use tokio::{
    io::AsyncWriteExt as _,
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::Notify,
};
use uuid::Uuid;

use super::{ProcessHost, process::Process, size_from_proto};

const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a protocol error waits for the sender to tell the client, which may not read.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often the title, foreground process and directory are checked while output flows.
const METADATA_INTERVAL: Duration = Duration::from_millis(500);
pub(super) const MAX_TITLE_LEN: usize = 1024;
pub(super) const MAX_CWD_LEN: usize = 4096;

pub(crate) struct Attachment {
    pub(super) id: u64,
    wake: Notify,
    close_reason: Mutex<Option<CloseReason>>,
    flow: Mutex<FlowControl>,
}

impl Attachment {
    fn new(id: u64) -> Self {
        Self {
            id,
            wake: Notify::new(),
            close_reason: Mutex::new(None),
            flow: Mutex::new(FlowControl::new(0)),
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
pub(super) async fn serve(server: Arc<ProcessHost>, stream: UnixStream) -> Result<()> {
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
    process.attach(attachment.clone(), &attach.client_id);
    log::info!("attached to terminal {}", process.id);
    if let Some(size) = &attach.size {
        server.resize(&process, size_from_proto(Some(size)));
    }

    let result = {
        let mut sender = pin!(send_frames(
            &mut writer,
            &mut write_buffer,
            &process,
            &attachment,
            &attach,
        ));
        let receiver = receive_frames(
            &mut reader,
            &mut read_buffer,
            &server,
            &process,
            &attachment,
            &attach.client_id,
        );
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

fn snapshot_frame(snapshot: Snapshot, kind: SnapshotKind) -> terminal_server_frame::Frame {
    terminal_server_frame::Frame::Snapshot(proto::TerminalSnapshot {
        format_version: SNAPSHOT_FORMAT_VERSION,
        build: crate::VERSION.clone(),
        offset: snapshot.offset,
        size: Some(proto::TerminalSize {
            cols: snapshot.size.columns as u32,
            rows: snapshot.size.lines as u32,
            cell_width: 0,
            cell_height: 0,
        }),
        kind: match kind {
            SnapshotKind::Full => proto::terminal_snapshot::Kind::Full,
            SnapshotKind::Refresh => proto::terminal_snapshot::Kind::Refresh,
        }
        .into(),
        vt: snapshot.vt,
    })
}

/// Applies the frames of the client until it finishes its side of the stream.
async fn receive_frames(
    reader: &mut OwnedReadHalf,
    buffer: &mut Vec<u8>,
    server: &ProcessHost,
    process: &Process,
    attachment: &Attachment,
    client_id: &str,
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
                process.write_input(input.data, input.input_seq, client_id);
            }
            Some(terminal_client_frame::Frame::Resize(size)) => {
                server.resize(process, size_from_proto(Some(&size)));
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
            Some(terminal_client_frame::Frame::Ack(ack)) => {
                attachment
                    .flow
                    .lock()
                    .on_ack(ack.parsed_offset, Instant::now());
                attachment.wake();
            }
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
    Wait(Option<Instant>),
}

/// The metadata the client has, so that only changes are sent.
#[derive(Default)]
struct SentMetadata {
    title: Option<String>,
    foreground: Option<proto::TerminalForegroundProcess>,
    cwd: Option<String>,
}

impl SentMetadata {
    /// The metadata that changed since it was last sent, if any.
    fn update(&mut self, process: &Process) -> Option<proto::TerminalMetadata> {
        let title = process
            .state
            .lock()
            .mirror
            .title()
            .map(|title| sanitize(&title, MAX_TITLE_LEN));
        let foreground = process.foreground();
        let cwd = foreground
            .as_ref()
            .map(|foreground| sanitize(&foreground.cwd.to_string_lossy(), MAX_CWD_LEN));
        let foreground = foreground.map(|foreground| proto::TerminalForegroundProcess {
            name: sanitize(&foreground.name, MAX_TITLE_LEN),
            argv: foreground
                .argv
                .iter()
                .map(|arg| sanitize(arg, MAX_TITLE_LEN))
                .collect(),
        });
        let mut changes = proto::TerminalMetadata::default();
        if title.is_some() && title != self.title {
            changes.title = title.clone();
            self.title = title;
        }
        if foreground.is_some() && foreground != self.foreground {
            changes.foreground = foreground.clone();
            self.foreground = foreground;
        }
        if cwd.is_some() && cwd != self.cwd {
            changes.cwd = cwd.clone();
            self.cwd = cwd;
        }
        (changes != proto::TerminalMetadata::default()).then_some(changes)
    }
}

/// Removes control characters, which the program chose, and bounds the length.
pub(super) fn sanitize(text: &str, max_len: usize) -> String {
    let mut sanitized = String::new();
    for character in text.chars().filter(|character| !character.is_control()) {
        if sanitized.len() + character.len_utf8() > max_len {
            break;
        }
        sanitized.push(character);
    }
    sanitized
}

/// Sends the state of the terminal, then its output, then its exit, until the attachment is
/// closed. The client resumes from its offset while the log still has it, and from a full
/// snapshot otherwise.
async fn send_frames(
    writer: &mut OwnedWriteHalf,
    buffer: &mut Vec<u8>,
    process: &Process,
    attachment: &Attachment,
    attach: &proto::TerminalAttach,
) -> Result<()> {
    let mut metadata = SentMetadata::default();
    let mut first_metadata = metadata.update(process).unwrap_or_default();
    first_metadata.pid = Some(process.pid);
    write_frame(
        writer,
        buffer,
        &server_frame(terminal_server_frame::Frame::Metadata(first_metadata)),
    )
    .await?;

    let full_snapshot = {
        let mut state = process.state.lock();
        let resume_offset = attach
            .resume_offset
            .filter(|offset| (state.log.start()..=state.log.head()).contains(offset));
        let (start, snapshot) = match resume_offset {
            Some(offset) => (offset, None),
            None => {
                let history_lines = attach.history_lines.map(|lines| lines as usize);
                let snapshot = state.mirror.snapshot(SnapshotKind::Full, history_lines);
                (snapshot.offset, Some(snapshot))
            }
        };
        *attachment.flow.lock() = FlowControl::new(start);
        snapshot
    };
    if let Some(snapshot) = full_snapshot {
        write_frame(
            writer,
            buffer,
            &server_frame(snapshot_frame(snapshot, SnapshotKind::Full)),
        )
        .await?;
    }

    let mut exit_sent = false;
    let mut last_metadata_check = Instant::now();
    let mut metadata_pending = false;
    loop {
        let step = next_step(process, attachment, &mut exit_sent);
        match step {
            Step::Send(frame) => {
                metadata_pending |= matches!(
                    frame,
                    terminal_server_frame::Frame::Output(_)
                        | terminal_server_frame::Frame::Snapshot(_)
                );
                write_frame(writer, buffer, &server_frame(frame)).await?;
            }
            Step::Close(reason) => {
                return write_frame(writer, buffer, &server_frame(closed_frame(reason))).await;
            }
            Step::Wait(until) => {
                let metadata_due =
                    metadata_pending.then_some(last_metadata_check + METADATA_INTERVAL);
                let deadline = [until, metadata_due].into_iter().flatten().min();
                match deadline {
                    Some(deadline) => {
                        tokio::select! {
                            () = attachment.wake.notified() => {}
                            () = tokio::time::sleep_until(deadline.into()) => {}
                        }
                    }
                    None => attachment.wake.notified().await,
                }
            }
        }
        if metadata_pending && last_metadata_check.elapsed() >= METADATA_INTERVAL {
            metadata_pending = false;
            last_metadata_check = Instant::now();
            if let Some(changes) = metadata.update(process) {
                write_frame(
                    writer,
                    buffer,
                    &server_frame(terminal_server_frame::Frame::Metadata(changes)),
                )
                .await?;
            }
        }
    }
}

fn next_step(process: &Process, attachment: &Attachment, exit_sent: &mut bool) -> Step {
    if let Some(reason) = attachment.close_reason() {
        return Step::Close(reason);
    }
    let mut state = process.state.lock();
    let mut flow = attachment.flow.lock();
    let now = Instant::now();
    let (log_start, head) = (state.log.start(), state.log.head());
    match flow.decide(log_start, head, state.mirror.boundary(), now) {
        Decision::Send { from, len } => {
            let data = state.log.read(from, len).unwrap_or_default();
            flow.on_sent(from + data.len() as u64, now);
            Step::Send(terminal_server_frame::Frame::Output(
                proto::TerminalOutput {
                    offset: from,
                    data,
                    input_ack: process.input_ack.load(Ordering::Acquire),
                },
            ))
        }
        Decision::Refresh => {
            let snapshot = state.mirror.snapshot(SnapshotKind::Refresh, None);
            flow.on_refresh(snapshot.offset, now);
            Step::Send(snapshot_frame(snapshot, SnapshotKind::Refresh))
        }
        Decision::Wait { until } => match state.exit {
            // The exit comes once all the output is sent.
            Some(exit) if !*exit_sent && flow.sent() >= head => {
                *exit_sent = true;
                Step::Send(terminal_server_frame::Frame::Exit(exit))
            }
            _ => Step::Wait(until),
        },
    }
}

/// Before any acknowledgment.
const INITIAL_SRTT: Duration = Duration::from_millis(100);
const INITIAL_HIGH_WATER: u64 = 256 * 1024;
const MIN_HIGH_WATER: u64 = 128 * 1024;
const MAX_HIGH_WATER: u64 = 4 * 1024 * 1024;
/// The high water mark exceeds the bandwidth-delay product by this much. Measured while the
/// high water mark limits the output, the bandwidth is that mark over the round trip time: the
/// margin lets it grow until the link limits the output instead.
const BANDWIDTH_PROBE_GAIN: f64 = 1.25;
const MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Sends the output as it comes.
    Streaming,
    /// Sends nothing until the client catches up, then the output it missed or a refresh.
    Behind,
}

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    Send {
        from: u64,
        len: usize,
    },
    Refresh,
    /// Until something changes, or the deadline.
    Wait {
        until: Option<Instant>,
    },
}

/// Paces the output by what the client acknowledges having parsed, which includes every buffer
/// on the way and the client's parsing itself. Beyond a bandwidth-delay product in flight, the
/// output is no longer sent: the program keeps running at its own speed, and once the client
/// catches up, it gets the output it missed if there is little of it, or a refresh of the
/// screen otherwise.
struct FlowControl {
    sent: u64,
    acked: u64,
    mode: Mode,
    srtt: Duration,
    /// Bytes per second.
    bandwidth: Option<f64>,
    /// The end of each frame in flight, and when it was sent.
    in_flight_frames: VecDeque<(u64, Instant)>,
    last_ack: Option<(u64, Instant)>,
    last_refresh: Option<Instant>,
}

impl FlowControl {
    fn new(sent: u64) -> Self {
        Self {
            sent,
            acked: sent,
            mode: Mode::Streaming,
            srtt: INITIAL_SRTT,
            bandwidth: None,
            in_flight_frames: VecDeque::new(),
            last_ack: None,
            last_refresh: None,
        }
    }

    fn sent(&self) -> u64 {
        self.sent
    }

    fn high_water(&self) -> u64 {
        match self.bandwidth {
            Some(bandwidth) => {
                let product = bandwidth * self.srtt.as_secs_f64() * BANDWIDTH_PROBE_GAIN;
                (product as u64).clamp(MIN_HIGH_WATER, MAX_HIGH_WATER)
            }
            None => INITIAL_HIGH_WATER,
        }
    }

    fn low_water(&self) -> u64 {
        self.high_water() / 4
    }

    fn in_flight(&self) -> u64 {
        self.sent.saturating_sub(self.acked)
    }

    /// What to send of the output from `log_start` to `head`, `boundary` being the last offset
    /// between two sequences.
    fn decide(&mut self, log_start: u64, head: u64, boundary: u64, now: Instant) -> Decision {
        loop {
            let high_water = self.high_water();
            match self.mode {
                Mode::Streaming => {
                    let in_flight = self.in_flight();
                    if self.sent < log_start || in_flight >= high_water {
                        self.mode = Mode::Behind;
                        continue;
                    }
                    if self.sent >= head {
                        return Decision::Wait { until: None };
                    }
                    let len = (head - self.sent)
                        .min(high_water - in_flight)
                        .min(MAX_OUTPUT_LEN as u64);
                    return Decision::Send {
                        from: self.sent,
                        len: len as usize,
                    };
                }
                Mode::Behind => {
                    if self.in_flight() > self.low_water() {
                        return Decision::Wait { until: None };
                    }
                    let missed = head.saturating_sub(self.sent);
                    if self.sent >= log_start && missed <= high_water {
                        self.mode = Mode::Streaming;
                        continue;
                    }
                    if boundary <= self.sent {
                        // A sequence longer than the log is still coming: nothing to refresh to.
                        return Decision::Wait { until: None };
                    }
                    let interval = (self.srtt / 2).max(MIN_REFRESH_INTERVAL);
                    if let Some(next) = self.last_refresh.map(|last| last + interval)
                        && now < next
                    {
                        return Decision::Wait { until: Some(next) };
                    }
                    return Decision::Refresh;
                }
            }
        }
    }

    fn on_sent(&mut self, end: u64, now: Instant) {
        self.sent = end;
        self.in_flight_frames.push_back((end, now));
    }

    /// The client parses a refresh up to `offset`, then the output from there.
    fn on_refresh(&mut self, offset: u64, now: Instant) {
        self.sent = offset;
        self.mode = Mode::Streaming;
        self.last_refresh = Some(now);
        self.in_flight_frames.clear();
        self.in_flight_frames.push_back((offset, now));
    }

    fn on_ack(&mut self, parsed_offset: u64, now: Instant) {
        // A client cannot have parsed what was not sent.
        let parsed_offset = parsed_offset.min(self.sent);
        if parsed_offset <= self.acked {
            return;
        }
        let mut sample = None;
        while let Some(&(end, sent_at)) = self.in_flight_frames.front()
            && end <= parsed_offset
        {
            sample = Some(now.saturating_duration_since(sent_at));
            self.in_flight_frames.pop_front();
        }
        if let Some(sample) = sample {
            // The smoothing of TCP.
            self.srtt = self.srtt.mul_f64(0.875) + sample.mul_f64(0.125);
        }
        if let Some((previous_offset, previous_time)) = self.last_ack {
            let elapsed = now.saturating_duration_since(previous_time).as_secs_f64();
            if elapsed > 0.0 {
                let rate = parsed_offset.saturating_sub(previous_offset) as f64 / elapsed;
                self.bandwidth = Some(match self.bandwidth {
                    Some(bandwidth) => bandwidth * 0.875 + rate * 0.125,
                    None => rate,
                });
            }
        }
        self.last_ack = Some((parsed_offset, now));
        self.acked = parsed_offset;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: u64 = 1024;

    /// Sends what the flow control allows from `head`, returning the frames sent.
    fn send_all(flow: &mut FlowControl, log_start: u64, head: u64, now: Instant) -> Vec<Decision> {
        let mut decisions = Vec::new();
        loop {
            let decision = flow.decide(log_start, head, head, now);
            match decision {
                Decision::Send { from, len } => flow.on_sent(from + len as u64, now),
                Decision::Refresh => flow.on_refresh(head, now),
                Decision::Wait { .. } => {
                    decisions.push(decision);
                    return decisions;
                }
            }
            decisions.push(decision);
        }
    }

    #[test]
    fn output_is_sent_up_to_the_high_water_mark() {
        let now = Instant::now();
        let mut flow = FlowControl::new(0);
        let decisions = send_all(&mut flow, 0, 10 * 1024 * KIB, now);
        assert_eq!(flow.sent(), INITIAL_HIGH_WATER);
        assert!(
            decisions[..decisions.len() - 1]
                .iter()
                .all(|decision| matches!(
                    decision,
                    Decision::Send { len, .. } if *len <= MAX_OUTPUT_LEN
                ))
        );
        assert_eq!(flow.mode, Mode::Behind);

        // Little output goes as it comes.
        let mut flow = FlowControl::new(0);
        assert_eq!(
            flow.decide(0, 10, 10, now),
            Decision::Send { from: 0, len: 10 }
        );
        flow.on_sent(10, now);
        assert_eq!(flow.decide(0, 10, 10, now), Decision::Wait { until: None });
    }

    #[test]
    fn a_client_that_catches_up_gets_the_missed_output_or_a_refresh() {
        let start = Instant::now();
        let mut flow = FlowControl::new(0);
        send_all(&mut flow, 0, 100 * KIB, start);
        assert_eq!(flow.sent(), 100 * KIB);
        assert_eq!(flow.mode, Mode::Streaming, "below the high water mark");

        // A flood: the client acknowledges slowly, the program runs on.
        let head = 10 * 1024 * KIB;
        send_all(&mut flow, 0, head, start);
        assert_eq!(flow.mode, Mode::Behind);
        flow.on_ack(flow.sent() / 2, start + Duration::from_millis(50));
        assert_eq!(
            flow.decide(0, head, head, start + Duration::from_millis(50)),
            Decision::Wait { until: None },
            "still above the low water mark"
        );

        let caught_up = start + Duration::from_millis(100);
        flow.on_ack(flow.sent(), caught_up);
        assert_eq!(flow.decide(0, head, head, caught_up), Decision::Refresh);
        flow.on_refresh(head, caught_up);
        assert_eq!(flow.mode, Mode::Streaming);

        // Once caught up again, a little missed output is sent as is.
        let after = caught_up + Duration::from_millis(100);
        flow.on_ack(head, after);
        assert_eq!(
            flow.decide(0, head + 10, head + 10, after),
            Decision::Send {
                from: head,
                len: 10
            }
        );
    }

    #[test]
    fn refreshes_are_paced_by_the_round_trip_time() {
        let start = Instant::now();
        let mut flow = FlowControl::new(0);
        let head = 50 * 1024 * KIB;
        send_all(&mut flow, 0, head, start);
        flow.on_ack(flow.sent(), start);
        assert_eq!(flow.decide(0, head, head, start), Decision::Refresh);
        flow.on_refresh(head, start);
        flow.on_ack(head, start + Duration::from_millis(1));

        let later_head = head * 2;
        let soon = start + Duration::from_millis(2);
        send_all(&mut flow, 0, later_head, soon);
        flow.on_ack(flow.sent(), soon);
        let interval = (flow.srtt / 2).max(MIN_REFRESH_INTERVAL);
        assert_eq!(
            flow.decide(0, later_head, later_head, soon),
            Decision::Wait {
                until: Some(start + interval)
            }
        );
        assert_eq!(
            flow.decide(0, later_head, later_head, start + interval),
            Decision::Refresh
        );
    }

    #[test]
    fn output_dropped_from_the_log_is_refreshed() {
        let now = Instant::now();
        let mut flow = FlowControl::new(0);
        // The log no longer has what was not sent: the next frame is a refresh.
        assert_eq!(
            flow.decide(5 * KIB, 6 * KIB, 6 * KIB, now),
            Decision::Refresh
        );
        // Without a boundary past what was sent, there is nothing to refresh to yet.
        let mut flow = FlowControl::new(0);
        assert_eq!(
            flow.decide(5 * KIB, 6 * KIB, 0, now),
            Decision::Wait { until: None }
        );
    }

    #[test]
    fn the_high_water_mark_follows_the_bandwidth_delay_product() {
        let start = Instant::now();
        let mut flow = FlowControl::new(0);
        // 10 MB/s over a round trip of 100 ms: 1 MB in flight.
        let mut now = start;
        let mut acked = 0;
        for _ in 0..100 {
            let sent_at = now;
            flow.on_sent(acked + 100_000, sent_at);
            now += Duration::from_millis(10);
            flow.in_flight_frames.clear();
            flow.in_flight_frames
                .push_back((acked + 100_000, now - Duration::from_millis(100)));
            acked += 100_000;
            flow.on_ack(acked, now);
        }
        let high_water = flow.high_water();
        assert!(
            (1_000_000..=1_400_000).contains(&high_water),
            "{high_water} bytes, {:?}",
            flow.srtt
        );

        // A slow client brings it down to the minimum.
        let mut flow = FlowControl::new(0);
        flow.on_sent(1000, start);
        flow.on_ack(500, start + Duration::from_secs(1));
        flow.on_sent(2000, start + Duration::from_secs(1));
        flow.on_ack(1000, start + Duration::from_secs(2));
        assert_eq!(flow.high_water(), MIN_HIGH_WATER);
    }

    #[test]
    fn metadata_is_sanitized() {
        assert_eq!(
            sanitize("vim\x1b]0;evil\x07 main.rs", 100),
            "vim]0;evil main.rs"
        );
        assert_eq!(sanitize("ééé", 5), "éé");
    }
}
