//! `zed-web-server serve`: exposes a workspace to Zed over WebTransport (HTTP/3 over QUIC).
//!
//! Each WebTransport session is relayed to a `proxy` subprocess, exactly like `docker exec`
//! or `ssh` do for the other transports. The proxy starts (or reattaches to) the project server
//! of the session's identifier, so reconnection, buffering and replay of messages keep working
//! as they do over SSH. Only one session is active at a time: a new one takes over the
//! previous one.

use std::{
    collections::HashMap,
    convert::Infallible,
    io::Write as _,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    process::Stdio,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow};
use bytes::Bytes;
use futures::FutureExt as _;
use http_body_util::{BodyExt as _, Full};
use hyper::{
    Method, Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use remote::{
    json_log::LogRecord,
    web_transport::{
        self, SESSION_PATH, SessionCloseReason, TICKET_LIFETIME, TICKET_PATH, TicketResponse,
        WebTransportConnectionOptions, read_envelope, read_frame_len, write_envelope,
    },
};
use rpc::proto::{self, EnvelopedMessage as _, REMOTE_SERVER_PROJECT_ID};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpListener,
    sync::oneshot,
};
use url::Url;
use wtransport::{Endpoint, Identity, ServerConfig, VarInt, endpoint::IncomingSession};

/// Read by `run` to bound how long a project server waits for a client.
pub(crate) const IDLE_TIMEOUT_ENV_VAR: &str = "ZED_REMOTE_SERVER_IDLE_TIMEOUT_SECS";

const ACCEPT_CONTROL_STREAM_TIMEOUT: Duration = Duration::from_secs(10);
const PROXY_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_DURATION: Duration = Duration::from_secs(30);
const TICKET_RATE_WINDOW: Duration = Duration::from_secs(10);
const TICKETS_PER_WINDOW: usize = 20;
const MAX_IDENTIFIER_LEN: usize = 40;

#[derive(clap::Args, Debug)]
pub struct ServeArgs {
    /// Address of the WebTransport endpoint (UDP) and of the HTTP routes (TCP).
    #[arg(long, env = "ZED_WEB_LISTEN", default_value = "0.0.0.0:443")]
    listen: SocketAddr,
    /// Directory opened as the project.
    #[arg(long, env = "ZED_WEB_WORKSPACE")]
    workspace: PathBuf,
    /// Directory holding the web client bundle, served on `/`.
    #[arg(long, env = "ZED_WEB_WWW")]
    www: Option<PathBuf>,
    /// PEM certificate chain.
    #[arg(long, env = "ZED_WEB_TLS_CERT", requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// PEM private key.
    #[arg(long, env = "ZED_WEB_TLS_KEY", requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// Generates a self-signed certificate valid for 14 days, to be pinned by its hash.
    /// Development only: the TCP routes are then served over plain HTTP.
    #[arg(
        long,
        env = "ZED_WEB_SELF_SIGNED",
        value_parser = clap::builder::BoolishValueParser::new(),
        conflicts_with_all = ["tls_cert", "tls_key"]
    )]
    self_signed: bool,
    /// Names added to the self-signed certificate, besides localhost, 127.0.0.1 and ::1.
    #[arg(
        long = "self-signed-name",
        env = "ZED_WEB_SELF_SIGNED_NAMES",
        value_delimiter = ','
    )]
    self_signed_names: Vec<String>,
    /// `token-file:<path>`, or `none` to accept any token (local tests only).
    #[arg(long, env = "ZED_WEB_AUTH")]
    auth: AuthMode,
    /// Seconds a project server keeps running without a client. 0 means forever.
    #[arg(long, env = "ZED_WEB_IDLE_TIMEOUT", default_value_t = 0)]
    idle_timeout: u64,
    /// Address of the internal health routes (plain HTTP).
    #[arg(long, env = "ZED_WEB_HEALTH_LISTEN", default_value = "0.0.0.0:8080")]
    health_listen: SocketAddr,
}

