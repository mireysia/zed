//! Connection to a `zed-web-server serve` endpoint over WebTransport (HTTP/3 over QUIC).
//!
//! The client first exchanges its access token for a short-lived, single-use ticket with
//! `POST /zed/ticket`, then opens a WebTransport session on `/zed/session`. Its first
//! bidirectional stream, the control stream, carries the regular remote protocol (`u32`
//! little-endian length followed by a protobuf `Envelope`), unchanged from the SSH, WSL and
//! Docker transports. Each terminal then gets a stream of its own, see
//! [`crate::process_stream`].
//!
//! The server only answers requests carrying an allowed `Origin`, and a ticket only opens a
//! session from the origin it was issued to. Zed presents the origin of the server's own web
//! client, as that client would in a browser.
//!
//! In the web client, the browser opens the session with its own WebTransport, and the page
//! requests the tickets: see the `browser` module.

#[cfg(target_family = "wasm")]
mod browser;

#[cfg(not(target_family = "wasm"))]
use std::{
    collections::HashMap as StdHashMap,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};
use std::{fmt, time::Duration};

use anyhow::{Context as _, Result, anyhow};
#[cfg(not(target_family = "wasm"))]
use askpass::IKnowWhatIAmDoingAndIHaveReadTheDocs;
#[cfg(not(target_family = "wasm"))]
use async_trait::async_trait;
#[cfg(not(target_family = "wasm"))]
use collections::HashMap;
#[cfg(not(target_family = "wasm"))]
use futures::{
    AsyncReadExt as _, FutureExt as _, StreamExt as _,
    channel::{
        mpsc::{Sender, UnboundedReceiver, UnboundedSender},
        oneshot,
    },
};
#[cfg(not(target_family = "wasm"))]
use gpui::{App, AsyncApp, Task};
#[cfg(not(target_family = "wasm"))]
use gpui_tokio::Tokio;
#[cfg(not(target_family = "wasm"))]
use http_client::{AsyncBody, HttpClient, Method, Request, StatusCode};
#[cfg(not(target_family = "wasm"))]
use parking_lot::Mutex;
#[cfg(not(target_family = "wasm"))]
use rpc::proto::Envelope;
#[cfg(not(target_family = "wasm"))]
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use url::Url;
#[cfg(not(target_family = "wasm"))]
use util::paths::{PathStyle, RemotePathBuf};
#[cfg(not(target_family = "wasm"))]
use wtransport::{
    ClientConfig, Endpoint, VarInt, endpoint::ConnectOptions, error::ConnectionError,
    tls::Sha256Digest,
};

use crate::{RemoteArch, RemoteOs, RemotePlatform};
#[cfg(not(target_family = "wasm"))]
use crate::{
    RemoteClientDelegate, RemoteConnection, RemoteConnectionOptions,
    process_stream::{self, ProcessStream, StreamType, write_stream_type},
    protocol::{MESSAGE_LEN_SIZE, MessageLen},
    proxy::ProxyLaunchError,
    remote_client::{CommandTemplate, Interactive},
};
#[cfg(target_family = "wasm")]
pub(crate) use browser::WebTransportRemoteConnection;
#[cfg(target_family = "wasm")]
pub use browser::{TicketRefused, WebClientPage};

pub const TICKET_PATH: &str = "/zed/ticket";
pub const SESSION_PATH: &str = "/zed/session";
/// Environment variable read by Zed for the access token of a web server, before prompting.
pub const TOKEN_ENV_VAR: &str = "ZED_WEB_TOKEN";
/// Upper bound on the size of a single `Envelope`, checked before allocating its buffer
/// because the length prefix is read from the network.
pub use remote_codec::MAX_ENVELOPE_LEN;
pub const TICKET_LIFETIME: Duration = Duration::from_secs(60);

/// The identifier that a client gives its sessions: its own, plus a nonce drawn once per process,
/// or per page in a browser. Two clients can share an identifier, such as two Zed whose
/// workspaces have the same number, or two tabs of a browser profile; the server tells them apart
/// by the nonce, and never lets one resume the session of the other. A client keeps it when it
/// reconnects, even through a new connection.
fn session_identifier(identifier: &str) -> String {
    static NONCE: std::sync::LazyLock<u32> = std::sync::LazyLock::new(random_nonce);
    format!("{identifier}-{:08x}", *NONCE)
}

