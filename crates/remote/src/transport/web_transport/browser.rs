//! The web client's sessions: the browser's WebTransport opens them, and the page that hosts the
//! client provides their tickets.
//!
//! The browser's objects are not `Send`, and a [`RemoteConnection`] must be: they live in the
//! foreground task of the session, and the connection only keeps plain data and a channel that
//! closes the session. The streams are framed by `remote_codec`, like `serve` and Zed desktop do.
//!
//! `WebTransport` is bound here rather than through web-sys, or the web-transport-wasm crate
//! built on it: web-sys still counts it among its unstable APIs, and enabling those
//! (`--cfg=web_sys_unstable_apis`, for the whole build) changes stable signatures that GPUI's
//! web platform calls, such as `getImageData`. The streams themselves are stable in web-sys.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use collections::HashMap;
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{
        mpsc::{Sender, UnboundedReceiver, UnboundedSender},
        oneshot,
    },
};
use gpui::{App, AsyncApp, FutureExt as _, Global, Task};
use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
use parking_lot::Mutex;
use remote_codec::{
    EnvelopeDecoder, FrameDecoder, MAX_SERVER_FRAME_LEN, StreamType, encode_envelope, encode_frame,
};
use rpc::proto::{self, Envelope};
use util::paths::{PathStyle, RemotePathBuf};
use wasm_bindgen::{JsCast as _, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::JsFuture;
use web_sys::{ReadableStreamDefaultReader, WritableStreamDefaultWriter};

use super::{
    SessionCloseReason, TicketResponse, WebTransportConnectionOptions, certificate_hash_bytes,
};
use crate::{
    RemoteClientDelegate, RemoteConnection, RemoteConnectionOptions, RemotePlatform,
    process_stream::ProcessStream,
    proxy::ProxyLaunchError,
    remote_client::{CommandTemplate, Interactive},
};

/// How long to wait, once a stream fails, for the session to tell why it closed.
const CLOSE_INFO_TIMEOUT: Duration = Duration::from_millis(200);

#[wasm_bindgen]
extern "C" {
    /// A session of the browser's WebTransport.
    type WebTransport;

    #[wasm_bindgen(constructor, catch)]
    fn new(url: &str, options: &Object) -> Result<WebTransport, JsValue>;

    #[wasm_bindgen(method, getter)]
    fn ready(this: &WebTransport) -> Promise;

    /// Resolves to a `WebTransportCloseInfo` when the session closes cleanly, and rejects when
    /// it fails.
    #[wasm_bindgen(method, getter)]
    fn closed(this: &WebTransport) -> Promise;

    #[wasm_bindgen(method, catch, js_name = createBidirectionalStream)]
    fn create_bidirectional_stream(
        this: &WebTransport,
        options: &Object,
    ) -> Result<Promise, JsValue>;

    #[wasm_bindgen(method, catch)]
    fn close(this: &WebTransport, close_info: &Object) -> Result<(), JsValue>;

    type WebTransportBidirectionalStream;

    #[wasm_bindgen(method, getter)]
    fn readable(this: &WebTransportBidirectionalStream) -> web_sys::ReadableStream;

    #[wasm_bindgen(method, getter)]
    fn writable(this: &WebTransportBidirectionalStream) -> web_sys::WritableStream;
}

/// What the page that hosts the web client provides to its sessions. Set as a global before the
/// first connection.
pub struct WebClientPage {
    request_ticket: js_sys::Function,
    session_close_code: Option<js_sys::Function>,
    workspace: Option<String>,
    last_close_reason: Option<SessionCloseReason>,
}

impl Global for WebClientPage {}

impl WebClientPage {
    /// `request_ticket` is the page's `requestTicket()`. It resolves to the JSON body of
    /// `POST /zed/ticket`, and rejects with an `Error` that tells the user why it got none.
    /// The page keeps the access token, so the token never enters the module's memory. A ticket
    /// only opens one session: every connection and reconnection asks for a new one.
    ///
    /// `session_close_code(ticket)` resolves to the code the server closed the session of
    /// `ticket` with, or null. `serve` closes the whole QUIC connection, which browsers only
    /// report as lost: without it, the client takes a takeover by another client for a network
    /// failure, reconnects, and takes the server back.
    pub fn new(
        request_ticket: js_sys::Function,
        session_close_code: Option<js_sys::Function>,
    ) -> Self {
        Self {
            request_ticket,
            session_close_code,
            workspace: None,
            last_close_reason: None,
        }
    }

    /// The workspace directory of the server, as reported with the last ticket.
    pub fn workspace(cx: &App) -> Option<String> {
        cx.try_global::<Self>()
            .and_then(|page| page.workspace.clone())
    }

    /// Why the server closed the last session, when it said so.
    pub fn last_close_reason(cx: &App) -> Option<SessionCloseReason> {
        cx.try_global::<Self>()
            .and_then(|page| page.last_close_reason)
    }

    async fn session_close_code(ticket: &str, cx: &mut AsyncApp) -> Option<u32> {
        let promise = cx.update(|cx| {
            let function = cx.try_global::<Self>()?.session_close_code.as_ref()?;
            match function.call1(&JsValue::UNDEFINED, &JsValue::from_str(ticket)) {
                Ok(value) => Some(Promise::resolve(&value)),
                Err(error) => {
                    log::warn!(
                        "cannot ask why the session closed: {}",
                        js_error_message(&error)
                    );
                    None
                }
            }
        })?;
        let code = JsFuture::from(promise).await.ok()?.as_f64()?;
        u32::try_from(code as i64).ok()
    }

    fn set_last_close_reason(reason: Option<SessionCloseReason>, cx: &mut AsyncApp) {
        cx.update(|cx| {
            if cx.has_global::<Self>() {
                cx.global_mut::<Self>().last_close_reason = reason;
            }
        });
    }

    async fn request_ticket(cx: &mut AsyncApp) -> Result<TicketResponse> {
        let promise = cx.update(|cx| {
            let page = cx
                .try_global::<Self>()
                .context("the web client page did not provide its tickets")?;
            let value = page
                .request_ticket
                .call0(&JsValue::UNDEFINED)
                .map_err(|error| TicketRefused(js_error_message(&error)))?;
            anyhow::Ok(Promise::resolve(&value))
        })?;
        let ticket = JsFuture::from(promise)
            .await
            .map_err(|error| TicketRefused(js_error_message(&error)))?;
        let json = js_sys::JSON::stringify(&ticket)
            .map_err(|error| anyhow!("unreadable session ticket: {}", js_error_message(&error)))?;
        let ticket = serde_json::from_str::<TicketResponse>(&String::from(json))
            .context("parsing the session ticket")?;
        cx.update(|cx| {
            if cx.has_global::<Self>() {
                cx.global_mut::<Self>().workspace = Some(ticket.workspace.clone());
            }
        });
        Ok(ticket)
    }
}

/// The page could not get a session ticket. The message is the page's, written for the user.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TicketRefused(pub String);

pub(crate) struct WebTransportRemoteConnection {
    options: WebTransportConnectionOptions,
    platform: RemotePlatform,
    shell: String,
    /// The ticket requested along with the platform, for the first session, which the client
    /// opens right after connecting: a ticket expires after a minute.
    first_ticket: Mutex<Option<String>>,
    killed: AtomicBool,
    close_session: Mutex<Option<oneshot::Sender<()>>>,
    /// Asks the session in progress for the stream of a terminal: the browser's objects of a
    /// session stay with the task that runs it.
    process_streams: Mutex<Option<UnboundedSender<ProcessStreamRequest>>>,
}

/// Where the session sends the stream of a terminal that it opened.
type ProcessStreamRequest = oneshot::Sender<Result<ProcessStream>>;

impl WebTransportRemoteConnection {
    pub(crate) async fn new(
        options: WebTransportConnectionOptions,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        delegate.set_status(Some("Requesting a session ticket"), cx);
        let ticket = WebClientPage::request_ticket(cx).await?;
        Ok(Self {
            options,
            platform: ticket.platform()?,
            shell: ticket.shell,
            first_ticket: Mutex::new(Some(ticket.ticket)),
            killed: AtomicBool::new(false),
            close_session: Mutex::default(),
            process_streams: Mutex::default(),
        })
    }
}

#[async_trait(?Send)]
impl RemoteConnection for WebTransportRemoteConnection {
    fn start_proxy(
        &self,
        unique_identifier: String,
        reconnect: bool,
        incoming_tx: UnboundedSender<Envelope>,
        outgoing_rx: UnboundedReceiver<Envelope>,
        connection_activity_tx: Sender<()>,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Task<Result<i32>> {
        delegate.set_status(Some("Opening a WebTransport session"), cx);
        let options = self.options.clone();
        let first_ticket = self.first_ticket.lock().take();
        let identifier = super::session_identifier(&unique_identifier);
        let (close_tx, close_rx) = oneshot::channel();
        *self.close_session.lock() = Some(close_tx);
        let (process_streams_tx, process_streams_rx) = futures::channel::mpsc::unbounded();
        *self.process_streams.lock() = Some(process_streams_tx);
        cx.spawn(async move |cx| {
            let ticket = match first_ticket {
                Some(ticket) => ticket,
                None => WebClientPage::request_ticket(cx).await?.ticket,
            };
            let session = open_session(&options, &ticket, &identifier, reconnect).await?;
            run_session(
                &session,
                &ticket,
                incoming_tx,
                outgoing_rx,
                connection_activity_tx,
                close_rx,
                process_streams_rx,
                cx,
            )
            .await
        })
    }

    fn open_process_stream(&self, cx: &App) -> Task<Result<ProcessStream>> {
        let Some(process_streams) = self.process_streams.lock().clone() else {
            return Task::ready(Err(anyhow!("the WebTransport session is not open")));
        };
        let (stream_tx, stream_rx) = oneshot::channel();
        if process_streams.unbounded_send(stream_tx).is_err() {
            return Task::ready(Err(anyhow!("the WebTransport session ended")));
        }
        cx.spawn(async move |_| {
            stream_rx
                .await
                .map_err(|_| anyhow!("the WebTransport session ended"))?
        })
    }

    fn upload_directory(
        &self,
        _src_path: PathBuf,
        _dest_path: RemotePathBuf,
        _cx: &App,
    ) -> Task<Result<()>> {
        Task::ready(Err(anyhow!(
            "uploading directories is not supported over WebTransport yet"
        )))
    }

    async fn kill(&self) -> Result<()> {
        self.killed.store(true, Ordering::SeqCst);
        if let Some(close_session) = self.close_session.lock().take() {
            close_session.send(()).ok();
        }
        Ok(())
    }

    fn has_been_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }

    fn build_command(
        &self,
        _program: Option<String>,
        _args: &[String],
        _env: &HashMap<String, String>,
        _working_dir: Option<String>,
        _port_forward: Option<(u16, String, u16)>,
        _interactive: Interactive,
    ) -> Result<CommandTemplate> {
        Err(anyhow!(
            "running commands is not supported over WebTransport yet: terminals, tasks and \
             debuggers need the process server"
        ))
    }

    fn build_forward_ports_command(
        &self,
        _forwards: Vec<(u16, String, u16)>,
    ) -> Result<CommandTemplate> {
        Err(anyhow!(
            "port forwarding is not supported over WebTransport, use the port preview instead"
        ))
    }

    fn connection_options(&self) -> RemoteConnectionOptions {
        RemoteConnectionOptions::WebTransport(self.options.clone())
    }

    fn path_style(&self) -> PathStyle {
        PathStyle::Unix
    }

    fn remote_platform(&self) -> RemotePlatform {
        self.platform
    }

    fn remote_os_version(&self) -> Option<String> {
        None
    }

    fn shell(&self) -> String {
        self.shell.clone()
    }

    fn default_system_shell(&self) -> String {
        String::from("/bin/sh")
    }

    fn has_wsl_interop(&self) -> bool {
        false
    }
}

/// A browser session, closed when its task drops it: the browser would otherwise keep it open
/// until the garbage collector finds it.
struct OpenSession(WebTransport);

impl Drop for OpenSession {
    fn drop(&mut self) {
        let result = close_info(0, "client closed").and_then(|info| {
            self.0
                .close(&info)
                .map_err(|error| anyhow!(js_error_message(&error)))
        });
        if let Err(error) = result {
            log::debug!("closing a WebTransport session: {error:#}");
        }
    }
}

async fn open_session(
    options: &WebTransportConnectionOptions,
    ticket: &str,
    identifier: &str,
    reconnect: bool,
) -> Result<OpenSession> {
    let url = options.session_url(&[
        ("ticket", ticket),
        ("session", identifier),
        ("reconnect", if reconnect { "1" } else { "0" }),
    ]);
    let transport_options = Object::new();
    if let Some(hash) = &options.certificate_hash {
        // The development server's certificate is self-signed: the browser accepts it only by
        // its hash, as the pre-test of the page does.
        let hash_entry = Object::new();
        set(&hash_entry, "algorithm", &JsValue::from_str("sha-256"))?;
        let digest = Uint8Array::from(certificate_hash_bytes(hash)?.as_slice());
        set(&hash_entry, "value", &digest)?;
        set(
            &transport_options,
            "serverCertificateHashes",
            &Array::of1(&hash_entry),
        )?;
    }
    let refused = |error: JsValue| {
        anyhow!(
            "the server refused the WebTransport session to {}: {}",
            options.display_name(),
            js_error_message(&error)
        )
    };
    let transport = WebTransport::new(&url, &transport_options).map_err(refused)?;
    // A failure shows through `ready`, and `closed` would also be reported as an unhandled
    // rejection. A `JsFuture` handles it even once dropped: it keeps its callbacks until the
    // promise settles.
    drop(JsFuture::from(transport.closed()));
    let session = OpenSession(transport);
    JsFuture::from(session.0.ready()).await.map_err(refused)?;
    Ok(session)
}

/// Relays the control stream until the session ends. Returns the exit status of the server's
/// proxy when the server reports it, like the other transports.
async fn run_session(
    session: &OpenSession,
    ticket: &str,
    incoming_tx: UnboundedSender<Envelope>,
    mut outgoing_rx: UnboundedReceiver<Envelope>,
    mut connection_activity_tx: Sender<()>,
    close_rx: oneshot::Receiver<()>,
    mut process_streams: UnboundedReceiver<ProcessStreamRequest>,
    cx: &mut AsyncApp,
) -> Result<i32> {
    let executor = cx.background_executor().clone();
    let transport = &session.0;
    // `sendOrder` gives the control stream the priority it has on the server. Browsers without
    // it ignore the member. There is no `sendGroup` either: every stream of the session shares
    // the default group, where the order holds across all of them.
    let stream_options = Object::new();
    set(
        &stream_options,
        "sendOrder",
        &JsValue::from(StreamType::Control.send_priority()),
    )?;
    let opening =
        |error: JsValue| anyhow!("opening the control stream: {}", js_error_message(&error));
    let stream = JsFuture::from(
        transport
            .create_bidirectional_stream(&stream_options)
            .map_err(opening)?,
    )
    .await
    .map_err(opening)?
    .unchecked_into::<WebTransportBidirectionalStream>();
    let writer = stream.writable().get_writer().map_err(opening)?;
    let reader = stream
        .readable()
        .get_reader()
        .unchecked_into::<ReadableStreamDefaultReader>();
    write_chunk(&writer, &[StreamType::Control.to_byte()])
        .await
        .context("opening the control stream")?;

    let write = async {
        let mut buffer = Vec::new();
        while let Some(envelope) = outgoing_rx.next().await {
            buffer.clear();
            encode_envelope(&envelope, &mut buffer)?;
            write_chunk(&writer, &buffer).await?;
        }
        if let Err(error) = JsFuture::from(writer.close()).await {
            log::debug!("finishing the control stream: {}", js_error_message(&error));
        }
        anyhow::Ok(())
    };
    let read = async {
        let mut decoder = EnvelopeDecoder::new();
        while let Some(chunk) = read_chunk(&reader).await? {
            connection_activity_tx.try_send(()).ok();
            decoder.push(&chunk);
            while let Some(envelope) = decoder.next_envelope()? {
                incoming_tx.unbounded_send(envelope).ok();
            }
        }
        decoder.finish()
    };
    let closed = JsFuture::from(transport.closed());
    // Each terminal's stream is relayed by a task of its own, on the main thread, where the
    // browser's objects live; it ends with its stream, or with the session.
    let spawner = cx.clone();
    let processes = async {
        while let Some(reply) = process_streams.next().await {
            // Another reference to the same browser object.
            let transport = AsRef::<JsValue>::as_ref(transport)
                .clone()
                .unchecked_into::<WebTransport>();
            spawner
                .spawn(async move |_| match open_process_stream(&transport).await {
                    Ok((writer, reader)) => {
                        let (stream, io) = connect_process_stream(writer, reader);
                        if reply.send(Ok(stream)).is_ok() {
                            io.await;
                        }
                    }
                    Err(error) => {
                        reply.send(Err(error)).ok();
                    }
                })
                .detach();
        }
        futures::future::pending::<()>().await
    };

    let outcome = futures::select_biased! {
        // The connection asked to close, or is gone.
        _ = close_rx.fuse() => return Err(anyhow!("the client closed the session")),
        closed = closed.fuse() => Err(closed),
        result = read.fuse() => Ok(result.context("reading from the control stream")),
        result = write.fuse() => Ok(result.context("writing to the control stream")),
        () = processes.fuse() => Ok(Ok(())),
    };
    let (closed, result) = match outcome {
        Err(closed) => (closed, Err(anyhow!("the WebTransport session closed"))),
        Ok(result) => {
            // A stream fails along with its session, whose close info follows shortly.
            let closed = JsFuture::from(transport.closed())
                .with_timeout(CLOSE_INFO_TIMEOUT, &executor)
                .await
                .unwrap_or_else(|_| Err(JsValue::from_str("the session is still open")));
            (closed, result)
        }
    };
    let close_code = match close_code(&closed) {
        Some(code) => Some(code),
        // `serve` closes the whole QUIC connection rather than the session, which browsers
        // report as a lost connection: the server tells why on request.
        None if closed.is_err() => WebClientPage::session_close_code(ticket, cx).await,
        None => None,
    };
    let close_reason = close_code.and_then(SessionCloseReason::from_u32);
    WebClientPage::set_last_close_reason(close_reason, cx);
    match close_reason {
        Some(SessionCloseReason::ProxyExited(status)) => Ok(status),
        Some(SessionCloseReason::TakenOver) => {
            Ok(ProxyLaunchError::SessionTakenOver.to_exit_code())
        }
        Some(reason) => Err(anyhow!("the web server closed the session: {reason:?}")),
        None => match closed {
            Err(error) => result
                .and(Err(anyhow!("the WebTransport session ended")))
                .context(js_error_message(&error)),
            Ok(_) => result.map(|()| 0),
        },
    }
}

/// Opens the stream of one terminal on a session, with the priority the server gives it.
async fn open_process_stream(
    transport: &WebTransport,
) -> Result<(WritableStreamDefaultWriter, ReadableStreamDefaultReader)> {
    let stream_options = Object::new();
    set(
        &stream_options,
        "sendOrder",
        &JsValue::from(StreamType::Process.send_priority()),
    )?;
    let opening =
        |error: JsValue| anyhow!("opening a process stream: {}", js_error_message(&error));
    let stream = JsFuture::from(
        transport
            .create_bidirectional_stream(&stream_options)
            .map_err(opening)?,
    )
    .await
    .map_err(opening)?
    .unchecked_into::<WebTransportBidirectionalStream>();
    let writer = stream.writable().get_writer().map_err(opening)?;
    let reader = stream
        .readable()
        .get_reader()
        .unchecked_into::<ReadableStreamDefaultReader>();
    write_chunk(&writer, &[StreamType::Process.to_byte()])
        .await
        .context("opening a process stream")?;
    Ok((writer, reader))
}

/// The frames of a terminal's stream, as channels, and the future that relays them, which ends
/// when the server finishes the stream or either direction fails. Dropping the outgoing sender
/// finishes the client's direction.
fn connect_process_stream(
    writer: WritableStreamDefaultWriter,
    reader: ReadableStreamDefaultReader,
) -> (ProcessStream, impl std::future::Future<Output = ()>) {
    let (incoming_tx, incoming_rx) = futures::channel::mpsc::unbounded();
    let (outgoing_tx, mut outgoing_rx) =
        futures::channel::mpsc::unbounded::<proto::TerminalClientFrame>();
    let io = async move {
        let read = async {
            let mut decoder = FrameDecoder::new(MAX_SERVER_FRAME_LEN);
            let result = async {
                while let Some(chunk) = read_chunk(&reader).await? {
                    decoder.push(&chunk);
                    while let Some(frame) = decoder.next_frame::<proto::TerminalServerFrame>()? {
                        incoming_tx.unbounded_send(Ok(frame)).ok();
                    }
                }
                decoder.finish()
            }
            .await
            .context("reading a process stream");
            if let Err(error) = result {
                incoming_tx.unbounded_send(Err(error)).ok();
            }
        };
        let write = async {
            let mut buffer = Vec::new();
            let result = async {
                while let Some(frame) = outgoing_rx.next().await {
                    buffer.clear();
                    encode_frame(&frame, &mut buffer)?;
                    write_chunk(&writer, &buffer).await?;
                }
                JsFuture::from(writer.close())
                    .await
                    .map_err(|error| anyhow!(js_error_message(&error)))?;
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                log::debug!("writing to a process stream: {error:#}");
            }
        };
        futures::select_biased! {
            () = read.fuse() => {}
            () = write.fuse() => {}
        }
    };
    (
        ProcessStream {
            incoming: incoming_rx,
            outgoing: outgoing_tx,
        },
        io,
    )
}

/// The session close code, when the session closed cleanly with one.
fn close_code(closed: &Result<JsValue, JsValue>) -> Option<u32> {
    let info = closed.as_ref().ok()?;
    let code = Reflect::get(info, &JsValue::from_str("closeCode"))
        .ok()?
        .as_f64()?;
    u32::try_from(code as i64).ok()
}

async fn write_chunk(writer: &WritableStreamDefaultWriter, bytes: &[u8]) -> Result<()> {
    JsFuture::from(writer.write_with_chunk(&Uint8Array::from(bytes)))
        .await
        .map_err(|error| anyhow!(js_error_message(&error)))?;
    Ok(())
}

/// The next chunk of a stream, or `None` once the server finished it.
async fn read_chunk(reader: &ReadableStreamDefaultReader) -> Result<Option<Vec<u8>>> {
    let result = JsFuture::from(reader.read())
        .await
        .map_err(|error| anyhow!(js_error_message(&error)))?;
    let done = Reflect::get(&result, &JsValue::from_str("done"))
        .ok()
        .and_then(|done| done.as_bool())
        .unwrap_or(false);
    if done {
        return Ok(None);
    }
    let chunk = Reflect::get(&result, &JsValue::from_str("value"))
        .map_err(|error| anyhow!(js_error_message(&error)))?
        .dyn_into::<Uint8Array>()
        .map_err(|value| anyhow!("unexpected chunk {value:?}"))?;
    Ok(Some(chunk.to_vec()))
}

fn close_info(code: u32, reason: &str) -> Result<Object> {
    let info = Object::new();
    set(&info, "closeCode", &JsValue::from(code))?;
    set(&info, "reason", &JsValue::from_str(reason))?;
    Ok(info)
}

fn set(object: &Object, key: &str, value: &JsValue) -> Result<()> {
    Reflect::set(object, &JsValue::from_str(key), value)
        .map_err(|error| anyhow!("setting {key}: {}", js_error_message(&error)))?;
    Ok(())
}

fn js_error_message(value: &JsValue) -> String {
    Reflect::get(value, &JsValue::from_str("message"))
        .ok()
        .and_then(|message| message.as_string())
        .filter(|message| !message.is_empty())
        .or_else(|| value.as_string())
        .unwrap_or_else(|| format!("{value:?}"))
}