#[derive(Clone, Debug)]
pub enum AuthMode {
    TokenFile(PathBuf),
    None,
}

impl FromStr for AuthMode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        if value == "none" {
            Ok(Self::None)
        } else if let Some(path) = value.strip_prefix("token-file:") {
            Ok(Self::TokenFile(PathBuf::from(path)))
        } else if value.starts_with("oidc:") {
            Err(anyhow!("OIDC authentication is not implemented yet"))
        } else {
            Err(anyhow!(
                "expected `token-file:<path>` or `none`, got {value:?}"
            ))
        }
    }
}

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
}

pub fn execute_serve(args: ServeArgs) -> Result<()> {
    init_stdout_logging();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the Tokio runtime")?;
    runtime.block_on(serve(args))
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
    runtime.block_on(debug_client(args))
}

/// Logs one JSON record per line on stdout, the format of the project server's own logs, so
/// that `docker logs` shows both streams the same way.
fn init_stdout_logging() {
    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .target(env_logger::Target::Stdout)
        .format(|buffer, record| {
            let mut log_record = LogRecord::new(record);
            log_record.message =
                std::borrow::Cow::Owned(format!("(web server) {}", log_record.message));
            serde_json::to_writer(&mut *buffer, &log_record)?;
            buffer.write_all(b"\n")
        })
        .init();
}

struct ServerState {
    token: Option<String>,
    tickets: Mutex<HashMap<String, Instant>>,
    ticket_requests: Mutex<Vec<Instant>>,
    workspace: PathBuf,
    shell: String,
    www: Option<PathBuf>,
    certificate_hash: Option<String>,
    port: u16,
    idle_timeout: u64,
    active_session: Mutex<Option<ActiveSession>>,
    next_session_id: AtomicU64,
}

struct ActiveSession {
    id: u64,
    take_over: oneshot::Sender<()>,
}