/// Not a secret, only distinct from one process to the next: the keys of a `RandomState` are
/// random for each process.
#[cfg(not(target_family = "wasm"))]
fn random_nonce() -> u32 {
    use std::hash::BuildHasher as _;
    std::collections::hash_map::RandomState::new().hash_one(std::process::id()) as u32
}

/// Not a secret, only distinct from one page to the next.
#[cfg(target_family = "wasm")]
fn random_nonce() -> u32 {
    (js_sys::Math::random() * f64::from(u32::MAX)) as u32
}

#[cfg(not(target_family = "wasm"))]
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(2);
#[cfg(not(target_family = "wasm"))]
const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

const CLOSE_CODE_PROXY_EXITED: u32 = 0x5a_0000;
const CLOSE_CODE_TAKEN_OVER: u32 = 0x5a_1000;
const CLOSE_CODE_SERVER_SHUTDOWN: u32 = 0x5a_2000;
const CLOSE_CODE_PROTOCOL_ERROR: u32 = 0x5a_3000;

const STREAM_CODE_UNKNOWN_TYPE: u32 = 0x5a_01;
const STREAM_CODE_UNEXPECTED_CONTROL: u32 = 0x5a_02;
const STREAM_CODE_TOO_MANY_STREAMS: u32 = 0x5a_03;
const STREAM_CODE_PROCESS_SERVER_UNAVAILABLE: u32 = 0x5a_04;

/// Why the server closed a session, carried in the QUIC application close code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionCloseReason {
    /// The `proxy` process serving the session exited with this status.
    ProxyExited(i32),
    /// Another session took over the workspace.
    TakenOver,
    ServerShutdown,
    ProtocolError,
}

impl SessionCloseReason {
    pub fn to_u32(self) -> u32 {
        match self {
            // Exit statuses are reported modulo 256 by every shell, keep the same convention.
            Self::ProxyExited(status) => CLOSE_CODE_PROXY_EXITED | (status as u32 & 0xff),
            Self::TakenOver => CLOSE_CODE_TAKEN_OVER,
            Self::ServerShutdown => CLOSE_CODE_SERVER_SHUTDOWN,
            Self::ProtocolError => CLOSE_CODE_PROTOCOL_ERROR,
        }
    }

