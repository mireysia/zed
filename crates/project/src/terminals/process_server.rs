//! Terminals of the process server of a web IDE server: opened by a request on the control
//! stream, then attached through process streams, whose frames are translated here to and from
//! what a terminal understands.
//!
//! A terminal outlives its streams. When the connection is lost, it attaches again once the
//! session is back, and resumes from the output it received: the server sends the exact bytes
//! it missed, or a snapshot when they are gone. The input typed meanwhile is kept and sent
//! again, and the server skips what it already received. When another client takes the
//! terminal over, it waits to be asked before taking it back.

use std::{collections::VecDeque, rc::Rc, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded},
        oneshot,
    },
    future,
    stream::{self, BoxStream},
};
use gpui::{App, AppContext as _, AsyncApp, Entity, Subscription, Task, WeakEntity};
use parking_lot::Mutex;
use remote::{
    RemoteClient, RemoteClientEvent,
    process_stream::{MAX_INPUT_LEN, ProcessStream},
};
use rpc::proto::{
    self, REMOTE_SERVER_PROJECT_ID, terminal_client_frame, terminal_closed::Reason as CloseReason,
    terminal_server_frame, terminal_signal, terminal_snapshot,
};
use terminal::remote_process::{
    RemoteExitStatus, RemoteForegroundProcess, RemoteProcess, RemoteProcessEvent,
    RemoteProcessMetadata, RemoteProcessRequest, RemoteProcessSender, RemoteProcessStatus,
    RemoteSignal, RemoteSignalTarget, SNAPSHOT_FORMAT_VERSION,
};
use util::ResultExt as _;
use uuid::Uuid;

/// The size the server bounds its terminals to, so that a snapshot claiming more is not
/// allocated as such.
const MAX_SNAPSHOT_COLUMNS: u32 = 1024;
const MAX_SNAPSHOT_LINES: u32 = 512;
/// Input the server may not have received yet, which goes again to the next attachment. Beyond
/// it, the oldest input is forgotten: the last keystrokes are the ones that matter.
const MAX_UNACKNOWLEDGED_INPUT: usize = 64 * 1024;
/// Resizes, clears and signals waiting for the next attachment.
const MAX_PENDING_FRAMES: usize = 16;
/// Attachments in a row that end before the server sent anything, past which the terminal
/// gives up: the server no longer serves it, although the session is up.
const MAX_EMPTY_ATTACHMENTS: usize = 5;
const MIN_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
const LOST: &str = "Lost the connection to the terminal";

/// What to open on the process server.
#[derive(Clone, Debug, Default)]
pub struct ProcessServerTerminalRequest {
    /// The terminal to find again, as after a restart. A new one starts under this id if the
    /// server no longer has it.
    pub terminal_id: Option<String>,
    /// The terminal shell configured on the server when absent.
    pub program: Option<String>,
    pub args: Vec<String>,
    /// Added to the environment that the server builds.
    pub env: HashMap<String, String>,
    pub cwd: Option<String>,
    /// Where the server reads the terminal settings from.
    pub worktree_id: Option<u64>,
    /// Whether the client looks for the terminal again after a restart.
    pub persistent: bool,
}

pub struct ProcessServerTerminal {
    /// False when the terminal was running already, so that its screen comes from the server.
    pub created: bool,
    pub process: RemoteProcess,
}

/// Opens a terminal on the process server of `remote_client`, or finds it again, and attaches
/// to it.
pub fn open_process_server_terminal(
    remote_client: &Entity<RemoteClient>,
    request: ProcessServerTerminalRequest,
    cx: &mut App,
) -> Task<Result<ProcessServerTerminal>> {
    open_terminal(
        Rc::new(RemoteClientConnection(remote_client.downgrade())),
        request,
        cx,
    )
}

/// What the terminals of a process server need from their connection to it.
trait ProcessServerConnection: 'static {
    fn open(
        &self,
        request: proto::TerminalOpen,
        cx: &mut App,
    ) -> Task<Result<proto::TerminalOpenResponse>>;
    /// Goes through the control stream, which the client replays after a reconnection.
    fn close(
        &self,
        request: proto::TerminalClose,
        cx: &mut App,
    ) -> Task<Result<proto::TerminalCloseResponse>>;
    /// Opens a process stream on the current session.
    fn open_stream(&self, cx: &mut App) -> Task<Result<ProcessStream>>;
    /// Whether the session is up, as far as the client knows.
    fn is_connected(&self, cx: &App) -> bool;
    /// Sends on `reconnected` each time the session comes back after it was lost.
    fn observe_reconnections(
        &self,
        reconnected: UnboundedSender<()>,
        cx: &mut App,
    ) -> Option<Subscription>;
    /// Calls `on_change` with whether the session is up, each time that may have changed.
    fn observe_connection(
        &self,
        on_change: Box<dyn Fn(bool)>,
        cx: &mut App,
    ) -> Option<Subscription>;
}

struct RemoteClientConnection(WeakEntity<RemoteClient>);

impl ProcessServerConnection for RemoteClientConnection {
    fn open(
        &self,
        request: proto::TerminalOpen,
        cx: &mut App,
    ) -> Task<Result<proto::TerminalOpenResponse>> {
        match self.0.upgrade() {
            Some(remote_client) => {
                let response = remote_client.read(cx).proto_client().request(request);
                cx.background_spawn(response)
            }
            None => Task::ready(Err(anyhow::anyhow!("disconnected from the server"))),
        }
    }

    fn close(
        &self,
        request: proto::TerminalClose,
        cx: &mut App,
    ) -> Task<Result<proto::TerminalCloseResponse>> {
        match self.0.upgrade() {
            Some(remote_client) => {
                let response = remote_client.read(cx).proto_client().request(request);
                cx.background_spawn(response)
            }
            None => Task::ready(Err(anyhow::anyhow!("disconnected from the server"))),
        }
    }

    fn open_stream(&self, cx: &mut App) -> Task<Result<ProcessStream>> {
        match self.0.upgrade() {
            Some(remote_client) => remote_client.read(cx).open_process_stream(cx),
            None => Task::ready(Err(anyhow::anyhow!("disconnected from the server"))),
        }
    }

    fn is_connected(&self, cx: &App) -> bool {
        self.0.upgrade().is_some_and(|remote_client| {
            remote_client.read(cx).connection_state() == remote::ConnectionState::Connected
        })
    }

    fn observe_reconnections(
        &self,
        reconnected: UnboundedSender<()>,
        cx: &mut App,
    ) -> Option<Subscription> {
        let remote_client = self.0.upgrade()?;
        Some(cx.subscribe(&remote_client, move |_, event, _| {
            if let RemoteClientEvent::Reconnected = event {
                reconnected.unbounded_send(()).ok();
            }
        }))
    }