async fn serve(args: ServeArgs) -> Result<()> {
    let workspace = std::fs::canonicalize(&args.workspace)
        .with_context(|| format!("workspace {:?} does not exist", args.workspace))?;
    anyhow::ensure!(
        workspace.is_dir(),
        "workspace {workspace:?} is not a directory"
    );
    let token = match &args.auth {
        AuthMode::TokenFile(path) => {
            let token = std::fs::read_to_string(path)
                .with_context(|| format!("reading the token file {path:?}"))?
                .trim()
                .to_string();
            anyhow::ensure!(!token.is_empty(), "the token file {path:?} is empty");
            Some(token)
        }
        AuthMode::None => {
            log::warn!("authentication is disabled: anyone reaching this server can use it");
            None
        }
    };

    let (identity, tcp_tls) = if args.self_signed {
        let mut names = vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "::1".to_string(),
        ];
        names.extend(args.self_signed_names.iter().cloned());
        let identity = Identity::self_signed_builder()
            .subject_alt_names(&names)
            .from_now_utc()
            .validity_days(14)
            .build()
            .context("generating the self-signed certificate")?;
        (identity, None)
    } else {
        let (Some(cert), Some(key)) = (&args.tls_cert, &args.tls_key) else {
            anyhow::bail!("pass --tls-cert and --tls-key, or --self-signed for development");
        };
        let identity = Identity::load_pemfiles(cert, key)
            .await
            .context("loading the TLS certificate")?;
        let tls = tcp_tls_acceptor(&identity)?;
        (identity, Some(tls))
    };
    let certificate_hash = args.self_signed.then(|| {
        identity
            .certificate_chain()
            .as_slice()
            .first()
            .map(|certificate| hex::encode(certificate.hash().as_ref()))
            .unwrap_or_default()
    });

    let state = Arc::new(ServerState {
        token,
        tickets: Mutex::default(),
        ticket_requests: Mutex::default(),
        workspace,
        shell: std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string()),
        www: args.www.clone(),
        certificate_hash,
        port: args.listen.port(),
        idle_timeout: args.idle_timeout,
        active_session: Mutex::default(),
        next_session_id: AtomicU64::new(1),
    });

    let server_config = ServerConfig::builder()
        .with_bind_address(args.listen)
        .with_identity(identity)
        .keep_alive_interval(Some(Duration::from_secs(2)))
        .max_idle_timeout(Some(Duration::from_secs(10)))
        .map_err(|error| anyhow!("{error:?}"))?
        .build();
    let endpoint = Arc::new(
        Endpoint::server(server_config).with_context(|| format!("binding UDP {}", args.listen))?,
    );
    let http_listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding TCP {}", args.listen))?;
    let health_listener = TcpListener::bind(args.health_listen)
        .await
        .with_context(|| format!("binding TCP {}", args.health_listen))?;

    log::info!(
        "serving {:?} on {} (WebTransport over UDP, HTTP{} over TCP), health on {}",
        state.workspace,
        args.listen,
        if tcp_tls.is_some() { "S" } else { "" },
        args.health_listen
    );
    if let Some(hash) = &state.certificate_hash {
        let port = state.port;
        let workspace = state.workspace.display();
        log::info!("self-signed certificate SHA-256: {hash}");
        log::info!("browser check: http://localhost:{port}/");
        log::info!("Zed desktop: zed 'zed-web://localhost:{port}{workspace}?cert={hash}'");
    }

    let webtransport = tokio::spawn(accept_sessions(endpoint.clone(), state.clone()));
    let http = tokio::spawn(serve_http(http_listener, tcp_tls, state.clone(), false));
    let health = tokio::spawn(serve_http(health_listener, None, state.clone(), true));

    let result = tokio::select! {
        result = webtransport => result.context("WebTransport endpoint").and_then(|result| result),
        result = http => result.context("HTTP server").and_then(|result| result),
        result = health => result.context("health server").and_then(|result| result),
        result = shutdown_signal() => {
            log::info!("shutting down");
            result
        }
    };
    if let Some(session) = state.active_session.lock().take() {
        session.take_over.send(()).ok();
    }
    endpoint.close(
        SessionCloseReason::ServerShutdown.to_code(),
        b"server shutdown",
    );
    tokio::time::timeout(Duration::from_secs(2), endpoint.wait_idle())
        .await
        .ok();
    result
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

fn tcp_tls_acceptor(identity: &Identity) -> Result<tokio_rustls::TlsAcceptor> {
    let certificates = identity
        .certificate_chain()
        .as_slice()
        .iter()
        .map(|certificate| rustls::pki_types::CertificateDer::from(certificate.der().to_vec()))
        .collect::<Vec<_>>();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
        identity.private_key().secret_der().to_vec().into(),
    );
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(certificates, key)
    .context("configuring TLS for the HTTP routes")?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

impl ServerState {
    fn ticket_rate_exceeded(&self) -> bool {
        let now = Instant::now();
        let mut requests = self.ticket_requests.lock();
        requests.retain(|time| now.duration_since(*time) < TICKET_RATE_WINDOW);
        if requests.len() >= TICKETS_PER_WINDOW {
            return true;
        }
        requests.push(now);
        false
    }