    pub fn from_u32(code: u32) -> Option<Self> {
        match code {
            CLOSE_CODE_TAKEN_OVER => Some(Self::TakenOver),
            CLOSE_CODE_SERVER_SHUTDOWN => Some(Self::ServerShutdown),
            CLOSE_CODE_PROTOCOL_ERROR => Some(Self::ProtocolError),
            code if code & !0xff == CLOSE_CODE_PROXY_EXITED => {
                Some(Self::ProxyExited((code & 0xff) as i32))
            }
            _ => None,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn to_code(self) -> VarInt {
        VarInt::from_u32(self.to_u32())
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn from_code(code: VarInt) -> Option<Self> {
        Self::from_u32(u32::try_from(code.into_inner()).ok()?)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn from_connection_error(error: &ConnectionError) -> Option<Self> {
        match error {
            ConnectionError::ApplicationClosed(close) => Self::from_code(close.code()),
            _ => None,
        }
    }
}

/// Why the server reset a stream, carried in its error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamResetReason {
    /// The stream started with an unknown type byte, or none.
    UnknownType,
    /// A control stream after the first stream of the session.
    UnexpectedControl,
    /// The session already has as many process streams as the server allows.
    TooManyStreams,
    /// The project server of the session does not accept process streams.
    ProcessServerUnavailable,
}

impl StreamResetReason {
    pub fn to_u32(self) -> u32 {
        match self {
            Self::UnknownType => STREAM_CODE_UNKNOWN_TYPE,
            Self::UnexpectedControl => STREAM_CODE_UNEXPECTED_CONTROL,
            Self::TooManyStreams => STREAM_CODE_TOO_MANY_STREAMS,
            Self::ProcessServerUnavailable => STREAM_CODE_PROCESS_SERVER_UNAVAILABLE,
        }
    }

    pub fn from_u32(code: u32) -> Option<Self> {
        match code {
            STREAM_CODE_UNKNOWN_TYPE => Some(Self::UnknownType),
            STREAM_CODE_UNEXPECTED_CONTROL => Some(Self::UnexpectedControl),
            STREAM_CODE_TOO_MANY_STREAMS => Some(Self::TooManyStreams),
            STREAM_CODE_PROCESS_SERVER_UNAVAILABLE => Some(Self::ProcessServerUnavailable),
            _ => None,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn to_code(self) -> VarInt {
        VarInt::from_u32(self.to_u32())
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn from_code(code: VarInt) -> Option<Self> {
        Self::from_u32(u32::try_from(code.into_inner()).ok()?)
    }
}

/// Response body of `POST /zed/ticket`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TicketResponse {
    pub ticket: String,
    pub expires_in_seconds: u64,
    /// The workspace directory the server was started with.
    pub workspace: String,
    /// `uname -s` style operating system name of the server, e.g. `Linux`.
    pub os: String,
    /// `uname -m` style architecture of the server, e.g. `aarch64`.
    pub arch: String,
    pub shell: String,
}

impl TicketResponse {
    /// The platform of the server, as the ticket reports it.
    pub fn platform(&self) -> Result<RemotePlatform> {
        Ok(RemotePlatform {
            os: match self.os.as_str() {
                "Linux" | "linux" => RemoteOs::Linux,
                "Darwin" | "macos" => RemoteOs::MacOs,
                os => anyhow::bail!("unsupported web server operating system {os:?}"),
            },
            arch: match self.arch.as_str() {
                "x86_64" => RemoteArch::X86_64,
                "aarch64" | "arm64" => RemoteArch::Aarch64,
                arch => anyhow::bail!("unsupported web server architecture {arch:?}"),
            },
        })
    }
}

#[derive(
    Debug,
    Default,
    Clone,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
pub struct WebTransportConnectionOptions {
    /// Base URL of the server, e.g. `https://localhost:4433`.
    pub url: String,
    /// SHA-256 of the server's self-signed development certificate, in hex (colons allowed).
    ///
    /// When set, the certificate is pinned instead of being validated against the system
    /// roots, and the ticket is requested over plain HTTP: `zed-web-server serve
    /// --self-signed` serves its TCP routes without TLS.
    pub certificate_hash: Option<String>,
}

impl WebTransportConnectionOptions {
    pub fn new(url: &str, certificate_hash: Option<String>) -> Result<Self> {
        let parsed = Url::parse(url).with_context(|| format!("invalid web server url {url:?}"))?;
        anyhow::ensure!(
            parsed.scheme() == "https",
            "web server url must use https: {url}"
        );
        anyhow::ensure!(
            parsed.host_str().is_some(),
            "web server url has no host: {url}"
        );
        if let Some(hash) = &certificate_hash {
            certificate_hash_bytes(hash)?;
        }
        let port = parsed
            .port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        let host = parsed.host_str().unwrap_or_default();
        Ok(Self {
            url: format!("https://{host}{port}"),
            certificate_hash,
        })
    }

    /// `host:port` as shown to the user.
    pub fn display_name(&self) -> String {
        self.url
            .strip_prefix("https://")
            .unwrap_or(&self.url)
            .to_string()
    }

    pub fn host(&self) -> String {
        Url::parse(&self.url)
            .ok()
            .and_then(|url| url.host_str().map(ToString::to_string))
            .unwrap_or_else(|| self.display_name())
    }

    /// Base URL of the server's HTTP routes. `serve --self-signed` serves them over plain HTTP,
    /// on the port of the WebTransport endpoint.
    fn http_url(&self) -> String {
        if self.certificate_hash.is_none() {
            return self.url.clone();
        }
        match Url::parse(&self.url) {
            Ok(url) => format!(
                "http://{}:{}",
                url.host_str().unwrap_or_default(),
                url.port_or_known_default().unwrap_or(443)
            ),
            Err(_) => self.url.replacen("https://", "http://", 1),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn ticket_url(&self) -> String {
        format!("{}{TICKET_PATH}", self.http_url())
    }

    /// The origin of the server's own web client, which Zed presents to the server.
    pub fn origin(&self) -> String {
        let http_url = self.http_url();
        Url::parse(&http_url)
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or(http_url)
    }

    fn session_url(&self, query: &[(&str, &str)]) -> String {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(query)
            .finish();
        format!("{}{SESSION_PATH}?{query}", self.url)
    }
}

impl fmt::Display for WebTransportConnectionOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_name())
    }
}

/// Parses a SHA-256 digest written in hex, with or without `:` separators.
pub fn certificate_hash_bytes(hash: &str) -> Result<[u8; 32]> {
    let hex_digits = hash
        .chars()
        .filter(|character| *character != ':' && !character.is_whitespace())
        .collect::<String>();
    let bytes = hex::decode(&hex_digits)
        .with_context(|| format!("certificate hash is not hexadecimal: {hash:?}"))?;
    bytes
        .try_into()
        .map_err(|_| anyhow!("certificate hash must be 32 bytes long: {hash:?}"))
}

/// Parses a SHA-256 digest written in hex, with or without `:` separators.
#[cfg(not(target_family = "wasm"))]
pub fn parse_certificate_hash(hash: &str) -> Result<Sha256Digest> {
    Ok(Sha256Digest::new(certificate_hash_bytes(hash)?))
}

#[cfg(not(target_family = "wasm"))]
/// Exchanges an access token for a session ticket, which only opens a session from `origin`.
pub async fn request_ticket(
    http_client: &dyn HttpClient,
    options: &WebTransportConnectionOptions,
    token: &str,
    origin: Option<&str>,
) -> Result<TicketResponse> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(options.ticket_url())
        .header("Authorization", format!("Bearer {token}"));
    if let Some(origin) = origin {
        request = request.header("Origin", origin);
    }
    let request = request.body(AsyncBody::empty())?;
    let mut response = http_client
        .send(request)
        .await
        .with_context(|| format!("requesting a session ticket from {}", options.ticket_url()))?;
    let mut body = String::new();
    response
        .body_mut()
        .read_to_string(&mut body)
        .await
        .context("reading the session ticket")?;
    match response.status() {
        StatusCode::OK => serde_json::from_str(&body).context("parsing the session ticket"),
        StatusCode::UNAUTHORIZED => Err(anyhow!(InvalidToken)),
        StatusCode::FORBIDDEN => Err(anyhow!(OriginNotAllowed {
            origin: origin.map(ToString::to_string),
        })),
        StatusCode::TOO_MANY_REQUESTS => Err(anyhow!(
            "too many ticket requests to {}, try again in a few seconds",
            options.display_name()
        )),
        status => Err(anyhow!(
            "unexpected response {status} to the ticket request: {}",
            body.trim()
        )),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the web server rejected the access token")]
pub struct InvalidToken;

#[derive(Debug, thiserror::Error)]
#[error(
    "the web server does not allow the origin {}: add it to the server's allowed origins",
    origin.as_deref().unwrap_or("(none)")
)]
pub struct OriginNotAllowed {
    pub origin: Option<String>,
}

#[cfg(not(target_family = "wasm"))]
/// Opens a project session and its control stream. Must run on a Tokio runtime.
pub async fn open_session(
    options: &WebTransportConnectionOptions,
    origin: Option<&str>,
    ticket: &str,
    identifier: &str,
    reconnect: bool,
) -> Result<(
    wtransport::Connection,
    wtransport::SendStream,
    wtransport::RecvStream,
)> {
    let (connection, mut send, recv) = open_session_with_query(
        options,
        origin,
        &[
            ("ticket", ticket),
            ("session", identifier),
            ("reconnect", if reconnect { "1" } else { "0" }),
        ],
    )
    .await?;
    write_stream_type(&mut send, StreamType::Control)
        .await
        .context("opening the control stream")?;
    Ok((connection, send, recv))
}

#[cfg(not(target_family = "wasm"))]
/// Opens the stream of one terminal on a project session.
pub async fn open_process_stream(
    connection: &wtransport::Connection,
) -> Result<(wtransport::SendStream, wtransport::RecvStream)> {
    let (mut send, recv) = connection
        .open_bi()
        .await
        .context("opening a process stream")?
        .await
        .context("opening a process stream")?;
    write_stream_type(&mut send, StreamType::Process)
        .await
        .context("opening a process stream")?;
    Ok((send, recv))
}

#[cfg(not(target_family = "wasm"))]
/// Opens a session with the given query parameters and its first bidirectional stream, without
/// writing its type. Must run on a Tokio runtime.
pub async fn open_session_with_query(
    options: &WebTransportConnectionOptions,
    origin: Option<&str>,
    query: &[(&str, &str)],
) -> Result<(
    wtransport::Connection,
    wtransport::SendStream,
    wtransport::RecvStream,
)> {
    // The default dual-stack socket needs IPv6, which containers often disable.
    let endpoint = match Endpoint::client(client_config(options, None)?) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            log::debug!("dual-stack QUIC socket unavailable ({error}), using IPv4");
            let ipv4_any = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));
            Endpoint::client(client_config(options, Some(ipv4_any))?)
                .context("creating the QUIC endpoint")?
        }
    };
    let mut connect_options = ConnectOptions::builder(options.session_url(query));
    if let Some(origin) = origin {
        // HTTP/3 field names are lowercase, and the server looks this one up as such.
        connect_options = connect_options.add_header("origin", origin);
    }
    let connection = endpoint
        .connect(connect_options.build())
        .await
        .with_context(|| format!("opening a WebTransport session to {}", options.url))?;
    let (send, recv) = connection
        .open_bi()
        .await
        .context("opening the control stream")?
        .await
        .context("opening the control stream")?;
    Ok((connection, send, recv))
}