    fn observe_connection(
        &self,
        on_change: Box<dyn Fn(bool)>,
        cx: &mut App,
    ) -> Option<Subscription> {
        let remote_client = self.0.upgrade()?;
        Some(cx.observe(&remote_client, move |remote_client, cx| {
            on_change(
                remote_client.read(cx).connection_state() == remote::ConnectionState::Connected,
            )
        }))
    }
}

fn open_terminal(
    connection: Rc<dyn ProcessServerConnection>,
    request: ProcessServerTerminalRequest,
    cx: &mut App,
) -> Task<Result<ProcessServerTerminal>> {
    let client_id = Uuid::new_v4().to_string();
    let reopening = request.terminal_id.is_some();
    let terminal_id = request
        .terminal_id
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let open = connection.open(
        proto::TerminalOpen {
            project_id: REMOTE_SERVER_PROJECT_ID,
            terminal_id: terminal_id.clone(),
            kind: proto::TerminalKind::Shell.into(),
            pty: true,
            program: request.program.clone(),
            args: request.args.clone(),
            env: request.env.clone().into_iter().collect(),
            cwd: request.cwd.clone(),
            worktree_id: request.worktree_id,
            // The terminal learns its size once shown, and then resizes the remote one.
            size: None,
            client_id: client_id.clone(),
            persistent: request.persistent,
        },
        cx,
    );
    // Opened meanwhile, but attached only once the server has the terminal.
    let stream = connection.open_stream(cx);
    cx.spawn(async move |cx| {
        let response = open.await.context("opening a terminal on the server")?;
        if reopening && !response.created && response.exit.is_some() {
            // A restored tab expects a shell: one that exited would close it at once.
            log::info!("terminal {terminal_id} exited while the client was away: opening another");
            let close = cx.update(|cx| {
                connection.close(
                    proto::TerminalClose {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        terminal_id,
                        client_id,
                        force: false,
                    },
                    cx,
                )
            });
            close.await.log_err();
            let request = ProcessServerTerminalRequest {
                terminal_id: None,
                ..request
            };
            return cx.update(|cx| open_terminal(connection, request, cx)).await;
        }
        log::debug!(
            "opened terminal {terminal_id} on the server: {:?} with PID {}",
            response.program,
            response.pid
        );
        // The attachments try again.
        let stream = stream.await.context("attaching to a terminal").log_err();
        let resume_offset = response.created.then_some(0);
        let process = cx.update(|cx| {
            Attachments::start(
                connection,
                terminal_id,
                client_id,
                &response,
                resume_offset,
                stream,
                cx,
            )
        });
        Ok(ProcessServerTerminal {
            created: response.created,
            process,
        })
    })
}

/// Where the requests of the terminal go.
enum Link {
    Attached(UnboundedSender<proto::TerminalClientFrame>),
    /// Waiting for the connection: input is kept for the next attachment.
    Waiting,
    /// Another client took the terminal over: input is dropped.
    Elsewhere,
    Closed,
}

/// What the requests of a terminal and its attachments share.
struct Shared {
    terminal_id: String,
    client_id: String,
    state: Mutex<SharedState>,
}

struct SharedState {
    link: Link,
    /// The offset of the next output byte, from which an attachment resumes. Unknown before the
    /// first output of a terminal found again, which then starts from a snapshot.
    next_offset: Option<u64>,
    next_input_seq: u64,
    /// Input that the server may not have received yet, by `input_seq`.
    unacknowledged_input: VecDeque<(u64, Vec<u8>)>,
    unacknowledged_len: usize,
    pending_frames: Vec<terminal_client_frame::Frame>,
    size: Option<proto::TerminalSize>,
    /// Whether the attachment flows, as far as its stream tells.
    stream_status: RemoteProcessStatus,
    /// Whether the session is up, as far as the client knows. A stream outlives a short network
    /// failure without noticing it: the session tells first.
    connection_up: bool,
    /// The status the terminal shows, sent on `statuses` when it changes.
    shown_status: RemoteProcessStatus,
    statuses: UnboundedSender<RemoteProcessStatus>,
    exited: bool,
}

enum Control {
    /// The terminal was closed: ends the process unless another client owns it.
    Close,
    Reattach,
}

/// How an attachment ended.
#[derive(Debug, PartialEq)]
enum AttachmentEnd {
    /// The stream ended without a reason, as when the session is lost.
    Lost {
        received_frames: bool,
    },
    TakenOver,
    /// No attachment follows.
    Final,
}

impl Shared {
    fn send(&self, request: RemoteProcessRequest, control: &UnboundedSender<Control>) {
        let mut state = self.state.lock();
        match request {
            RemoteProcessRequest::Input(data) => {
                if !matches!(state.link, Link::Attached(_) | Link::Waiting) {
                    return;
                }
                for chunk in data.chunks(MAX_INPUT_LEN) {
                    state.next_input_seq += 1;
                    let input_seq = state.next_input_seq;
                    state.remember_input(input_seq, chunk.to_vec());
                    state.send(terminal_client_frame::Frame::Input(proto::TerminalInput {
                        data: chunk.to_vec(),
                        input_seq,
                    }));
                }
            }
            RemoteProcessRequest::Resize(size) => {
                let size = proto::TerminalSize {
                    cols: size.columns.into(),
                    rows: size.lines.into(),
                    cell_width: size.cell_width.into(),
                    cell_height: size.cell_height.into(),
                };
                state.size = Some(size);
                // The next attachment carries the size.
                if matches!(state.link, Link::Attached(_)) {
                    state.send(terminal_client_frame::Frame::Resize(size));
                }
            }
            RemoteProcessRequest::Clear => {
                state.send_or_keep(terminal_client_frame::Frame::Clear(proto::TerminalClear {}))
            }
            RemoteProcessRequest::Signal { signal, target } => state.send_or_keep(
                terminal_client_frame::Frame::Signal(proto::TerminalSignal {
                    signal: match signal {
                        RemoteSignal::Hangup => terminal_signal::Signal::Hangup,
                        RemoteSignal::Kill => terminal_signal::Signal::Kill,
                    }
                    .into(),
                    target: match target {
                        RemoteSignalTarget::Foreground => terminal_signal::Target::Foreground,
                        RemoteSignalTarget::Process => terminal_signal::Target::Shell,
                    }
                    .into(),
                }),
            ),
            RemoteProcessRequest::Ack { parsed_offset } => {
                if matches!(state.link, Link::Attached(_)) {
                    state.send(terminal_client_frame::Frame::Ack(proto::TerminalAck {
                        parsed_offset,
                    }));
                }
            }
            RemoteProcessRequest::Close => {
                // The process of another client is not this terminal's to end.
                let owned = !matches!(state.link, Link::Elsewhere | Link::Closed);
                state.link = Link::Closed;
                if owned {
                    control.unbounded_send(Control::Close).ok();
                }
            }
            RemoteProcessRequest::Reattach => {
                control.unbounded_send(Control::Reattach).ok();
            }
        }
    }