    fn token_matches(&self, authorization: Option<&HeaderValue>) -> bool {
        let Some(token) = &self.token else {
            return true;
        };
        let Some(provided) = authorization
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return false;
        };
        constant_time_eq(provided.trim().as_bytes(), token.as_bytes())
    }

    fn issue_ticket(&self) -> TicketResponse {
        let ticket = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let now = Instant::now();
        let mut tickets = self.tickets.lock();
        tickets.retain(|_, expiry| *expiry > now);
        tickets.insert(ticket.clone(), now + TICKET_LIFETIME);
        TicketResponse {
            ticket,
            expires_in_seconds: TICKET_LIFETIME.as_secs(),
            workspace: self.workspace.to_string_lossy().into_owned(),
            os: match std::env::consts::OS {
                "linux" => "Linux".to_string(),
                "macos" => "Darwin".to_string(),
                os => os.to_string(),
            },
            arch: std::env::consts::ARCH.to_string(),
            shell: self.shell.clone(),
        }
    }

    /// Tickets are single use: a valid ticket is removed as it is checked.
    fn consume_ticket(&self, ticket: &str) -> bool {
        match self.tickets.lock().remove(ticket) {
            Some(expiry) => expiry > Instant::now(),
            None => false,
        }
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0, |difference, (left, right)| difference | (left ^ right))
            == 0
}

/// The identifier ends up in socket paths of the project server, so it is restricted to a
/// short, path-safe alphabet.
fn is_valid_identifier(identifier: &str) -> bool {
    !identifier.is_empty()
        && identifier.len() <= MAX_IDENTIFIER_LEN
        && identifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

async fn accept_sessions(
    endpoint: Arc<Endpoint<wtransport::endpoint::endpoint_side::Server>>,
    state: Arc<ServerState>,
) -> Result<()> {
    loop {
        let incoming = endpoint.accept().await;
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_session(incoming, state).await {
                log::warn!("session failed: {error:#}");
            }
        });
    }
}

struct SessionRequestParams {
    ticket: String,
    identifier: Option<String>,
    reconnect: bool,
    probe: bool,
}

fn parse_session_request(path_and_query: &str) -> Option<SessionRequestParams> {
    let url = Url::parse(&format!("https://server{path_and_query}")).ok()?;
    if url.path() != SESSION_PATH {
        return None;
    }
    let mut params = SessionRequestParams {
        ticket: String::new(),
        identifier: None,
        reconnect: false,
        probe: false,
    };
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "ticket" => params.ticket = value.into_owned(),
            "session" => params.identifier = Some(value.into_owned()),
            "reconnect" => params.reconnect = value == "1",
            "probe" => params.probe = value == "1",
            _ => {}
        }
    }
    Some(params)
}

async fn handle_session(incoming: IncomingSession, state: Arc<ServerState>) -> Result<()> {
    let request = incoming.await.context("QUIC handshake")?;
    let remote_address = request.remote_address();
    let Some(params) = parse_session_request(request.path()) else {
        request.not_found().await;
        return Ok(());
    };
    if !state.consume_ticket(&params.ticket) {
        log::warn!("refused a session from {remote_address}: invalid or expired ticket");
        request.forbidden().await;
        return Ok(());
    }

    if params.probe {
        let connection = request.accept().await?;
        return run_probe(connection).await;
    }

    let Some(identifier) = params
        .identifier
        .filter(|identifier| is_valid_identifier(identifier))
    else {
        log::warn!("refused a session from {remote_address}: invalid session identifier");
        request.forbidden().await;
        return Ok(());
    };

    let connection = request.accept().await?;
    let session_id = state.next_session_id.fetch_add(1, Ordering::SeqCst);
    let (take_over_tx, take_over_rx) = oneshot::channel();
    let previous = state.active_session.lock().replace(ActiveSession {
        id: session_id,
        take_over: take_over_tx,
    });
    if let Some(previous) = previous {
        log::info!("session {session_id} takes over session {}", previous.id);
        previous.take_over.send(()).ok();
    }
    log::info!(
        "session {session_id} opened from {remote_address} for {identifier:?} (reconnect: {})",
        params.reconnect
    );

    let result = relay_session(
        &state,
        &connection,
        &identifier,
        params.reconnect,
        take_over_rx,
    )
    .await;
    {
        let mut active_session = state.active_session.lock();
        if active_session
            .as_ref()
            .is_some_and(|session| session.id == session_id)
        {
            active_session.take();
        }
    }
    let close_reason = match result {
        Ok(Some(reason)) => reason,
        Ok(None) => {
            log::info!("session {session_id} closed by the client");
            return Ok(());
        }
        Err(error) => {
            log::warn!("session {session_id} failed: {error:#}");
            SessionCloseReason::ProtocolError
        }
    };
    log::info!("session {session_id} closed: {close_reason:?}");
    connection.close(
        close_reason.to_code(),
        format!("{close_reason:?}").as_bytes(),
    );
    Ok(())
}