#[cfg(not(target_family = "wasm"))]
fn client_config(
    options: &WebTransportConnectionOptions,
    bind_address: Option<SocketAddr>,
) -> Result<ClientConfig> {
    let builder = ClientConfig::builder();
    let builder = match bind_address {
        Some(address) => builder.with_bind_address(address),
        None => builder.with_bind_default(),
    };
    let builder = match &options.certificate_hash {
        Some(hash) => builder.with_server_certificate_hashes([parse_certificate_hash(hash)?]),
        None => builder.with_native_certs(),
    };
    Ok(builder
        .keep_alive_interval(Some(KEEP_ALIVE_INTERVAL))
        .max_idle_timeout(Some(MAX_IDLE_TIMEOUT))
        .map_err(|error| anyhow!("{error:?}"))?
        .build())
}

#[cfg(not(target_family = "wasm"))]
/// Reads one length-prefixed `Envelope`, refusing lengths above [`MAX_ENVELOPE_LEN`].
///
/// Returns `None` when the stream ends cleanly between two messages.
pub async fn read_envelope<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
    buffer: &mut Vec<u8>,
) -> Result<Option<Envelope>> {
    let Some(len) = read_frame_len(stream).await? else {
        return Ok(None);
    };
    buffer.resize(len as usize, 0);
    stream.read_exact(buffer).await?;
    Ok(Some(Envelope::decode_from_slice(buffer.as_slice())?))
}