    /// Starts an attachment on `stream`, resuming from the output received so far. Returns its
    /// events, which tell `end` how it ended once they are all read.
    fn attach(
        self: &Arc<Self>,
        stream: ProcessStream,
        end: oneshot::Sender<AttachmentEnd>,
    ) -> BoxStream<'static, RemoteProcessEvent> {
        let ProcessStream { incoming, outgoing } = stream;
        let mut state = self.state.lock();
        let send = |frame| {
            outgoing
                .unbounded_send(proto::TerminalClientFrame { frame: Some(frame) })
                .ok();
        };
        send(terminal_client_frame::Frame::Attach(
            proto::TerminalAttach {
                terminal_id: self.terminal_id.clone(),
                resume_offset: state.next_offset,
                history_lines: None,
                size: state.size,
                client_id: self.client_id.clone(),
            },
        ));
        for frame in state.pending_frames.drain(..) {
            send(frame);
        }
        for (input_seq, data) in &state.unacknowledged_input {
            send(terminal_client_frame::Frame::Input(proto::TerminalInput {
                data: data.clone(),
                input_seq: *input_seq,
            }));
        }
        state.link = Link::Attached(outgoing);
        drop(state);

        let shared = self.clone();
        let mut end = Some(end);
        let mut received_frames = false;
        let mut ended = false;
        incoming
            .map(Some)
            .chain(stream::once(future::ready(None)))
            .filter_map(move |frame| {
                if ended {
                    return future::ready(None);
                }
                let mut state = shared.state.lock();
                let (events, outcome) = match frame {
                    Some(Ok(frame)) => {
                        received_frames = true;
                        state.receive(frame)
                    }
                    Some(Err(error)) => {
                        log::info!("terminal stream broken: {error:#}");
                        state.lose(received_frames)
                    }
                    None => state.lose(received_frames),
                };
                drop(state);
                if let Some(outcome) = outcome {
                    ended = true;
                    if let Some(end) = end.take() {
                        end.send(outcome).ok();
                    }
                }
                future::ready((!events.is_empty()).then(|| stream::iter(events)))
            })
            .flatten()
            .boxed()
    }
}

impl SharedState {
    fn send(&self, frame: terminal_client_frame::Frame) {
        if let Link::Attached(outgoing) = &self.link {
            outgoing
                .unbounded_send(proto::TerminalClientFrame { frame: Some(frame) })
                .ok();
        }
    }

    fn send_or_keep(&mut self, frame: terminal_client_frame::Frame) {
        match &self.link {
            Link::Attached(_) => self.send(frame),
            Link::Waiting if self.pending_frames.len() < MAX_PENDING_FRAMES => {
                self.pending_frames.push(frame)
            }
            Link::Waiting | Link::Elsewhere | Link::Closed => {}
        }
    }

    fn remember_input(&mut self, input_seq: u64, data: Vec<u8>) {
        self.unacknowledged_len += data.len();
        self.unacknowledged_input.push_back((input_seq, data));
        while self.unacknowledged_len > MAX_UNACKNOWLEDGED_INPUT
            && let Some((_, data)) = self.unacknowledged_input.pop_front()
        {
            self.unacknowledged_len -= data.len();
        }
    }

    fn acknowledge_input(&mut self, input_ack: u64) {
        while let Some((input_seq, data)) = self.unacknowledged_input.front()
            && *input_seq <= input_ack
        {
            self.unacknowledged_len -= data.len();
            self.unacknowledged_input.pop_front();
        }
    }

    /// The events of a frame of the server, and how the attachment ended if it did.
    fn receive(
        &mut self,
        frame: proto::TerminalServerFrame,
    ) -> (Vec<RemoteProcessEvent>, Option<AttachmentEnd>) {
        let mut events = Vec::new();
        if !matches!(
            frame.frame,
            Some(terminal_server_frame::Frame::Closed(_)) | None
        ) {
            self.set_stream_status(RemoteProcessStatus::Attached);
        }
        let Some(frame) = frame.frame else {
            log::debug!("ignored a terminal frame of an unknown kind");
            return (events, None);
        };
        let event = match frame {
            terminal_server_frame::Frame::Output(output) => {
                self.next_offset = Some(output.offset + output.data.len() as u64);
                self.acknowledge_input(output.input_ack);
                RemoteProcessEvent::Output {
                    offset: output.offset,
                    data: output.data,
                }
            }
            terminal_server_frame::Frame::Snapshot(snapshot) => {
                self.next_offset = Some(snapshot.offset);
                snapshot_event(snapshot)
            }
            terminal_server_frame::Frame::Metadata(metadata) => {
                RemoteProcessEvent::Metadata(RemoteProcessMetadata {
                    pid: metadata.pid,
                    foreground: metadata
                        .foreground
                        .map(|foreground| RemoteForegroundProcess {
                            name: foreground.name,
                            argv: foreground.argv,
                        }),
                    cwd: metadata.cwd,
                })
            }
            terminal_server_frame::Frame::Exit(exit) => {
                self.exited = true;
                RemoteProcessEvent::Exit(RemoteExitStatus {
                    code: exit.code,
                    signal: exit.signal,
                })
            }
            terminal_server_frame::Frame::Closed(closed) => {
                let reason = match closed.reason() {
                    CloseReason::TakenOver => {
                        // The input sent so far may or may not have reached the process: the
                        // other client has it now.
                        self.link = Link::Elsewhere;
                        self.unacknowledged_input.clear();
                        self.unacknowledged_len = 0;
                        self.pending_frames.clear();
                        self.set_stream_status(RemoteProcessStatus::AttachedElsewhere);
                        return (events, Some(AttachmentEnd::TakenOver));
                    }
                    CloseReason::UnknownTerminal => "The server no longer has this terminal",
                    CloseReason::ProtocolError => "The server closed this terminal on an error",
                    CloseReason::Shutdown => "The server shut down",
                };
                self.link = Link::Closed;
                events.push(RemoteProcessEvent::Detached(reason.to_string()));
                return (events, Some(AttachmentEnd::Final));
            }
        };
        events.push(event);
        (events, None)
    }