/// Relays the control stream to a `proxy` subprocess. Returns how the server should close the
/// session, or `None` when the client is already gone.
async fn relay_session(
    state: &ServerState,
    connection: &wtransport::Connection,
    identifier: &str,
    reconnect: bool,
    take_over: oneshot::Receiver<()>,
) -> Result<Option<SessionCloseReason>> {
    let (mut send, mut recv) =
        tokio::time::timeout(ACCEPT_CONTROL_STREAM_TIMEOUT, connection.accept_bi())
            .await
            .context("the client did not open the control stream")??;

    let mut command = tokio::process::Command::new(
        std::env::current_exe().context("locating the server binary")?,
    );
    command
        .arg("proxy")
        .arg("--identifier")
        .arg(identifier)
        .env(IDLE_TIMEOUT_ENV_VAR, state.idle_timeout.to_string())
        .current_dir(&state.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if reconnect {
        command.arg("--reconnect");
    }
    let mut proxy = command.spawn().context("starting the proxy")?;
    let mut proxy_stdin = proxy.stdin.take().context("proxy stdin")?;
    let mut proxy_stdout = proxy.stdout.take().context("proxy stdout")?;
    let proxy_stderr = proxy.stderr.take().context("proxy stderr")?;

    // The proxy forwards the project server's JSON log records on stderr.
    tokio::spawn(async move {
        let mut lines = BufReader::new(proxy_stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut stdout = std::io::stdout().lock();
            if writeln!(stdout, "{line}").is_err() {
                break;
            }
        }
    });

    let client_to_proxy = async {
        let mut buffer = Vec::new();
        while let Some(len) = read_frame_len(&mut recv).await? {
            buffer.resize(len as usize, 0);
            recv.read_exact(&mut buffer).await?;
            proxy_stdin.write_all(&len.to_le_bytes()).await?;
            proxy_stdin.write_all(&buffer).await?;
        }
        anyhow::Ok(())
    };
    let proxy_to_client = async {
        tokio::io::copy(&mut proxy_stdout, &mut send).await?;
        anyhow::Ok(())
    };

    let outcome = tokio::select! {
        _ = take_over => return Ok(Some(SessionCloseReason::TakenOver)),
        error = connection.closed() => {
            log::debug!("connection closed: {error}");
            return Ok(None);
        }
        result = client_to_proxy => match result {
            Ok(()) => return Ok(None),
            Err(error) => return Err(error.context("reading from the client")),
        },
        result = proxy_to_client => result,
        status = proxy.wait() => status.map(|_| ()).map_err(anyhow::Error::from),
    };
    if let Err(error) = outcome {
        log::debug!("relay to the client ended: {error:#}");
    }
    let status = tokio::time::timeout(PROXY_EXIT_TIMEOUT, proxy.wait())
        .await
        .context("the proxy did not exit")??;
    let code = status.code().unwrap_or(1);
    log::info!("proxy for {identifier:?} exited with {status}");
    Ok(Some(SessionCloseReason::ProxyExited(code)))
}

/// Echoes the first bidirectional stream for a while, so that clients can check that UDP gets
/// through and measure the round trip time without starting a project server.
async fn run_probe(connection: wtransport::Connection) -> Result<()> {
    let echo = async {
        let (mut send, mut recv) = connection.accept_bi().await?;
        let mut buffer = vec![0; 1024];
        while let Some(count) = recv.read(&mut buffer).await? {
            send.write_all(&buffer[..count]).await?;
        }
        anyhow::Ok(())
    };
    match tokio::time::timeout(PROBE_DURATION, echo).await {
        // A probe ends with the client closing the connection, which interrupts the read.
        Ok(Err(_)) if connection.closed().now_or_never().is_some() => Ok(()),
        Ok(result) => result,
        Err(_) => Ok(()),
    }
}

type HttpResponse = Response<Full<Bytes>>;

async fn serve_http(
    listener: TcpListener,
    tls: Option<tokio_rustls::TlsAcceptor>,
    state: Arc<ServerState>,
    health: bool,
) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| {
                let state = state.clone();
                async move {
                    Ok::<_, Infallible>(if health {
                        handle_health_request(&request)
                    } else {
                        handle_http_request(&state, request).await
                    })
                }
            });
            let result = match tls {
                Some(tls) => match tls.accept(stream).await {
                    Ok(stream) => {
                        http1::Builder::new()
                            .serve_connection(TokioIo::new(stream), service)
                            .await
                    }
                    Err(error) => {
                        log::debug!("TLS handshake failed: {error}");
                        return;
                    }
                },
                None => {
                    http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await
                }
            };
            if let Err(error) = result {
                log::debug!("HTTP connection failed: {error}");
            }
        });
    }
}