#[cfg(not(target_family = "wasm"))]
/// Reads the length prefix of a frame, refusing lengths above [`MAX_ENVELOPE_LEN`].
///
/// Returns `None` when the stream ends cleanly before the prefix.
pub async fn read_frame_len<R: tokio::io::AsyncRead + Unpin>(
    stream: &mut R,
) -> Result<Option<MessageLen>> {
    let mut len_bytes = [0; MESSAGE_LEN_SIZE];
    let mut read = 0;
    while read < MESSAGE_LEN_SIZE {
        let count = stream.read(&mut len_bytes[read..]).await?;
        if count == 0 {
            anyhow::ensure!(read == 0, "stream ended inside a message length");
            return Ok(None);
        }
        read += count;
    }
    let len = MessageLen::from_le_bytes(len_bytes);
    anyhow::ensure!(
        len as usize <= MAX_ENVELOPE_LEN,
        "message of {len} bytes exceeds the {MAX_ENVELOPE_LEN} bytes limit"
    );
    Ok(Some(len))
}

#[cfg(not(target_family = "wasm"))]
pub async fn write_envelope<W: tokio::io::AsyncWrite + Unpin>(
    stream: &mut W,
    buffer: &mut Vec<u8>,
    envelope: Envelope,
) -> Result<()> {
    buffer.clear();
    remote_codec::encode_envelope(&envelope, buffer)?;
    stream.write_all(buffer).await?;
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
/// Tokens entered by the user, kept for the life of the process so that reconnecting does
/// not prompt again.
static TOKENS: LazyLock<Mutex<StdHashMap<String, String>>> = LazyLock::new(Default::default);

#[cfg(not(target_family = "wasm"))]
pub(crate) struct WebTransportRemoteConnection {
    options: WebTransportConnectionOptions,
    token: String,
    origin: String,
    platform: RemotePlatform,
    shell: String,
    killed: AtomicBool,
    session: Arc<Mutex<Option<wtransport::Connection>>>,
}

#[cfg(not(target_family = "wasm"))]
impl WebTransportRemoteConnection {
    pub(crate) async fn new(
        options: WebTransportConnectionOptions,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<Self> {
        let http_client = cx.update(|cx| cx.http_client());
        let origin = options.origin();
        let (token, ticket) = loop {
            let token = Self::token(&options, &delegate, cx).await?;
            delegate.set_status(Some("Requesting a session ticket"), cx);
            match request_ticket(http_client.as_ref(), &options, &token, Some(&origin)).await {
                Ok(ticket) => break (token, ticket),
                Err(error) if error.is::<InvalidToken>() => {
                    TOKENS.lock().remove(&options.url);
                    if std::env::var(TOKEN_ENV_VAR).is_ok() {
                        return Err(error.context(format!("check {TOKEN_ENV_VAR}")));
                    }
                    delegate.set_status(Some("Invalid token"), cx);
                }
                Err(error) => return Err(error),
            }
        };
        TOKENS.lock().insert(options.url.clone(), token.clone());

        let platform = ticket.platform()?;

        Ok(Self {
            options,
            token,
            origin,
            platform,
            shell: ticket.shell,
            killed: AtomicBool::new(false),
            session: Arc::default(),
        })
    }

    async fn token(
        options: &WebTransportConnectionOptions,
        delegate: &Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Result<String> {
        if let Ok(token) = std::env::var(TOKEN_ENV_VAR) {
            return Ok(token.trim().to_string());
        }
        if let Some(token) = TOKENS.lock().get(&options.url) {
            return Ok(token.clone());
        }
        let (password_tx, password_rx) = oneshot::channel();
        let (_cancel_tx, cancel_rx) = oneshot::channel();
        delegate.ask_password(
            format!("Access token for {}", options.display_name()),
            password_tx,
            cancel_rx,
            cx,
        );
        let password = password_rx
            .await
            .context("the access token prompt was dismissed")?;
        Ok(password
            .decrypt(IKnowWhatIAmDoingAndIHaveReadTheDocs)?
            .trim()
            .to_string())
    }

    async fn run_session(
        options: WebTransportConnectionOptions,
        origin: String,
        ticket: String,
        identifier: String,
        reconnect: bool,
        incoming_tx: UnboundedSender<Envelope>,
        mut outgoing_rx: UnboundedReceiver<Envelope>,
        mut connection_activity_tx: Sender<()>,
        session_slot: Arc<Mutex<Option<wtransport::Connection>>>,
    ) -> Result<i32> {
        let (connection, mut send, mut recv) =
            open_session(&options, Some(&origin), &ticket, &identifier, reconnect).await?;
        *session_slot.lock() = Some(connection.clone());

        let write = async {
            let mut buffer = Vec::new();
            while let Some(envelope) = outgoing_rx.next().await {
                write_envelope(&mut send, &mut buffer, envelope).await?;
            }
            send.finish().await.ok();
            anyhow::Ok(())
        };
        let read = async {
            let mut buffer = Vec::new();
            while let Some(envelope) = read_envelope(&mut recv, &mut buffer).await? {
                connection_activity_tx.try_send(()).ok();
                incoming_tx.unbounded_send(envelope).ok();
            }
            anyhow::Ok(())
        };

        let result = futures::select! {
            result = write.fuse() => result.context("writing to the control stream"),
            result = read.fuse() => result.context("reading from the control stream"),
            error = connection.closed().fuse() => Err(anyhow!(error)),
        };
        session_slot.lock().take();

        let close_reason = match &result {
            Err(error) => error
                .downcast_ref::<ConnectionError>()
                .and_then(SessionCloseReason::from_connection_error),
            Ok(()) => None,
        }
        .or_else(|| {
            connection
                .closed()
                .now_or_never()
                .and_then(|error| SessionCloseReason::from_connection_error(&error))
        });
        match close_reason {
            Some(SessionCloseReason::ProxyExited(status)) => Ok(status),
            Some(SessionCloseReason::TakenOver) => {
                Ok(ProxyLaunchError::SessionTakenOver.to_exit_code())
            }
            Some(reason) => Err(anyhow!("the web server closed the session: {reason:?}")),
            None => {
                connection.close(VarInt::from_u32(0), b"client closed");
                result.map(|()| 0)
            }
        }
    }
}

#[cfg(not(target_family = "wasm"))]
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
        let token = self.token.clone();
        let origin = self.origin.clone();
        let session_slot = self.session.clone();
        let identifier = session_identifier(&unique_identifier);
        let http_client = cx.update(|cx| cx.http_client());
        cx.spawn(async move |cx| {
            let ticket =
                request_ticket(http_client.as_ref(), &options, &token, Some(&origin)).await?;
            Tokio::spawn_result(
                cx,
                Self::run_session(
                    options,
                    origin,
                    ticket.ticket,
                    identifier,
                    reconnect,
                    incoming_tx,
                    outgoing_rx,
                    connection_activity_tx,
                    session_slot,
                ),
            )
            .await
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
        if let Some(connection) = self.session.lock().take() {
            connection.close(VarInt::from_u32(0), b"client closed");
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

    fn open_process_stream(&self, cx: &App) -> Task<Result<ProcessStream>> {
        let Some(connection) = self.session.lock().clone() else {
            return Task::ready(Err(anyhow!("the WebTransport session is not open")));
        };
        Tokio::spawn_result(cx, async move {
            let (send, recv) = open_process_stream(&connection).await?;
            let (stream, io) = process_stream::connect(recv, send);
            tokio::spawn(io);
            Ok(stream)
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_certificate_hashes() {
        let dotted = (0..32)
            .map(|byte| format!("{byte:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        let digest = parse_certificate_hash(&dotted).expect("dotted hex should parse");
        assert_eq!(digest.as_ref()[31], 31);
        let plain = dotted.replace(':', "").to_lowercase();
        assert_eq!(
            parse_certificate_hash(&plain).expect("plain hex should parse"),
            digest
        );
        assert!(parse_certificate_hash("abcd").is_err());
        assert!(parse_certificate_hash("zz").is_err());
    }

    #[test]
    fn normalizes_urls() {
        let options = WebTransportConnectionOptions::new("https://localhost:4433/ignored", None)
            .expect("url should parse");
        assert_eq!(options.url, "https://localhost:4433");
        assert_eq!(options.ticket_url(), "https://localhost:4433/zed/ticket");
        assert_eq!(options.origin(), "https://localhost:4433");
        assert!(WebTransportConnectionOptions::new("http://localhost:4433", None).is_err());

        let options = WebTransportConnectionOptions::new("https://IDE.example.com:443", None)
            .expect("url should parse");
        assert_eq!(options.origin(), "https://ide.example.com");

        let options =
            WebTransportConnectionOptions::new("https://ws-demo:4433", Some("00".repeat(32)))
                .expect("url should parse");
        assert_eq!(options.ticket_url(), "http://ws-demo:4433/zed/ticket");
        assert_eq!(options.origin(), "http://ws-demo:4433");
        assert_eq!(
            options.session_url(&[
                ("ticket", "abc"),
                ("session", "workspace-1"),
                ("reconnect", "1")
            ]),
            "https://ws-demo:4433/zed/session?ticket=abc&session=workspace-1&reconnect=1"
        );

        // The self-signed server serves plain HTTP on the QUIC port, even on 443.
        let options = WebTransportConnectionOptions::new("https://[::1]", Some("00".repeat(32)))
            .expect("url should parse");
        assert_eq!(options.ticket_url(), "http://[::1]:443/zed/ticket");
        assert_eq!(options.origin(), "http://[::1]:443");
    }

    #[test]
    fn close_codes_round_trip() {
        for reason in [
            SessionCloseReason::ProxyExited(0),
            SessionCloseReason::ProxyExited(90),
            SessionCloseReason::TakenOver,
            SessionCloseReason::ServerShutdown,
            SessionCloseReason::ProtocolError,
        ] {
            assert_eq!(
                SessionCloseReason::from_code(reason.to_code()),
                Some(reason)
            );
        }
        assert_eq!(SessionCloseReason::from_code(VarInt::from_u32(0)), None);

        for reason in [
            StreamResetReason::UnknownType,
            StreamResetReason::UnexpectedControl,
            StreamResetReason::TooManyStreams,
            StreamResetReason::ProcessServerUnavailable,
        ] {
            assert_eq!(StreamResetReason::from_code(reason.to_code()), Some(reason));
        }
        assert_eq!(StreamResetReason::from_code(VarInt::from_u32(0)), None);
    }

    #[test]
    fn rejects_oversized_frames() {
        let mut frame = (MAX_ENVELOPE_LEN as u32 + 1).to_le_bytes().to_vec();
        frame.extend_from_slice(&[0; 16]);
        let result = smol::block_on(read_frame_len(&mut frame.as_slice()));
        assert!(result.is_err());

        let mut empty: &[u8] = &[];
        let result = smol::block_on(read_frame_len(&mut empty));
        assert!(matches!(result, Ok(None)));
    }
}