    /// The stream ended without telling why.
    fn lose(&mut self, received_frames: bool) -> (Vec<RemoteProcessEvent>, Option<AttachmentEnd>) {
        if self.exited || matches!(self.link, Link::Closed) {
            self.link = Link::Closed;
            return (Vec::new(), Some(AttachmentEnd::Final));
        }
        self.link = Link::Waiting;
        self.set_stream_status(RemoteProcessStatus::Reconnecting);
        (Vec::new(), Some(AttachmentEnd::Lost { received_frames }))
    }

    fn set_stream_status(&mut self, status: RemoteProcessStatus) {
        self.stream_status = status;
        self.publish_status();
    }

    fn set_connection_up(&mut self, connection_up: bool) {
        self.connection_up = connection_up;
        self.publish_status();
    }

    /// Tells the terminal its status, if it changed: reconnecting as soon as the session is
    /// lost, even while the stream still flows.
    fn publish_status(&mut self) {
        let status = match self.stream_status {
            RemoteProcessStatus::Attached if !self.connection_up => {
                RemoteProcessStatus::Reconnecting
            }
            status => status,
        };
        if status != self.shown_status {
            self.shown_status = status;
            self.statuses.unbounded_send(status).ok();
        }
    }
}

fn snapshot_event(snapshot: proto::TerminalSnapshot) -> RemoteProcessEvent {
    if snapshot.format_version != SNAPSHOT_FORMAT_VERSION {
        log::warn!(
            "terminal snapshot of format {} from server {:?}, this client knows format \
             {SNAPSHOT_FORMAT_VERSION}",
            snapshot.format_version,
            snapshot.build
        );
    }
    match snapshot.kind() {
        terminal_snapshot::Kind::Full => {
            let size = snapshot.size.unwrap_or_default();
            RemoteProcessEvent::FullSnapshot {
                offset: snapshot.offset,
                columns: size.cols.clamp(1, MAX_SNAPSHOT_COLUMNS) as usize,
                lines: size.rows.clamp(1, MAX_SNAPSHOT_LINES) as usize,
                vt: snapshot.vt,
            }
        }
        terminal_snapshot::Kind::Refresh => RemoteProcessEvent::RefreshSnapshot {
            offset: snapshot.offset,
            vt: snapshot.vt,
        },
    }
}

/// The attachments of a terminal, one after the other.
struct Attachments {
    connection: Rc<dyn ProcessServerConnection>,
    shared: Arc<Shared>,
    control: UnboundedReceiver<Control>,
    reconnected: UnboundedReceiver<()>,
    attachments: UnboundedSender<BoxStream<'static, RemoteProcessEvent>>,
}

/// What the attachments do next, besides waiting.
enum Next {
    Attach(ProcessStream),
    /// The terminal is gone.
    Stop,
}

impl Attachments {
    /// Attaches to the terminal `terminal_id`, through `stream` first, and returns the process
    /// for a terminal to attach to.
    fn start(
        connection: Rc<dyn ProcessServerConnection>,
        terminal_id: String,
        client_id: String,
        response: &proto::TerminalOpenResponse,
        resume_offset: Option<u64>,
        stream: Option<ProcessStream>,
        cx: &mut App,
    ) -> RemoteProcess {
        let (statuses_tx, statuses_rx) = unbounded();
        let shared = Arc::new(Shared {
            terminal_id: terminal_id.clone(),
            client_id,
            state: Mutex::new(SharedState {
                link: Link::Waiting,
                next_offset: resume_offset,
                next_input_seq: 0,
                unacknowledged_input: VecDeque::new(),
                unacknowledged_len: 0,
                pending_frames: Vec::new(),
                size: None,
                stream_status: RemoteProcessStatus::Attached,
                connection_up: true,
                shown_status: RemoteProcessStatus::Attached,
                statuses: statuses_tx,
                exited: false,
            }),
        });
        let (control_tx, control_rx) = unbounded();
        let (reconnected_tx, reconnected_rx) = unbounded();
        let (attachments_tx, attachments_rx) = unbounded();
        let subscriptions = [
            connection.observe_reconnections(reconnected_tx, cx),
            connection.observe_connection(
                Box::new({
                    let shared = shared.clone();
                    move |connection_up| shared.state.lock().set_connection_up(connection_up)
                }),
                cx,
            ),
        ];
        let sender = RemoteProcessSender::new({
            let shared = shared.clone();
            move |request| shared.send(request, &control_tx)
        });
        let attachments = Self {
            connection,
            shared,
            control: control_rx,
            reconnected: reconnected_rx,
            attachments: attachments_tx,
        };
        cx.spawn(async move |cx| {
            attachments.run(stream, cx).await;
            drop(subscriptions);
        })
        .detach();
        RemoteProcess {
            id: Some(terminal_id),
            pid: response.pid,
            program: response.program.clone(),
            // The status goes apart, as it changes while an attachment flows.
            events: stream::select(
                attachments_rx.flatten(),
                statuses_rx.map(RemoteProcessEvent::Status),
            )
            .boxed(),
            sender,
        }
    }

    async fn run(mut self, mut stream: Option<ProcessStream>, cx: &mut AsyncApp) {
        let mut empty_attachments = 0;
        loop {
            let next = match stream.take() {
                Some(stream) => Next::Attach(stream),
                None => self.connect(cx).await,
            };
            let Next::Attach(stream) = next else {
                return;
            };
            if matches!(self.shared.state.lock().link, Link::Closed) {
                return self.wait_for_the_end(cx).await;
            }
            let (end_tx, mut end_rx) = oneshot::channel();
            let events = self.shared.attach(stream, end_tx);
            if self.attachments.unbounded_send(events).is_err() {
                return;
            }
            let end = loop {
                futures::select_biased! {
                    end = end_rx => break end.unwrap_or(AttachmentEnd::Final),
                    control = self.control.next() => match control {
                        Some(control) => self.handle(control, cx),
                        None => return,
                    },
                }
            };
            match end {
                AttachmentEnd::Lost { received_frames } => {
                    empty_attachments = if received_frames {
                        0
                    } else {
                        empty_attachments + 1
                    };
                    if empty_attachments >= MAX_EMPTY_ATTACHMENTS {
                        log::warn!(
                            "terminal {}: no attachment went through, giving up",
                            self.shared.terminal_id
                        );
                        self.shared.state.lock().link = Link::Closed;
                        self.detach(LOST);
                        return self.wait_for_the_end(cx).await;
                    }
                }
                AttachmentEnd::TakenOver => {
                    if !self.wait_for_reattach(cx).await {
                        return;
                    }
                }
                AttachmentEnd::Final => return self.wait_for_the_end(cx).await,
            }
        }
    }