fn handle_health_request(request: &Request<Incoming>) -> HttpResponse {
    match (request.method(), request.uri().path()) {
        (&Method::GET, "/healthz") => plain_response(StatusCode::OK, "ok\n"),
        _ => plain_response(StatusCode::NOT_FOUND, "not found\n"),
    }
}

async fn handle_http_request(state: &ServerState, request: Request<Incoming>) -> HttpResponse {
    let path = request.uri().path().to_string();
    match (request.method(), path.as_str()) {
        (&Method::POST, TICKET_PATH) => {
            if state.ticket_rate_exceeded() {
                return plain_response(StatusCode::TOO_MANY_REQUESTS, "too many requests\n");
            }
            if !state.token_matches(request.headers().get(header::AUTHORIZATION)) {
                log::warn!("refused a ticket request: invalid token");
                return plain_response(StatusCode::UNAUTHORIZED, "invalid token\n");
            }
            // The body is unused, but reading it lets the connection be reused.
            request.into_body().collect().await.ok();
            match serde_json::to_vec(&state.issue_ticket()) {
                Ok(body) => {
                    let mut response = Response::new(Full::new(Bytes::from(body)));
                    set_header(&mut response, header::CONTENT_TYPE, "application/json");
                    set_header(&mut response, header::CACHE_CONTROL, "no-store");
                    response
                }
                Err(error) => {
                    plain_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{error}\n"))
                }
            }
        }
        (&Method::GET, "/zed/dev-info") => {
            let body = serde_json::json!({
                "certificate_hash": state.certificate_hash,
                "port": state.port,
            });
            let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
            set_header(&mut response, header::CONTENT_TYPE, "application/json");
            response
        }
        (&Method::GET, _) => {
            let mut response = match &state.www {
                Some(www) => static_file_response(www, &path).await,
                None => builtin_page_response(&path),
            };
            set_page_headers(&mut response, state.port);
            response
        }
        _ => plain_response(StatusCode::NOT_FOUND, "not found\n"),
    }
}

fn plain_response(status: StatusCode, body: &str) -> HttpResponse {
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() = status;
    set_header(
        &mut response,
        header::CONTENT_TYPE,
        "text/plain; charset=utf-8",
    );
    response
}

fn set_header(response: &mut HttpResponse, name: header::HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, value);
    }
}

