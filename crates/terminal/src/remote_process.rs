//! Terminals whose process runs on another host, such as in the process server of a web IDE: the
//! output of the process comes as events, and the input, size and signals go back as requests.
//! The transport and its protocol belong to the caller.

use std::{path::Path, process::ExitStatus, sync::Arc, time::Duration};

use futures::{
    FutureExt as _, StreamExt as _,
    channel::mpsc::UnboundedSender,
    future::{Either, select},
    stream::BoxStream,
};
use gpui::{BackgroundExecutor, Bounds, Point as GpuiPoint, Size, Task, px};
use web_time::Instant;

use crate::{
    PtyEvent, TerminalBackendEvent, TerminalBounds,
    alacritty::{AlacrittyTermConfig, AlacrittyTermLock, OutputParser, new_term, pty_term_config},
    terminal_settings::{AlternateScroll, CursorShape},
};

/// Changes whenever the escape sequences of a snapshot change meaning. Clients replay any
/// version, since a snapshot is made of standard sequences, but a different one is worth a
/// warning.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;
/// Output parsed beyond the last acknowledgment, past which the process is told at once.
const ACK_THRESHOLD: u64 = 32 * 1024;
/// How often parsed output is acknowledged at most once the output pauses, so that outputs in
/// quick succession share one acknowledgment.
const ACK_INTERVAL: Duration = Duration::from_millis(5);
/// How much output is parsed under one hold of the terminal's lock. The main thread takes the
/// lock to draw: while a worker parses, it waits for at most one batch (tens of microseconds).
const PARSE_BATCH: usize = 4 * 1024;
/// How long the parse runs before it yields. A single-threaded browser parses on its main
/// thread, which then draws between two slices; elsewhere, the background executor's other
/// tasks get their turn.
const PARSE_SLICE: Duration = Duration::from_millis(4);
const DEFAULT_DETACH_REASON: &str = "Detached from the process";