    /// Opens a stream once the session is up, trying again until it opens.
    async fn connect(&mut self, cx: &mut AsyncApp) -> Next {
        let mut attempts: u32 = 0;
        loop {
            let delay = if cx.update(|cx| self.connection.is_connected(cx)) {
                let opening = cx.update(|cx| self.connection.open_stream(cx));
                match opening.await {
                    Ok(stream) => return Next::Attach(stream),
                    Err(error) => log::debug!(
                        "terminal {}: no stream yet: {error:#}",
                        self.shared.terminal_id
                    ),
                }
                attempts += 1;
                // While the client says it is connected, the session may be lost already,
                // until its heartbeat notices.
                MIN_RETRY_DELAY
                    .saturating_mul(1 << attempts.min(6))
                    .min(MAX_RETRY_DELAY)
            } else {
                // Woken up by the reconnection: the delay only checks the state again.
                MAX_RETRY_DELAY
            };
            let mut timer = cx.background_executor().timer(delay).fuse();
            futures::select_biased! {
                control = self.control.next() => match control {
                    Some(control) => self.handle(control, cx),
                    None => return Next::Stop,
                },
                _ = self.reconnected.next() => attempts = 0,
                () = timer => {}
            }
        }
    }

    /// Waits for the terminal to take its process back. Returns false when the terminal is gone.
    async fn wait_for_reattach(&mut self, cx: &mut AsyncApp) -> bool {
        loop {
            match self.control.next().await {
                Some(Control::Reattach) => {
                    let mut state = self.shared.state.lock();
                    if matches!(state.link, Link::Elsewhere) {
                        state.link = Link::Waiting;
                        return true;
                    }
                }
                Some(Control::Close) => self.handle(Control::Close, cx),
                None => return false,
            }
        }
    }

    /// Keeps closing the process on request until the terminal is gone.
    async fn wait_for_the_end(mut self, cx: &mut AsyncApp) {
        while let Some(control) = self.control.next().await {
            self.handle(control, cx);
        }
    }

    fn handle(&self, control: Control, cx: &mut AsyncApp) {
        match control {
            Control::Close => {
                let close = cx.update(|cx| {
                    self.connection.close(
                        proto::TerminalClose {
                            project_id: REMOTE_SERVER_PROJECT_ID,
                            terminal_id: self.shared.terminal_id.clone(),
                            client_id: self.shared.client_id.clone(),
                            force: false,
                        },
                        cx,
                    )
                });
                let terminal_id = self.shared.terminal_id.clone();
                cx.background_spawn(async move {
                    match close.await {
                        Ok(response) => {
                            log::debug!("closed terminal {terminal_id}: {:?}", response.outcome())
                        }
                        Err(error) => log::info!("closing terminal {terminal_id}: {error:#}"),
                    }
                })
                .detach();
            }
            // Only a terminal attached elsewhere is taken back.
            Control::Reattach => {}
        }
    }