fn set_page_headers(response: &mut HttpResponse, port: u16) {
    set_header(response, header::ALT_SVC, &format!("h3=\":{port}\""));
    set_header(
        response,
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; \
         connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'",
    );
    set_header(
        response,
        header::HeaderName::from_static("cross-origin-opener-policy"),
        "same-origin",
    );
    set_header(
        response,
        header::HeaderName::from_static("cross-origin-embedder-policy"),
        "require-corp",
    );
    set_header(response, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set_header(response, header::REFERRER_POLICY, "no-referrer");
}

const DEV_PAGE: &str = include_str!("web_server/dev_page.html");
const DEV_SCRIPT: &str = include_str!("web_server/dev_page.js");

fn builtin_page_response(path: &str) -> HttpResponse {
    let (body, content_type) = match path {
        "/" | "/index.html" => (DEV_PAGE, "text/html; charset=utf-8"),
        "/dev_page.js" => (DEV_SCRIPT, "text/javascript; charset=utf-8"),
        _ => return plain_response(StatusCode::NOT_FOUND, "not found\n"),
    };
    let mut response = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    set_header(&mut response, header::CONTENT_TYPE, content_type);
    set_header(&mut response, header::CACHE_CONTROL, "no-cache");
    response
}

async fn static_file_response(www: &Path, path: &str) -> HttpResponse {
    let Some(relative) = sanitize_request_path(path) else {
        return plain_response(StatusCode::NOT_FOUND, "not found\n");
    };
    let file_path = www.join(&relative);
    let contents = match tokio::fs::read(&file_path).await {
        Ok(contents) => contents,
        Err(_) => return plain_response(StatusCode::NOT_FOUND, "not found\n"),
    };
    let mut response = Response::new(Full::new(Bytes::from(contents)));
    let extension = file_path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    let content_type = match extension {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    };
    set_header(&mut response, header::CONTENT_TYPE, content_type);
    // Bundle assets carry a content hash in their name and never change.
    let cache_control = if relative.starts_with("assets") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    set_header(&mut response, header::CACHE_CONTROL, cache_control);
    response
}

/// Maps a request path to a path relative to the bundle directory, refusing anything that
/// could escape it.
fn sanitize_request_path(path: &str) -> Option<PathBuf> {
    let decoded = urlencoding::decode(path).ok()?;
    let trimmed = decoded.trim_start_matches('/');
    let relative = if trimmed.is_empty() {
        Path::new("index.html")
    } else {
        Path::new(trimmed)
    };
    let mut result = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => result.push(part),
            _ => return None,
        }
    }
    Some(result)
}

async fn debug_client(args: DebugClientArgs) -> Result<()> {
    let options = WebTransportConnectionOptions::new(&args.url, args.cert_hash.clone())?;
    let http_client = reqwest_client::ReqwestClient::new();
    let ticket = web_transport::request_ticket(&http_client, &options, &args.token).await?;
    println!(
        "ticket issued, workspace {} on {} {}",
        ticket.workspace, ticket.os, ticket.arch
    );
    match args.command {
        DebugClientCommand::Probe { count } => debug_probe(&options, &ticket.ticket, count).await,
        DebugClientCommand::Handshake { path } => {
            let path = path.unwrap_or(ticket.workspace);
            debug_handshake(&options, &ticket.ticket, &path).await
        }
    }
}