/// A process to attach a terminal to.
pub struct RemoteProcess {
    /// The name the host knows the process by, with which a client that restarts finds it again.
    pub id: Option<String>,
    /// The ID of the process, on the host that runs it.
    pub pid: u32,
    /// The program that was started, which tells the kind of shell.
    pub program: String,
    /// The events of the process, from the start of its output. The process can no longer be
    /// reached once they end.
    pub events: BoxStream<'static, RemoteProcessEvent>,
    pub sender: RemoteProcessSender,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RemoteProcessEvent {
    /// Output of the process, `offset` bytes after the start of its output.
    Output {
        offset: u64,
        data: Vec<u8>,
    },
    /// The state of the terminal after the output before `offset`, history included, as escape
    /// sequences for a new terminal of this size.
    FullSnapshot {
        offset: u64,
        columns: usize,
        lines: usize,
        vt: Vec<u8>,
    },
    /// The screen after the output before `offset`, as escape sequences that redraw it over the
    /// terminal, which missed some of that output.
    RefreshSnapshot {
        offset: u64,
        vt: Vec<u8>,
    },
    Metadata(RemoteProcessMetadata),
    Exit(RemoteExitStatus),
    /// Whether the process can be reached now. Unlike a detachment, more events follow.
    Status(RemoteProcessStatus),
    /// The process can no longer be reached, for this reason. No event follows.
    Detached(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemoteProcessStatus {
    /// The output comes, and the input reaches the process.
    #[default]
    Attached,
    /// The connection to the host was lost. The terminal attaches again once it is back, with
    /// the output it missed, and the input typed meanwhile then reaches the process.
    Reconnecting,
    /// Another client attached to the process. The terminal takes it back only when asked to,
    /// and drops the input meanwhile.
    AttachedElsewhere,
}

/// What changed about the process; absent fields are unchanged.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteProcessMetadata {
    pub pid: Option<u32>,
    pub foreground: Option<RemoteForegroundProcess>,
    /// The working directory of the foreground process, on the host that runs it.
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteForegroundProcess {
    pub name: String,
    pub argv: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteExitStatus {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteProcessRequest {
    Input(Vec<u8>),
    Resize(RemoteTerminalSize),
    /// Clears the screen and history, as the terminal just did.
    Clear,
    Signal {
        signal: RemoteSignal,
        target: RemoteSignalTarget,
    },
    /// The output before this offset is parsed, which paces the output.
    Ack {
        parsed_offset: u64,
    },
    /// Ends the process: the terminal is closed for good.
    Close,
    /// Attaches to the process again after it was attached elsewhere, taking it back.
    Reattach,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteTerminalSize {
    pub columns: u16,
    pub lines: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl RemoteTerminalSize {
    pub(crate) fn from_bounds(bounds: TerminalBounds) -> Self {
        let to_u16 = |value: usize| u16::try_from(value).unwrap_or(u16::MAX);
        Self {
            columns: to_u16(bounds.num_columns()),
            lines: to_u16(bounds.num_lines()),
            cell_width: f32::from(bounds.cell_width()) as u16,
            cell_height: f32::from(bounds.line_height()) as u16,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteSignal {
    Hangup,
    Kill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteSignalTarget {
    /// The foreground process group of the terminal.
    Foreground,
    /// The process group of the process that the terminal started.
    Process,
}

/// Sends requests to the process. Requests sent once the process can no longer be reached are
/// dropped.
#[derive(Clone)]
pub struct RemoteProcessSender(Arc<dyn Fn(RemoteProcessRequest) + Send + Sync>);

impl RemoteProcessSender {
    pub fn new(send: impl Fn(RemoteProcessRequest) + Send + Sync + 'static) -> Self {
        Self(Arc::new(send))
    }

    pub fn send(&self, request: RemoteProcessRequest) {
        (self.0)(request);
    }
}

/// Times how soon a remote terminal parses output after it sends input, for the log: the round
/// trip of a keystroke to its echo, on top of which only the next frame comes.
#[derive(Clone, Default)]
pub(crate) struct EchoTimer(Arc<parking_lot::Mutex<Option<Instant>>>);

impl EchoTimer {
    /// Starts timing, unless input waits for its output already.
    pub(crate) fn input_sent(&self) {
        self.0.lock().get_or_insert_with(Instant::now);
    }

    fn output_parsed(&self) {
        if let Some(sent_at) = self.0.lock().take() {
            log::debug!(
                "remote output parsed {:?} after the input",
                sent_at.elapsed()
            );
        }
    }
}

/// The process of a remote terminal, as far as the terminal knows it.
pub(crate) struct RemoteTerminal {
    sender: Option<RemoteProcessSender>,
    reader: Option<Task<()>>,
    pub(crate) id: Option<String>,
    pub(crate) pid: u32,
    pub(crate) foreground: Option<RemoteForegroundProcess>,
    pub(crate) cwd: Option<String>,
    pub(crate) status: RemoteProcessStatus,
    /// Whether releasing the terminal leaves its process running, for a client that attaches
    /// again later, rather than closing it.
    pub(crate) keep_on_release: bool,
    pub(crate) echo_timer: EchoTimer,
}

impl RemoteTerminal {
    pub(crate) fn new(
        id: Option<String>,
        pid: u32,
        sender: RemoteProcessSender,
        reader: Task<()>,
        echo_timer: EchoTimer,
    ) -> Self {
        Self {
            sender: Some(sender),
            reader: Some(reader),
            id,
            pid,
            foreground: None,
            cwd: None,
            status: RemoteProcessStatus::Attached,
            keep_on_release: false,
            echo_timer,
        }
    }

    pub(crate) fn send(&self, request: RemoteProcessRequest) {
        if let Some(sender) = &self.sender {
            sender.send(request);
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.sender.is_some()
    }

    /// Lets go of the process without hanging it up: it may now be attached somewhere else.
    pub(crate) fn set_detached(&mut self) {
        self.sender = None;
    }

    /// Closes the process, unless it is kept, and lets go of it: with the last sender gone,
    /// the caller ends the transport once the close is through. A kept process runs on, until a
    /// client attaches to it again or its host gives up on it.
    pub(crate) fn release(&mut self) {
        if let Some(sender) = self.sender.take()
            && !self.keep_on_release
        {
            sender.send(RemoteProcessRequest::Close);
        }
        self.reader = None;
    }

    /// Returns whether what the title shows changed.
    pub(crate) fn apply_metadata(&mut self, metadata: RemoteProcessMetadata) -> bool {
        let mut changed = false;
        if let Some(pid) = metadata.pid {
            changed |= self.pid != pid;
            self.pid = pid;
        }
        if let Some(foreground) = metadata.foreground {
            changed |= self.foreground.as_ref() != Some(&foreground);
            self.foreground = Some(foreground);
        }
        if let Some(cwd) = metadata.cwd {
            changed |= self.cwd.as_ref() != Some(&cwd);
            self.cwd = Some(cwd);
        }
        changed
    }

    /// The last component of the working directory, which the title shows.
    pub(crate) fn cwd_name(&self) -> String {
        self.cwd
            .as_deref()
            .and_then(|cwd| Path::new(cwd).file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// Parses the output of a remote process into the terminal, off the main thread, and paces it
/// by acknowledging what it parsed.
pub(crate) struct RemoteOutputReader {
    term: Arc<AlacrittyTermLock>,
    parser: OutputParser,
    config: AlacrittyTermConfig,
    alternate_scroll: AlternateScroll,
    /// Of the events of the current terminal: a full snapshot starts a new one.
    generation: u64,
    next_offset: u64,
    acknowledged_offset: u64,
    last_ack: Option<Instant>,
    ack_deadline: Option<Instant>,
    exited: bool,
    sender: RemoteProcessSender,
    events_tx: UnboundedSender<PtyEvent>,
    echo_timer: EchoTimer,
    /// Its clock times the acknowledgments, so that tests control it.
    executor: BackgroundExecutor,
    /// When the current slice of parsing started, on the system's clock.
    slice_start: Instant,
}

impl RemoteOutputReader {
    pub(crate) fn new(
        term: Arc<AlacrittyTermLock>,
        config: AlacrittyTermConfig,
        alternate_scroll: AlternateScroll,
        sender: RemoteProcessSender,
        events_tx: UnboundedSender<PtyEvent>,
        echo_timer: EchoTimer,
        executor: &BackgroundExecutor,
    ) -> Self {
        Self {
            term,
            parser: OutputParser::new(),
            config,
            alternate_scroll,
            generation: 0,
            next_offset: 0,
            acknowledged_offset: 0,
            last_ack: None,
            ack_deadline: None,
            exited: false,
            sender,
            events_tx,
            echo_timer,
            executor: executor.clone(),
            slice_start: Instant::now(),
        }
    }

    pub(crate) fn spawn(self, events: BoxStream<'static, RemoteProcessEvent>) -> Task<()> {
        let executor = self.executor.clone();
        executor.spawn(self.run(events))
    }

    async fn run(mut self, mut events: BoxStream<'static, RemoteProcessEvent>) {
        loop {
            let ack_wait = self
                .ack_deadline
                .map(|deadline| deadline.saturating_duration_since(self.executor.now()));
            // The parser times synchronized updates with the system clock.
            let sync_wait = self
                .parser
                .sync_deadline()
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));
            let event = match ack_wait.into_iter().chain(sync_wait).min() {
                Some(wait) => match select(events.next(), self.executor.timer(wait)).await {
                    Either::Left((event, _)) => event,
                    Either::Right(((), _)) => {
                        if sync_wait.is_some_and(|sync_wait| sync_wait <= wait) {
                            // A synchronized update that never ends would otherwise hold the
                            // screen until the next output, as the event loop of a local
                            // terminal makes sure it does not.
                            let mut term = self.term.lock();
                            self.parser.stop_sync(&mut term);
                            drop(term);
                            self.wake_up();
                        }
                        if ack_wait.is_some_and(|ack_wait| ack_wait <= wait) {
                            self.acknowledge();
                        }
                        continue;
                    }
                },
                None => events.next().await,
            };
            // Everything already received is parsed before acknowledging, so that one
            // acknowledgment covers it all.
            self.slice_start = Instant::now();
            let mut event = event;
            loop {
                let Some(current) = event else {
                    self.detach(None);
                    return;
                };
                if !self.handle(current).await {
                    return;
                }
                match events.next().now_or_never() {
                    Some(next) => event = next,
                    None => break,
                }
            }
            self.on_queue_empty();
        }
    }

    /// Returns whether more events may follow.
    async fn handle(&mut self, event: RemoteProcessEvent) -> bool {
        match event {
            RemoteProcessEvent::Output { offset, data } => {
                if offset != self.next_offset {
                    self.detach(Some(format!(
                        "Output at offset {offset} while expecting offset {}",
                        self.next_offset
                    )));
                    return false;
                }
                self.parse(&data).await;
                self.echo_timer.output_parsed();
                self.next_offset += data.len() as u64;
                log::trace!(
                    "parsed {} bytes of remote output, up to offset {}",
                    data.len(),
                    self.next_offset
                );
                if self.next_offset - self.acknowledged_offset >= ACK_THRESHOLD {
                    self.acknowledge();
                }
            }
            RemoteProcessEvent::FullSnapshot {
                offset,
                columns,
                lines,
                vt,
            } => {
                // Parsed here into a terminal that nothing shows yet, then handed over: the
                // main thread never waits for the parse nor shows half of it.
                self.generation += 1;
                self.term = new_term(
                    &self.config,
                    snapshot_bounds(columns, lines),
                    self.events_tx.clone(),
                    self.alternate_scroll,
                    self.generation,
                );
                self.parser = OutputParser::new();
                self.parse(&vt).await;
                self.events_tx
                    .unbounded_send(PtyEvent::AdoptTerm(self.term.clone(), self.generation))
                    .ok();
                self.next_offset = offset;
                self.acknowledge();
            }
            RemoteProcessEvent::RefreshSnapshot { offset, vt } => {
                // The output before the snapshot may end inside a sequence, which the snapshot
                // already accounts for: a new parser starts it from a clean state.
                self.parser = OutputParser::new();
                self.parse(&vt).await;
                self.next_offset = offset;
                self.acknowledge();
            }
            RemoteProcessEvent::Metadata(metadata) => {
                self.events_tx
                    .unbounded_send(PtyEvent::RemoteMetadata(metadata))
                    .ok();
            }
            RemoteProcessEvent::Status(status) => {
                self.events_tx
                    .unbounded_send(PtyEvent::RemoteStatus(status))
                    .ok();
            }
            RemoteProcessEvent::Exit(status) => {
                self.exited = true;
                self.events_tx
                    .unbounded_send(PtyEvent::Event(backend_exit_event(status), self.generation))
                    .ok();
            }
            RemoteProcessEvent::Detached(reason) => {
                self.detach(Some(reason));
                return false;
            }
        }
        true
    }

    /// Parses `bytes` a batch at a time, each under its own hold of the terminal's lock, and
    /// yields once a slice of parsing is over, after showing what it parsed.
    async fn parse(&mut self, bytes: &[u8]) {
        for batch in bytes.chunks(PARSE_BATCH) {
            {
                let mut term = self.term.lock();
                self.parser.advance(&mut term, batch);
            }
            if self.slice_start.elapsed() >= PARSE_SLICE {
                self.wake_up();
                futures_lite::future::yield_now().await;
                self.slice_start = Instant::now();
            }
        }
        self.wake_up();
    }

    fn wake_up(&self) {
        self.events_tx
            .unbounded_send(PtyEvent::Event(
                TerminalBackendEvent::Wakeup,
                self.generation,
            ))
            .ok();
    }

    fn acknowledge(&mut self) {
        self.sender.send(RemoteProcessRequest::Ack {
            parsed_offset: self.next_offset,
        });
        self.acknowledged_offset = self.next_offset;
        self.last_ack = Some(self.executor.now());
        self.ack_deadline = None;
    }

    fn on_queue_empty(&mut self) {
        if self.next_offset == self.acknowledged_offset {
            return;
        }
        match self.last_ack {
            Some(last_ack) if self.executor.now().duration_since(last_ack) < ACK_INTERVAL => {
                self.ack_deadline = Some(last_ack + ACK_INTERVAL);
            }
            _ => self.acknowledge(),
        }
    }

    /// Tells why the terminal stopped, below its output, unless the process exited.
    fn detach(&mut self, reason: Option<String>) {
        if !self.exited {
            let reason = reason.unwrap_or_else(|| DEFAULT_DETACH_REASON.to_string());
            let reason = reason
                .chars()
                .filter(|character| !character.is_control())
                .collect::<String>();
            let mut term = self.term.lock();
            self.parser.stop_sync(&mut term);
            // CAN ends a sequence that the output may have left open.
            self.parser.advance(
                &mut term,
                format!("\x18\x1b[0m\r\n\x1b[2m[{reason}]\x1b[0m").as_bytes(),
            );
            drop(term);
            self.wake_up();
        }
        self.events_tx.unbounded_send(PtyEvent::RemoteDetached).ok();
    }
}

/// How long a remote terminal of `columns` by `lines`, with `history` lines of scrollback, takes to
/// parse `output`, a batch at a time as it parses a process's output: the parse throughput of
/// the host, which the web client's benchmarks read in a browser.
pub fn time_output_parse(output: &[u8], columns: usize, lines: usize, history: usize) -> Duration {
    // Nothing listens to the terminal's events.
    let (events_tx, _) = futures::channel::mpsc::unbounded();
    let config = pty_term_config(history, CursorShape::default());
    let term = new_term(
        &config,
        snapshot_bounds(columns, lines),
        events_tx,
        AlternateScroll::On,
        0,
    );
    let mut parser = OutputParser::new();
    let start = Instant::now();
    for batch in output.chunks(PARSE_BATCH) {
        parser.advance(&mut term.lock(), batch);
    }
    start.elapsed()
}

/// Bounds whose cells are one pixel, for a terminal of `columns` by `lines`.
fn snapshot_bounds(columns: usize, lines: usize) -> TerminalBounds {
    TerminalBounds::new(
        px(1.),
        px(1.),
        Bounds {
            origin: GpuiPoint::default(),
            size: Size {
                width: px(columns.max(1) as f32),
                height: px(lines.max(1) as f32),
            },
        },
    )
}

fn backend_exit_event(status: RemoteExitStatus) -> TerminalBackendEvent {
    match exit_status(status) {
        Some(status) => TerminalBackendEvent::ChildExit(status),
        None => TerminalBackendEvent::Exit,
    }
}

/// A browser has no process to report a status of its own kind: the terminal only says that the
/// process exited.
#[cfg(target_family = "wasm")]
fn exit_status(_status: RemoteExitStatus) -> Option<ExitStatus> {
    None
}

#[cfg(unix)]
fn exit_status(status: RemoteExitStatus) -> Option<ExitStatus> {
    use std::os::unix::process::ExitStatusExt as _;
    // Encoded as `waitpid` reports them.
    match (status.code, status.signal) {
        (Some(code), _) => Some(ExitStatus::from_raw((code & 0xff) << 8)),
        (None, Some(signal)) => Some(ExitStatus::from_raw(signal & 0x7f)),
        (None, None) => None,
    }
}

#[cfg(windows)]
fn exit_status(status: RemoteExitStatus) -> Option<ExitStatus> {
    use std::os::windows::process::ExitStatusExt as _;
    // Windows has no signals: a process killed by one only failed.
    match (status.code, status.signal) {
        (Some(code), _) => Some(ExitStatus::from_raw(code as u32)),
        (None, Some(_)) => Some(ExitStatus::from_raw(1)),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use futures::channel::mpsc::unbounded;
    use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, bounds, point, size};
    use parking_lot::Mutex;
    use task::SpawnInTerminal;
    use util::paths::PathStyle;

    use super::*;
    use crate::{
        Event, MouseInputMode, TaskStatus, Terminal, TerminalBuilder, TerminalMode,
        terminal_settings::CursorShape as SettingsCursorShape,
    };

    const PID: u32 = 4242;
    const PROCESS_ID: &str = "a6a4a0b2-5e44-4c1a-9a63-5d4f3d1b7a10";

    struct FakeProcess {
        events: UnboundedSender<RemoteProcessEvent>,
        requests: Arc<Mutex<Vec<RemoteProcessRequest>>>,
    }

    impl FakeProcess {
        fn new() -> (Self, RemoteProcess) {
            let (events_tx, events_rx) = unbounded();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let sender = RemoteProcessSender::new({
                let requests = requests.clone();
                move |request| requests.lock().push(request)
            });
            let process = RemoteProcess {
                id: Some(PROCESS_ID.to_string()),
                pid: PID,
                program: "/bin/bash".to_string(),
                events: events_rx.boxed(),
                sender,
            };
            (
                Self {
                    events: events_tx,
                    requests,
                },
                process,
            )
        }

        fn send(&self, event: RemoteProcessEvent) {
            self.events
                .unbounded_send(event)
                .expect("the terminal listens to the process");
        }

        fn output(&self, offset: u64, data: &[u8]) {
            self.send(RemoteProcessEvent::Output {
                offset,
                data: data.to_vec(),
            });
        }

        fn take_requests(&self) -> Vec<RemoteProcessRequest> {
            std::mem::take(&mut *self.requests.lock())
        }

        fn take_acks(&self) -> Vec<u64> {
            self.take_requests()
                .into_iter()
                .filter_map(|request| match request {
                    RemoteProcessRequest::Ack { parsed_offset } => Some(parsed_offset),
                    _ => None,
                })
                .collect()
        }

        /// The requests other than acknowledgments.
        fn take_commands(&self) -> Vec<RemoteProcessRequest> {
            self.take_requests()
                .into_iter()
                .filter(|request| !matches!(request, RemoteProcessRequest::Ack { .. }))
                .collect()
        }
    }

    fn builder(process: RemoteProcess, mode: TerminalMode, cx: &gpui::App) -> TerminalBuilder {
        TerminalBuilder::new_remote(
            process,
            mode,
            SettingsCursorShape::default(),
            AlternateScroll::On,
            None,
            Vec::new(),
            Duration::ZERO,
            0,
            Vec::new(),
            PathStyle::local(),
            cx,
        )
    }

    fn remote_terminal(
        mode: TerminalMode,
        cx: &mut TestAppContext,
    ) -> (Entity<Terminal>, FakeProcess) {
        let (fake, process) = FakeProcess::new();
        let terminal = cx.new(|cx| builder(process, mode, cx).subscribe(cx));
        (terminal, fake)
    }

    fn remote_terminal_in_window(
        cx: &mut TestAppContext,
    ) -> (Entity<Terminal>, FakeProcess, &mut VisualTestContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let (fake, process) = FakeProcess::new();
        let window = cx.add_empty_window();
        let builder = window.update(|_, cx| builder(process, TerminalMode::interactive(), cx));
        let terminal = window.new(|cx| builder.subscribe(cx));
        (terminal, fake, window)
    }

    fn content(terminal: &Entity<Terminal>, cx: &mut TestAppContext) -> String {
        terminal.read_with(cx, |terminal, _| terminal.get_content())
    }

    fn terminal_bounds(columns: usize, lines: usize) -> TerminalBounds {
        TerminalBounds::new(
            px(20.),
            px(10.),
            bounds(
                point(px(0.), px(0.)),
                size(px(10. * columns as f32), px(20. * lines as f32)),
            ),
        )
    }

    #[gpui::test]
    async fn output_is_parsed_and_acknowledged(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        fake.output(0, b"hello");
        fake.output(5, b" world");
        cx.run_until_parked();
        assert!(content(&terminal, cx).contains("hello world"));
        assert_eq!(
            fake.take_acks(),
            [11],
            "output received together is acknowledged once, once parsed"
        );

        fake.output(11, b"!");
        cx.run_until_parked();
        assert!(content(&terminal, cx).contains("hello world!"));
        assert!(
            fake.take_acks().is_empty(),
            "output soon after an acknowledgment waits to share the next one"
        );
        cx.executor().advance_clock(ACK_INTERVAL);
        assert_eq!(fake.take_acks(), [12]);

        let flood = vec![b'x'; 40 * 1024];
        fake.output(12, &flood);
        fake.output(12 + flood.len() as u64, b"y");
        cx.run_until_parked();
        assert_eq!(
            fake.take_acks(),
            [12 + flood.len() as u64],
            "a large output is acknowledged as soon as it is parsed"
        );
        cx.executor().advance_clock(ACK_INTERVAL);
        assert_eq!(fake.take_acks(), [13 + flood.len() as u64]);
        assert!(terminal.read_with(cx, |terminal, _| terminal.has_active_pty_resources()));
    }

    #[gpui::test]
    async fn output_out_of_order_detaches(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        fake.output(0, b"a");
        fake.output(5, b"b");
        cx.run_until_parked();
        let content = content(&terminal, cx);
        assert!(
            content.contains("[Output at offset 5 while expecting offset 1]"),
            "{content}"
        );
        assert!(!content.contains('b'));
        terminal.read_with(cx, |terminal, _| {
            assert!(!terminal.has_active_pty_resources());
            assert!(terminal.is_pty());
        });
        terminal.update(cx, |terminal, _| terminal.input(b"ignored".to_vec()));
        assert!(fake.take_commands().is_empty());
    }

    #[gpui::test]
    async fn full_snapshot_replaces_the_terminal(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        fake.output(0, b"old output\r\n\x1b[?1049h");
        cx.run_until_parked();
        fake.take_acks();
        let generation = terminal.read_with(cx, |terminal, _| terminal.output_generation);

        let mut vt = b"\x1b]2;snapshot title\x07".to_vec();
        for line in 0..10 {
            vt.extend_from_slice(format!("history {line}\r\n").as_bytes());
        }
        vt.extend_from_slice(b"screen");
        fake.send(RemoteProcessEvent::FullSnapshot {
            offset: 1000,
            columns: 20,
            lines: 5,
            vt,
        });
        fake.output(1000, b"!");
        cx.run_until_parked();
        cx.executor().advance_clock(ACK_INTERVAL);

        let content = content(&terminal, cx);
        assert!(content.contains("screen!"), "{content}");
        assert!(
            content.contains("history 0"),
            "history comes with the snapshot"
        );
        assert!(!content.contains("old output"), "{content}");
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.output_generation, generation + 1);
            assert_eq!(terminal.breadcrumb_text, "snapshot title");
            assert!(terminal.newer_generation_events.is_empty());
            assert!(
                !terminal
                    .term
                    .lock_unfair()
                    .mode()
                    .contains(alacritty_terminal::term::TermMode::ALT_SCREEN),
                "the state is the snapshot's"
            );
        });
        assert_eq!(fake.take_acks(), [1000, 1001]);
    }

    #[gpui::test]
    async fn refresh_snapshot_draws_over_the_terminal(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        let mut output = Vec::new();
        for line in 0..20 {
            output.extend_from_slice(format!("line {line}\r\n").as_bytes());
        }
        // The output that the snapshot covers ends inside a sequence.
        output.extend_from_slice(b"\x1b[3");
        fake.output(0, &output);
        cx.run_until_parked();
        let (term, generation) = terminal.read_with(cx, |terminal, _| {
            (terminal.term.clone(), terminal.output_generation)
        });
        fake.take_acks();

        fake.send(RemoteProcessEvent::RefreshSnapshot {
            offset: 5000,
            vt: b"1mredrawn".to_vec(),
        });
        cx.run_until_parked();

        let content = content(&terminal, cx);
        assert!(content.contains("line 0"), "the history stays: {content}");
        assert!(
            content.contains("1mredrawn"),
            "the snapshot starts from a clean parser: {content}"
        );
        terminal.read_with(cx, |terminal, _| {
            assert!(Arc::ptr_eq(&terminal.term, &term));
            assert_eq!(terminal.output_generation, generation);
        });
        assert_eq!(fake.take_acks(), [5000]);
        fake.output(5000, b"!");
        cx.executor().advance_clock(ACK_INTERVAL);
        assert_eq!(fake.take_acks(), [5001]);
    }

    #[gpui::test]
    async fn input_size_and_clear_reach_the_process(cx: &mut TestAppContext) {
        let (terminal, fake, cx) = remote_terminal_in_window(cx);
        let bounds = terminal_bounds(40, 10);
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.set_size(bounds);
            terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
            terminal.input(b"ls\r".to_vec());
            terminal.clear();
            terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
        });
        assert_eq!(
            fake.take_commands(),
            [
                RemoteProcessRequest::Resize(RemoteTerminalSize {
                    columns: 40,
                    lines: 10,
                    cell_width: 10,
                    cell_height: 20,
                }),
                RemoteProcessRequest::Input(b"ls\r".to_vec()),
                RemoteProcessRequest::Clear,
            ]
        );

        // The terminal answers the queries of the program itself.
        fake.output(0, b"\x1b[c");
        cx.run_until_parked();
        assert_eq!(
            fake.take_commands(),
            [RemoteProcessRequest::Input(b"\x1b[?6c".to_vec())]
        );

        // A full snapshot comes at the size of the remote terminal, and then takes this one's.
        fake.send(RemoteProcessEvent::FullSnapshot {
            offset: 3,
            columns: 20,
            lines: 5,
            vt: b"snapshot".to_vec(),
        });
        cx.run_until_parked();
        terminal.update_in(cx, |terminal, window, cx| {
            terminal.sync(MouseInputMode::ReportToTerminal, window, cx);
            assert_eq!(terminal.viewport_lines(), 10);
            assert_eq!(terminal.last_content.terminal_bounds, bounds);
        });
        assert_eq!(
            fake.take_commands(),
            [RemoteProcessRequest::Resize(RemoteTerminalSize {
                columns: 40,
                lines: 10,
                cell_width: 10,
                cell_height: 20,
            })]
        );
    }

    #[gpui::test]
    async fn exit_finishes_the_task(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(
            TerminalMode::task(SpawnInTerminal {
                label: "test".to_string(),
                command: Some("false".to_string()),
                ..SpawnInTerminal::default()
            }),
            cx,
        );
        let completion =
            terminal.read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx));
        fake.output(0, b"failing\r\n");
        fake.send(RemoteProcessEvent::Exit(RemoteExitStatus {
            code: Some(3),
            signal: None,
        }));
        cx.run_until_parked();
        let status = completion.await.expect("an exit status");
        assert_eq!(status.code(), Some(3));
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(
                terminal.task().map(|task| task.status),
                Some(TaskStatus::Completed { success: false })
            );
        });

        // The process is gone: losing the stream afterwards writes nothing more.
        fake.send(RemoteProcessEvent::Detached("Disconnected".to_string()));
        cx.run_until_parked();
        assert!(!content(&terminal, cx).contains("Disconnected"));
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn signals_end_a_process(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(
            TerminalMode::task(SpawnInTerminal {
                label: "sleep".to_string(),
                command: Some("sleep".to_string()),
                ..SpawnInTerminal::default()
            }),
            cx,
        );
        let completion =
            terminal.read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx));
        terminal.update(cx, |terminal, _| terminal.kill_active_task());
        assert_eq!(
            fake.take_commands(),
            [
                RemoteProcessRequest::Signal {
                    signal: RemoteSignal::Kill,
                    target: RemoteSignalTarget::Foreground,
                },
                RemoteProcessRequest::Signal {
                    signal: RemoteSignal::Kill,
                    target: RemoteSignalTarget::Process,
                },
            ]
        );
        fake.send(RemoteProcessEvent::Exit(RemoteExitStatus {
            code: None,
            signal: Some(9),
        }));
        cx.run_until_parked();
        let status = completion.await.expect("an exit status");
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(9)
        );

        cx.update(|_| drop(terminal));
        cx.run_until_parked();
        assert_eq!(
            fake.take_commands(),
            [RemoteProcessRequest::Close],
            "closing a terminal closes its process"
        );
        assert!(
            fake.events.is_closed(),
            "a closed terminal no longer reads the process"
        );
    }

    #[gpui::test]
    async fn metadata_describes_the_process(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&terminal, move |_, event: &Event, _| {
                events.borrow_mut().push(event.clone())
            })
            .detach();
        });
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.process_id(), Some(PID));
            assert_eq!(terminal.title(false), "Terminal");
            assert!(terminal.pid_getter().is_none());
        });

        fake.send(RemoteProcessEvent::Metadata(RemoteProcessMetadata {
            pid: Some(7),
            foreground: Some(RemoteForegroundProcess {
                name: "vim".to_string(),
                argv: vec!["vim".to_string(), "notes.txt".to_string()],
            }),
            cwd: Some("/home/dev/repo".to_string()),
        }));
        cx.run_until_parked();
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.process_id(), Some(7));
            assert_eq!(terminal.pid().map(|pid| pid.as_u32()), Some(7));
            assert_eq!(terminal.title(false), "repo — vim notes.txt");
            assert_eq!(
                terminal.foreground_process_command_name().as_deref(),
                Some("vim")
            );
            assert_eq!(terminal.working_directory(), None);
        });
        assert!(events.borrow().contains(&Event::TitleChanged));

        events.borrow_mut().clear();
        fake.send(RemoteProcessEvent::Metadata(RemoteProcessMetadata {
            cwd: Some("/home/dev/repo".to_string()),
            ..RemoteProcessMetadata::default()
        }));
        cx.run_until_parked();
        assert!(!events.borrow().contains(&Event::TitleChanged));
    }

    #[gpui::test]
    async fn detached_terminal_keeps_its_output(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        let events = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&terminal, move |_, event: &Event, _| {
                events.borrow_mut().push(event.clone())
            })
            .detach();
        });
        fake.output(0, b"prompt$ \x1b]0;ti");
        fake.send(RemoteProcessEvent::Detached(
            "This terminal was attached somewhere else".to_string(),
        ));
        cx.run_until_parked();
        let content = content(&terminal, cx);
        assert!(content.contains("prompt$"), "{content}");
        assert!(
            content.contains("[This terminal was attached somewhere else]"),
            "{content}"
        );
        assert!(!events.borrow().contains(&Event::CloseTerminal));
        terminal.read_with(cx, |terminal, _| {
            assert!(!terminal.has_active_pty_resources())
        });

        terminal.update(cx, |terminal, _| terminal.kill_active_task());
        cx.update(|_| drop(terminal));
        cx.run_until_parked();
        assert!(
            fake.take_commands().is_empty(),
            "a process attached somewhere else is not hung up"
        );
    }

    #[gpui::test]
    async fn reconnecting_terminals_keep_going(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(terminal.remote_process_id(), Some(PROCESS_ID));
            assert_eq!(
                terminal.remote_process_status(),
                Some(RemoteProcessStatus::Attached)
            );
        });
        fake.output(0, b"prompt$ ");
        fake.send(RemoteProcessEvent::Status(
            RemoteProcessStatus::Reconnecting,
        ));
        cx.run_until_parked();
        let before = content(&terminal, cx);
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(
                terminal.remote_process_status(),
                Some(RemoteProcessStatus::Reconnecting)
            );
            assert!(terminal.has_active_pty_resources());
        });
        terminal.update(cx, |terminal, _| terminal.input(b"ls\r".to_vec()));
        assert_eq!(
            fake.take_commands(),
            [RemoteProcessRequest::Input(b"ls\r".to_vec())],
            "the input goes on, for the process to get once reattached"
        );

        fake.send(RemoteProcessEvent::Status(RemoteProcessStatus::Attached));
        fake.output(8, b"ls\r\nfile\r\n");
        cx.run_until_parked();
        let after = content(&terminal, cx);
        assert!(after.starts_with(before.trim_end()), "{before:?} {after:?}");
        assert!(
            after.contains("prompt$ ls\nfile"),
            "nothing is written into the terminal meanwhile: {after:?}"
        );
        terminal.read_with(cx, |terminal, _| {
            assert_eq!(
                terminal.remote_process_status(),
                Some(RemoteProcessStatus::Attached)
            );
        });
    }

    #[gpui::test]
    async fn processes_attached_elsewhere_are_taken_back_on_request(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        fake.send(RemoteProcessEvent::Status(
            RemoteProcessStatus::AttachedElsewhere,
        ));
        cx.run_until_parked();
        terminal.update(cx, |terminal, _| {
            assert_eq!(
                terminal.remote_process_status(),
                Some(RemoteProcessStatus::AttachedElsewhere)
            );
            terminal.reattach_remote_process();
        });
        assert_eq!(fake.take_commands(), [RemoteProcessRequest::Reattach]);
    }

    #[gpui::test]
    async fn kept_processes_are_not_closed(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        terminal.update(cx, |terminal, _| {
            terminal.set_keep_remote_process_on_release(true)
        });
        cx.update(|_| drop(terminal));
        cx.run_until_parked();
        assert!(
            fake.take_commands().is_empty(),
            "a kept process runs on, for a client to attach to again"
        );
        assert!(fake.events.is_closed());
    }

    #[gpui::test]
    async fn end_of_events_detaches(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        fake.output(0, b"prompt$ ");
        drop(fake.events);
        cx.run_until_parked();
        assert!(content(&terminal, cx).contains(&format!("[{DEFAULT_DETACH_REASON}]")));
    }

    #[gpui::test]
    async fn unfinished_synchronized_update_is_applied(cx: &mut TestAppContext) {
        let (terminal, fake) = remote_terminal(TerminalMode::interactive(), cx);
        fake.output(0, b"\x1b[?2026hframe");
        cx.run_until_parked();
        assert!(
            !content(&terminal, cx).contains("frame"),
            "the update waits for its end"
        );
        // Past the timeout of synchronized updates, which the parser takes from the system
        // clock.
        cx.executor().advance_clock(Duration::from_secs(1));
        assert!(content(&terminal, cx).contains("frame"));
    }
}