    fn detach(&self, reason: &str) {
        self.attachments
            .unbounded_send(
                stream::once(future::ready(RemoteProcessEvent::Detached(
                    reason.to_string(),
                )))
                .boxed(),
            )
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use gpui::TestAppContext;
    use terminal::remote_process::RemoteTerminalSize;

    use super::*;

    /// The server side of a process stream.
    struct ServerStream {
        frames: UnboundedSender<Result<proto::TerminalServerFrame>>,
        received: UnboundedReceiver<proto::TerminalClientFrame>,
    }

    impl ServerStream {
        fn send(&self, frame: terminal_server_frame::Frame) {
            self.frames
                .unbounded_send(Ok(proto::TerminalServerFrame { frame: Some(frame) }))
                .expect("the client reads the stream");
        }

        fn output(&self, offset: u64, data: &[u8], input_ack: u64) {
            self.send(terminal_server_frame::Frame::Output(
                proto::TerminalOutput {
                    offset,
                    data: data.to_vec(),
                    input_ack,
                },
            ));
        }

        fn received(&mut self) -> Vec<terminal_client_frame::Frame> {
            std::iter::from_fn(|| self.received.try_recv().ok())
                .filter_map(|frame| frame.frame)
                .collect()
        }
    }

    #[derive(Default)]
    struct FakeServer {
        responses: RefCell<VecDeque<proto::TerminalOpenResponse>>,
        opened: RefCell<Vec<proto::TerminalOpen>>,
        closed: RefCell<Vec<proto::TerminalClose>>,
        connected: Cell<bool>,
        streams: RefCell<VecDeque<ServerStream>>,
        reconnections: RefCell<Vec<UnboundedSender<()>>>,
        connection_observers: RefCell<Vec<Box<dyn Fn(bool)>>>,
    }

    impl FakeServer {
        fn new(responses: impl IntoIterator<Item = proto::TerminalOpenResponse>) -> Rc<Self> {
            let server = Self::default();
            server.responses.borrow_mut().extend(responses);
            server.connected.set(true);
            Rc::new(server)
        }

        fn next_stream(&self) -> ServerStream {
            self.streams
                .borrow_mut()
                .pop_front()
                .expect("the client opened a stream")
        }

        /// The session is lost, which the streams may not notice yet.
        fn disconnect(&self) {
            self.connected.set(false);
            for observer in self.connection_observers.borrow().iter() {
                observer(false);
            }
        }

        fn reconnect(&self) {
            self.connected.set(true);
            for observer in self.connection_observers.borrow().iter() {
                observer(true);
            }
            for reconnected in self.reconnections.borrow().iter() {
                reconnected.unbounded_send(()).ok();
            }
        }
    }

    impl ProcessServerConnection for Rc<FakeServer> {
        fn open(
            &self,
            request: proto::TerminalOpen,
            _: &mut App,
        ) -> Task<Result<proto::TerminalOpenResponse>> {
            self.opened.borrow_mut().push(request);
            let response = self.responses.borrow_mut().pop_front();
            Task::ready(response.context("no more terminals"))
        }

        fn close(
            &self,
            request: proto::TerminalClose,
            _: &mut App,
        ) -> Task<Result<proto::TerminalCloseResponse>> {
            self.closed.borrow_mut().push(request);
            Task::ready(Ok(proto::TerminalCloseResponse::default()))
        }

        fn open_stream(&self, _: &mut App) -> Task<Result<ProcessStream>> {
            if !self.connected.get() {
                return Task::ready(Err(anyhow::anyhow!("disconnected")));
            }
            let (frames_tx, frames_rx) = unbounded();
            let (received_tx, received_rx) = unbounded();
            self.streams.borrow_mut().push_back(ServerStream {
                frames: frames_tx,
                received: received_rx,
            });
            Task::ready(Ok(ProcessStream {
                incoming: frames_rx,
                outgoing: received_tx,
            }))
        }

        fn is_connected(&self, _: &App) -> bool {
            self.connected.get()
        }

        fn observe_reconnections(
            &self,
            reconnected: UnboundedSender<()>,
            _: &mut App,
        ) -> Option<Subscription> {
            self.reconnections.borrow_mut().push(reconnected);
            None
        }

        fn observe_connection(
            &self,
            on_change: Box<dyn Fn(bool)>,
            _: &mut App,
        ) -> Option<Subscription> {
            self.connection_observers.borrow_mut().push(on_change);
            None
        }
    }

    fn created(pid: u32) -> proto::TerminalOpenResponse {
        proto::TerminalOpenResponse {
            created: true,
            pid,
            program: "/bin/bash".to_string(),
            exit: None,
        }
    }

    fn open(
        server: &Rc<FakeServer>,
        request: ProcessServerTerminalRequest,
        cx: &mut TestAppContext,
    ) -> ProcessServerTerminal {
        let opened = cx.update(|cx| open_terminal(Rc::new(server.clone()), request, cx));
        cx.run_until_parked();
        futures::executor::block_on(opened).expect("the terminal opens")
    }

    fn events(process: &mut RemoteProcess) -> Vec<RemoteProcessEvent> {
        std::iter::from_fn(|| process.events.next().now_or_never().flatten()).collect()
    }

    /// Runs the attachments and reads the events, as the terminal does, until nothing changes.
    /// The end of an attachment is only known once its events are read, and it may come
    /// without an event.
    fn settle(process: &mut RemoteProcess, cx: &mut TestAppContext) -> Vec<RemoteProcessEvent> {
        let mut all = Vec::new();
        let mut quiet_rounds = 0;
        while quiet_rounds < 2 {
            cx.run_until_parked();
            let new = events(process);
            quiet_rounds = if new.is_empty() { quiet_rounds + 1 } else { 0 };
            all.extend(new);
        }
        all
    }

    /// The statuses apart from the other events: they come on their own channel.
    fn split(
        events: Vec<RemoteProcessEvent>,
    ) -> (Vec<RemoteProcessStatus>, Vec<RemoteProcessEvent>) {
        let mut statuses = Vec::new();
        let mut others = Vec::new();
        for event in events {
            match event {
                RemoteProcessEvent::Status(status) => statuses.push(status),
                event => others.push(event),
            }
        }
        (statuses, others)
    }

    fn attach_frame(frame: &terminal_client_frame::Frame) -> &proto::TerminalAttach {
        match frame {
            terminal_client_frame::Frame::Attach(attach) => attach,
            frame => panic!("expected an attachment, got {frame:?}"),
        }
    }

    fn inputs(frames: &[terminal_client_frame::Frame]) -> Vec<(Vec<u8>, u64)> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                terminal_client_frame::Frame::Input(input) => {
                    Some((input.data.clone(), input.input_seq))
                }
                _ => None,
            })
            .collect()
    }

    #[gpui::test]
    async fn requests_become_frames(cx: &mut TestAppContext) {
        let server = FakeServer::new([created(31)]);
        let terminal = open(
            &server,
            ProcessServerTerminalRequest {
                program: Some("/bin/bash".to_string()),
                persistent: true,
                ..ProcessServerTerminalRequest::default()
            },
            cx,
        );
        let process = terminal.process;
        assert!(terminal.created);
        assert_eq!(process.pid, 31);
        let opened = server.opened.borrow()[0].clone();
        assert_eq!(process.id.as_deref(), Some(opened.terminal_id.as_str()));
        assert!(opened.persistent);
        assert!(!opened.client_id.is_empty());

        let mut stream = server.next_stream();
        let frames = stream.received();
        let attach = attach_frame(&frames[0]);
        assert_eq!(attach.terminal_id, opened.terminal_id);
        assert_eq!(attach.client_id, opened.client_id);
        assert_eq!(attach.resume_offset, Some(0), "a new terminal starts at 0");

        let paste = vec![b'p'; MAX_INPUT_LEN * 2 + 1];
        process.sender.send(RemoteProcessRequest::Input(paste));
        process
            .sender
            .send(RemoteProcessRequest::Input(b"\r".to_vec()));
        let sizes = inputs(&stream.received())
            .into_iter()
            .map(|(data, input_seq)| (data.len(), input_seq))
            .collect::<Vec<_>>();
        assert_eq!(
            sizes,
            [(MAX_INPUT_LEN, 1), (MAX_INPUT_LEN, 2), (1, 3), (1, 4)],
            "input is split within the frame limit, in order"
        );

        for request in [
            RemoteProcessRequest::Resize(RemoteTerminalSize {
                columns: 120,
                lines: 40,
                cell_width: 9,
                cell_height: 18,
            }),
            RemoteProcessRequest::Clear,
            RemoteProcessRequest::Signal {
                signal: RemoteSignal::Kill,
                target: RemoteSignalTarget::Foreground,
            },
            RemoteProcessRequest::Signal {
                signal: RemoteSignal::Hangup,
                target: RemoteSignalTarget::Process,
            },
            RemoteProcessRequest::Ack { parsed_offset: 77 },
        ] {
            process.sender.send(request);
        }
        assert_eq!(
            stream.received(),
            [
                terminal_client_frame::Frame::Resize(proto::TerminalSize {
                    cols: 120,
                    rows: 40,
                    cell_width: 9,
                    cell_height: 18,
                }),
                terminal_client_frame::Frame::Clear(proto::TerminalClear {}),
                terminal_client_frame::Frame::Signal(proto::TerminalSignal {
                    signal: terminal_signal::Signal::Kill.into(),
                    target: terminal_signal::Target::Foreground.into(),
                }),
                terminal_client_frame::Frame::Signal(proto::TerminalSignal {
                    signal: terminal_signal::Signal::Hangup.into(),
                    target: terminal_signal::Target::Shell.into(),
                }),
                terminal_client_frame::Frame::Ack(proto::TerminalAck { parsed_offset: 77 }),
            ]
        );

        process.sender.send(RemoteProcessRequest::Close);
        drop(process);
        cx.run_until_parked();
        let closed = server.closed.borrow().clone();
        assert_eq!(
            closed,
            [proto::TerminalClose {
                project_id: REMOTE_SERVER_PROJECT_ID,
                terminal_id: opened.terminal_id.clone(),
                client_id: opened.client_id,
                force: false,
            }],
            "closing goes through the control stream"
        );
        assert!(
            stream.received.try_recv().is_err(),
            "the stream is finished once the terminal is gone"
        );
    }

    #[gpui::test]
    async fn frames_become_events(cx: &mut TestAppContext) {
        let server = FakeServer::new([created(31)]);
        let mut process = open(&server, ProcessServerTerminalRequest::default(), cx).process;
        let stream = server.next_stream();
        let frames = [
            terminal_server_frame::Frame::Metadata(proto::TerminalMetadata {
                pid: Some(31),
                title: Some("ignored".to_string()),
                foreground: Some(proto::TerminalForegroundProcess {
                    name: "bash".to_string(),
                    argv: vec!["-bash".to_string()],
                }),
                cwd: Some("/workspace/repo".to_string()),
            }),
            terminal_server_frame::Frame::Output(proto::TerminalOutput {
                offset: 0,
                data: b"$ ".to_vec(),
                input_ack: 0,
            }),
            terminal_server_frame::Frame::Snapshot(proto::TerminalSnapshot {
                format_version: SNAPSHOT_FORMAT_VERSION,
                build: "test".to_string(),
                offset: 2,
                size: Some(proto::TerminalSize {
                    cols: 100_000,
                    rows: 0,
                    cell_width: 0,
                    cell_height: 0,
                }),
                kind: terminal_snapshot::Kind::Full.into(),
                vt: b"full".to_vec(),
            }),
            terminal_server_frame::Frame::Snapshot(proto::TerminalSnapshot {
                format_version: SNAPSHOT_FORMAT_VERSION + 1,
                build: "newer".to_string(),
                offset: 9,
                size: None,
                kind: terminal_snapshot::Kind::Refresh.into(),
                vt: b"refresh".to_vec(),
            }),
            terminal_server_frame::Frame::Exit(proto::TerminalExit {
                code: None,
                signal: Some(9),
            }),
        ];
        for frame in frames {
            stream.send(frame);
        }
        stream
            .frames
            .unbounded_send(Ok(proto::TerminalServerFrame { frame: None }))
            .expect("the client reads the stream");
        stream
            .frames
            .unbounded_send(Err(anyhow::anyhow!("connection lost")))
            .expect("the client reads the stream");
        assert_eq!(
            settle(&mut process, cx),
            [
                RemoteProcessEvent::Metadata(RemoteProcessMetadata {
                    pid: Some(31),
                    foreground: Some(RemoteForegroundProcess {
                        name: "bash".to_string(),
                        argv: vec!["-bash".to_string()],
                    }),
                    cwd: Some("/workspace/repo".to_string()),
                }),
                RemoteProcessEvent::Output {
                    offset: 0,
                    data: b"$ ".to_vec(),
                },
                RemoteProcessEvent::FullSnapshot {
                    offset: 2,
                    columns: MAX_SNAPSHOT_COLUMNS as usize,
                    lines: 1,
                    vt: b"full".to_vec(),
                },
                RemoteProcessEvent::RefreshSnapshot {
                    offset: 9,
                    vt: b"refresh".to_vec(),
                },
                RemoteProcessEvent::Exit(RemoteExitStatus {
                    code: None,
                    signal: Some(9),
                }),
            ],
            "the end of an exited process is not a lost connection"
        );
        assert!(
            server.streams.borrow().is_empty(),
            "an exited process is not attached again"
        );
    }

    #[gpui::test]
    async fn lost_attachments_resume_where_they_stopped(cx: &mut TestAppContext) {
        let server = FakeServer::new([created(31)]);
        let mut process = open(&server, ProcessServerTerminalRequest::default(), cx).process;
        let mut stream = server.next_stream();
        stream.received();
        process
            .sender
            .send(RemoteProcessRequest::Input(b"ls\r".to_vec()));
        process
            .sender
            .send(RemoteProcessRequest::Input(b"pwd\r".to_vec()));
        process
            .sender
            .send(RemoteProcessRequest::Resize(RemoteTerminalSize {
                columns: 100,
                lines: 30,
                cell_width: 0,
                cell_height: 0,
            }));
        stream.output(0, b"$ ls\r\n", 1);
        settle(&mut process, cx);

        // The session is lost: the server sent more than the client received.
        server.disconnect();
        drop(stream);
        assert_eq!(
            settle(&mut process, cx),
            [RemoteProcessEvent::Status(
                RemoteProcessStatus::Reconnecting
            )]
        );
        process
            .sender
            .send(RemoteProcessRequest::Input(b"date\r".to_vec()));
        process.sender.send(RemoteProcessRequest::Clear);
        cx.executor().advance_clock(MAX_RETRY_DELAY);
        assert!(server.streams.borrow().is_empty(), "still disconnected");

        server.reconnect();
        settle(&mut process, cx);
        let mut stream = server.next_stream();
        let frames = stream.received();
        let attach = attach_frame(&frames[0]);
        assert_eq!(attach.resume_offset, Some(6), "after the output received");
        assert_eq!(
            attach.size,
            Some(proto::TerminalSize {
                cols: 100,
                rows: 30,
                cell_width: 0,
                cell_height: 0,
            })
        );
        assert_eq!(
            frames[1],
            terminal_client_frame::Frame::Clear(proto::TerminalClear {})
        );
        assert_eq!(
            inputs(&frames),
            [(b"pwd\r".to_vec(), 2), (b"date\r".to_vec(), 3)],
            "the input that the server did not acknowledge goes again, in order"
        );

        stream.output(6, b"$ pwd\r\n", 3);
        assert_eq!(
            split(settle(&mut process, cx)),
            (
                vec![RemoteProcessStatus::Attached],
                vec![RemoteProcessEvent::Output {
                    offset: 6,
                    data: b"$ pwd\r\n".to_vec(),
                }]
            )
        );

        // Lost again, while the client still believes it is connected: the stream reopens
        // after a delay. The log no longer has the offset: the server sends a snapshot.
        drop(stream);
        settle(&mut process, cx);
        let mut stream = server.next_stream();
        let frames = stream.received();
        assert_eq!(attach_frame(&frames[0]).resume_offset, Some(13));
        assert!(inputs(&frames).is_empty(), "all input was acknowledged");
        stream.send(terminal_server_frame::Frame::Snapshot(
            proto::TerminalSnapshot {
                format_version: SNAPSHOT_FORMAT_VERSION,
                build: "test".to_string(),
                offset: 5000,
                size: Some(proto::TerminalSize {
                    cols: 100,
                    rows: 30,
                    cell_width: 0,
                    cell_height: 0,
                }),
                kind: terminal_snapshot::Kind::Full.into(),
                vt: b"screen".to_vec(),
            },
        ));
        let (statuses, events) = split(settle(&mut process, cx));
        assert_eq!(statuses, [RemoteProcessStatus::Attached]);
        assert!(matches!(
            events.as_slice(),
            [RemoteProcessEvent::FullSnapshot { offset: 5000, .. }]
        ));
        drop(stream);
        settle(&mut process, cx);
        assert_eq!(
            attach_frame(&server.next_stream().received()[0]).resume_offset,
            Some(5000)
        );
    }

    /// A short network failure may leave the stream up: the session tells the terminal first,
    /// and the stream goes on once the session is back.
    #[gpui::test]
    async fn terminals_say_when_the_session_is_lost(cx: &mut TestAppContext) {
        let server = FakeServer::new([created(31)]);
        let mut process = open(&server, ProcessServerTerminalRequest::default(), cx).process;
        let mut stream = server.next_stream();
        stream.received();
        server.disconnect();
        assert_eq!(
            settle(&mut process, cx),
            [RemoteProcessEvent::Status(
                RemoteProcessStatus::Reconnecting
            )]
        );
        process
            .sender
            .send(RemoteProcessRequest::Input(b"ls\r".to_vec()));
        assert_eq!(
            inputs(&stream.received()),
            [(b"ls\r".to_vec(), 1)],
            "the stream may still deliver the input"
        );

        server.reconnect();
        stream.output(0, b"$ ls\r\n", 1);
        assert_eq!(
            split(settle(&mut process, cx)),
            (
                vec![RemoteProcessStatus::Attached],
                vec![RemoteProcessEvent::Output {
                    offset: 0,
                    data: b"$ ls\r\n".to_vec(),
                }]
            )
        );
        assert!(
            server.streams.borrow().is_empty(),
            "the stream survived: no new attachment"
        );
    }

    #[gpui::test]
    async fn taken_over_terminals_wait_to_be_taken_back(cx: &mut TestAppContext) {
        let server = FakeServer::new([created(31)]);
        let mut process = open(&server, ProcessServerTerminalRequest::default(), cx).process;
        let mut stream = server.next_stream();
        stream.received();
        process
            .sender
            .send(RemoteProcessRequest::Input(b"unacknowledged".to_vec()));
        stream.output(0, b"$ ", 0);
        stream.send(terminal_server_frame::Frame::Closed(
            proto::TerminalClosed {
                reason: CloseReason::TakenOver.into(),
            },
        ));
        assert_eq!(
            split(settle(&mut process, cx)),
            (
                vec![RemoteProcessStatus::AttachedElsewhere],
                vec![RemoteProcessEvent::Output {
                    offset: 0,
                    data: b"$ ".to_vec(),
                }]
            )
        );
        process
            .sender
            .send(RemoteProcessRequest::Input(b"dropped".to_vec()));
        server.reconnect();
        settle(&mut process, cx);
        cx.executor().advance_clock(MAX_RETRY_DELAY);
        assert!(
            server.streams.borrow().is_empty(),
            "a terminal taken over does not attach again by itself"
        );

        process.sender.send(RemoteProcessRequest::Reattach);
        settle(&mut process, cx);
        let frames = server.next_stream().received();
        assert_eq!(attach_frame(&frames[0]).resume_offset, Some(2));
        assert!(
            inputs(&frames).is_empty(),
            "the input before and while attached elsewhere is not sent"
        );
    }

    #[gpui::test]
    async fn terminals_taken_over_are_not_closed(cx: &mut TestAppContext) {
        let server = FakeServer::new([created(31)]);
        let mut process = open(&server, ProcessServerTerminalRequest::default(), cx).process;
        let stream = server.next_stream();
        stream.send(terminal_server_frame::Frame::Closed(
            proto::TerminalClosed {
                reason: CloseReason::TakenOver.into(),
            },
        ));
        settle(&mut process, cx);
        process.sender.send(RemoteProcessRequest::Close);
        drop(process);
        cx.run_until_parked();
        assert!(
            server.closed.borrow().is_empty(),
            "another client owns the process"
        );
    }

    #[gpui::test]
    async fn empty_attachments_give_up(cx: &mut TestAppContext) {
        let server = FakeServer::new([created(31)]);
        let mut process = open(&server, ProcessServerTerminalRequest::default(), cx).process;
        let mut events = Vec::new();
        for _ in 0..MAX_EMPTY_ATTACHMENTS {
            drop(server.next_stream());
            events.extend(settle(&mut process, cx));
        }
        assert_eq!(
            split(events),
            (
                vec![RemoteProcessStatus::Reconnecting],
                vec![RemoteProcessEvent::Detached(LOST.to_string())]
            )
        );
        assert!(server.streams.borrow().is_empty());
    }

    #[gpui::test]
    async fn terminals_found_again_resume_from_a_snapshot(cx: &mut TestAppContext) {
        let server = FakeServer::new([proto::TerminalOpenResponse {
            created: false,
            ..created(31)
        }]);
        let terminal = open(
            &server,
            ProcessServerTerminalRequest {
                terminal_id: Some("a6a4a0b2-5e44-4c1a-9a63-5d4f3d1b7a10".to_string()),
                ..ProcessServerTerminalRequest::default()
            },
            cx,
        );
        assert!(!terminal.created);
        assert_eq!(
            terminal.process.id.as_deref(),
            Some("a6a4a0b2-5e44-4c1a-9a63-5d4f3d1b7a10")
        );
        let frames = server.next_stream().received();
        assert_eq!(attach_frame(&frames[0]).resume_offset, None);
    }

    #[gpui::test]
    async fn terminals_found_exited_are_replaced(cx: &mut TestAppContext) {
        let old_id = "a6a4a0b2-5e44-4c1a-9a63-5d4f3d1b7a10";
        let server = FakeServer::new([
            proto::TerminalOpenResponse {
                created: false,
                exit: Some(proto::TerminalExit {
                    code: Some(0),
                    signal: None,
                }),
                ..created(31)
            },
            created(32),
        ]);
        let terminal = open(
            &server,
            ProcessServerTerminalRequest {
                terminal_id: Some(old_id.to_string()),
                persistent: true,
                ..ProcessServerTerminalRequest::default()
            },
            cx,
        );
        assert!(terminal.created);
        assert_eq!(terminal.process.pid, 32);
        let opened = server.opened.borrow().clone();
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[0].terminal_id, old_id);
        assert_ne!(opened[1].terminal_id, old_id);
        assert!(opened[1].persistent);
        assert_eq!(server.closed.borrow()[0].terminal_id, old_id);
    }
}