async fn debug_probe(
    options: &WebTransportConnectionOptions,
    ticket: &str,
    count: u32,
) -> Result<()> {
    let (connection, mut send, mut recv) =
        web_transport::open_session_with_query(options, &[("ticket", ticket), ("probe", "1")])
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
    ticket: &str,
    path: &str,
) -> Result<()> {
    let started = Instant::now();
    let (connection, mut send, mut recv) =
        web_transport::open_session(options, ticket, "debug-client", false).await?;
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

    let mut entry_count = 0;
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
                    entry_count += update.updated_entries.len();
                    if update.is_last_update {
                        println!(
                            "worktree {:?} scanned: {entry_count} entries after {:?}",
                            update.root_name,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_are_path_safe() {
        assert!(is_valid_identifier("workspace-42"));
        assert!(is_valid_identifier("dev-setup_1"));
        assert!(!is_valid_identifier(""));
        assert!(!is_valid_identifier("../etc"));
        assert!(!is_valid_identifier("a/b"));
        assert!(!is_valid_identifier(&"a".repeat(MAX_IDENTIFIER_LEN + 1)));
    }

    #[test]
    fn request_paths_stay_in_the_bundle() {
        assert_eq!(
            sanitize_request_path("/"),
            Some(PathBuf::from("index.html"))
        );
        assert_eq!(
            sanitize_request_path("/assets/app-1234.wasm"),
            Some(PathBuf::from("assets/app-1234.wasm"))
        );
        assert_eq!(sanitize_request_path("/../secret"), None);
        assert_eq!(sanitize_request_path("/assets/%2e%2e/%2e%2e/secret"), None);
        assert_eq!(
            sanitize_request_path("//etc/passwd"),
            Some(PathBuf::from("etc/passwd"))
        );
    }

    #[test]
    fn session_requests_are_parsed() {
        let params =
            parse_session_request("/zed/session?ticket=abc&session=workspace-1&reconnect=1")
                .expect("valid request");
        assert_eq!(params.ticket, "abc");
        assert_eq!(params.identifier.as_deref(), Some("workspace-1"));
        assert!(params.reconnect);
        assert!(!params.probe);
        assert!(parse_session_request("/other?ticket=abc").is_none());
    }

    #[test]
    fn auth_modes_are_parsed() {
        assert!(matches!("none".parse::<AuthMode>(), Ok(AuthMode::None)));
        assert!(matches!(
            "token-file:/run/secrets/zed-token".parse::<AuthMode>(),
            Ok(AuthMode::TokenFile(path)) if path == Path::new("/run/secrets/zed-token")
        ));
        assert!("oidc:https://issuer".parse::<AuthMode>().is_err());
        assert!("token".parse::<AuthMode>().is_err());
    }

    fn test_state(token: Option<&str>) -> ServerState {
        ServerState {
            token: token.map(ToString::to_string),
            tickets: Mutex::default(),
            ticket_requests: Mutex::default(),
            workspace: PathBuf::from("/workspace/repo"),
            shell: "/bin/sh".to_string(),
            www: None,
            certificate_hash: None,
            port: 4433,
            idle_timeout: 0,
            active_session: Mutex::default(),
            next_session_id: AtomicU64::new(1),
        }
    }

    #[test]
    fn tickets_are_single_use() {
        let state = test_state(Some("secret"));
        let ticket = state.issue_ticket().ticket;
        assert!(state.consume_ticket(&ticket));
        assert!(!state.consume_ticket(&ticket));
        assert!(!state.consume_ticket("forged"));
    }

    #[test]
    fn expired_tickets_are_refused() {
        let state = test_state(Some("secret"));
        let ticket = state.issue_ticket().ticket;
        if let Some(expiry) = state.tickets.lock().get_mut(&ticket) {
            *expiry = Instant::now() - Duration::from_secs(1);
        }
        assert!(!state.consume_ticket(&ticket));
    }

    #[test]
    fn tokens_are_checked() {
        let state = test_state(Some("secret"));
        assert!(state.token_matches(Some(&HeaderValue::from_static("Bearer secret"))));
        assert!(!state.token_matches(Some(&HeaderValue::from_static("Bearer other"))));
        assert!(!state.token_matches(Some(&HeaderValue::from_static("secret"))));
        assert!(!state.token_matches(None));
        assert!(test_state(None).token_matches(None));
    }

    #[test]
    fn ticket_requests_are_rate_limited() {
        let state = test_state(None);
        for _ in 0..TICKETS_PER_WINDOW {
            assert!(!state.ticket_rate_exceeded());
        }
        assert!(state.ticket_rate_exceeded());
    }
}
