//! `zed-web-server serve`: exposes a workspace to Zed over WebTransport (HTTP/3 over QUIC).
//!
//! The workspace has one project server, which `serve` starts and which outlives its clients:
//! see `project_server`. The control stream of each WebTransport session is relayed to a `proxy`
//! subprocess attached to it, exactly like `docker exec` or `ssh` do for the other transports,
//! so reconnection, buffering and replay of messages keep working as they do over SSH. Each
//! process stream of the session is relayed, as is, to the process socket of that same project
//! server. Only one session is active at a time: a new one takes over the previous one.
//!
//! The proxy and everything it starts, terminals included, run as the same user as `serve`.
//! They inherit none of its configuration: `serve` only knows the hash of the access token,
//! and passes an environment built from an allowlist.

#[cfg(unix)]
mod debug_client;
mod project_server;

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    convert::Infallible,
    ffi::OsString,
    io::Write as _,
    net::{Ipv6Addr, SocketAddr},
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
    HeaderMap, Method, Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use remote::{
    json_log::LogRecord,
    process_stream::{StreamType, read_stream_type},
    web_transport::{
        SESSION_PATH, SessionCloseReason, StreamResetReason, TICKET_LIFETIME, TICKET_PATH,
        TicketResponse, read_frame_len,
    },
};
use sha2::{Digest as _, Sha256};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpListener,
    sync::{Semaphore, oneshot},
    task::JoinSet,
};
use url::Url;
use wtransport::{Endpoint, Identity, ServerConfig, endpoint::IncomingSession};

use project_server::{Admission, ProjectServer};

/// Read by `run` to bound how long a project server waits for a client. `serve` owns its project
/// server, which never stops by itself.
pub(crate) const IDLE_TIMEOUT_ENV_VAR: &str = "ZED_REMOTE_SERVER_IDLE_TIMEOUT_SECS";
/// Read by `run` to bound the memory of its terminals.
const TERMINAL_MEMORY_ENV_VAR: &str = "ZED_REMOTE_SERVER_TERMINAL_MEMORY_MB";
const DEFAULT_TERMINAL_MEMORY_MB: u64 = 512;

const ACCEPT_CONTROL_STREAM_TIMEOUT: Duration = Duration::from_secs(10);
const STREAM_TYPE_TIMEOUT: Duration = Duration::from_secs(10);
/// Each process stream holds a socket to the project server.
const MAX_PROCESS_STREAMS_PER_SESSION: usize = 64;
const PROCESS_STREAM_BUFFER_SIZE: usize = 64 * 1024;
const PROXY_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_DURATION: Duration = Duration::from_secs(30);
/// Tells the web client whether its session request reached the WebTransport endpoint.
const TICKET_STATUS_PATH: &str = "/zed/ticket/status";
/// A ticket has 64 characters.
const MAX_TICKET_STATUS_BODY: usize = 256;
const TICKET_RATE_WINDOW: Duration = Duration::from_secs(10);
/// How long the server remembers why it closed a session, for the browser to ask.
const CLOSED_SESSION_RETENTION: Duration = Duration::from_secs(60);
const TICKETS_PER_WINDOW: usize = 20;
const MAX_IDENTIFIER_LEN: usize = 40;
const TOKEN_HASH_PREFIX: &str = "sha256:";

/// Prefix of the variables that configure `serve`, which never reach the processes it starts.
const CONFIG_ENV_PREFIX: &str = "ZED_WEB_";
/// Variables that the processes started by `serve` inherit, besides `LC_*` and `--pass-env`.
const INHERITED_ENV_VARS: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_STATE_HOME",
    "RUST_LOG",
    "RUST_BACKTRACE",
];
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Whether the processes started by the server inherit `name` from its environment, without it
/// being passed explicitly.
pub(crate) fn is_inherited_env_var(name: &str) -> bool {
    !name.starts_with(CONFIG_ENV_PREFIX)
        && (INHERITED_ENV_VARS.contains(&name) || name.starts_with("LC_"))
}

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
    /// Origins allowed to request tickets and open sessions, compared exactly, e.g.
    /// `https://ide.example.com`. Requests without an `Origin` are refused. With
    /// `--self-signed`, `http://<name>:<port>` is allowed for each name of the certificate.
    #[arg(
        long = "allowed-origin",
        env = "ZED_WEB_ALLOWED_ORIGINS",
        value_delimiter = ','
    )]
    allowed_origins: Vec<String>,
    /// `token-file:<path>`, a file holding `sha256:<hex>`, the SHA-256 of the access token
    /// (`-` reads it from stdin), or `none` to accept any token (local tests only).
    #[arg(long, env = "ZED_WEB_AUTH")]
    auth: AuthMode,
    /// Memory that the terminals of a project server can take for their history and logs, in
    /// MiB.
    #[arg(
        long,
        env = "ZED_WEB_TERMINAL_MEMORY_MB",
        default_value_t = DEFAULT_TERMINAL_MEMORY_MB
    )]
    terminal_memory_mb: u64,
    /// Starts the project server at launch, and the language servers of the workspace before any
    /// client: `all`, or the languages to start, such as `rust,python`. The language servers run
    /// the build scripts and macros of the workspace. `0` or nothing turns it off, the default.
    #[arg(
        long,
        env = "ZED_WEB_PREWARM",
        num_args = 0..=1,
        default_missing_value = "all"
    )]
    prewarm: Option<String>,
    /// Address of the internal health routes (plain HTTP): `/healthz`, whether `serve` runs, and
    /// `/readyz`, whether its language servers are ready.
    #[arg(long, env = "ZED_WEB_HEALTH_LISTEN", default_value = "0.0.0.0:8080")]
    health_listen: SocketAddr,
    /// Environment variables passed to the project server and its processes, besides HOME,
    /// USER, LOGNAME, PATH, the locale, TZ, TMPDIR, XDG_* and RUST_LOG. `ZED_WEB_*` variables
    /// are never passed.
    #[arg(long = "pass-env", env = "ZED_WEB_PASS_ENV", value_delimiter = ',')]
    pass_env: Vec<String>,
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

#[cfg(unix)]
pub use debug_client::{DebugClientArgs, execute_debug_client};

pub fn execute_serve(args: ServeArgs) -> Result<()> {
    init_stdout_logging();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the Tokio runtime")?;
    runtime.block_on(serve(args))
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
            log_record.message = Cow::Owned(format!(
                "(web server) {}",
                redact_tickets(&log_record.message)
            ));
            serde_json::to_writer(&mut *buffer, &log_record)?;
            buffer.write_all(b"\n")
        })
        .init();
}

/// Replaces the value of every `ticket=` parameter. Session URLs carry their ticket in the
/// query, since browsers cannot add headers to a WebTransport request, and wtransport logs the
/// request headers at the debug level.
fn redact_tickets(text: &str) -> Cow<'_, str> {
    const PARAMETER: &str = "ticket=";
    if !text.contains(PARAMETER) {
        return Cow::Borrowed(text);
    }
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(PARAMETER) {
        let value_start = index + PARAMETER.len();
        redacted.push_str(&rest[..value_start]);
        let value = &rest[value_start..];
        let value_len = value
            .find(|character: char| {
                !(character.is_ascii_alphanumeric() || "-._~%+".contains(character))
            })
            .unwrap_or(value.len());
        if value_len > 0 {
            redacted.push_str("<redacted>");
        }
        rest = &value[value_len..];
    }
    redacted.push_str(rest);
    Cow::Owned(redacted)
}

type TokenHash = [u8; 32];

struct ServerState {
    token_hash: Option<TokenHash>,
    allowed_origins: BTreeSet<String>,
    tickets: Mutex<HashMap<String, PendingTicket>>,
    ticket_requests: Mutex<Vec<Instant>>,
    workspace: PathBuf,
    shell: String,
    proxy_environment: BTreeMap<OsString, OsString>,
    www: Option<PathBuf>,
    certificate_hash: Option<String>,
    port: u16,
    active_session: Mutex<Option<ActiveSession>>,
    next_session_id: AtomicU64,
    project_server: tokio::sync::Mutex<ProjectServer>,
    project_server_identifier: String,
    /// Why the server closed its recent sessions, by the ticket that opened them. The QUIC
    /// connection close carries it, but browsers only report a lost connection: the web client
    /// asks with `POST /zed/ticket/status`, to tell a takeover from a network failure.
    closed_sessions: Mutex<HashMap<String, (SessionCloseReason, Instant)>>,
}

struct PendingTicket {
    expiry: Instant,
    origin: String,
    /// Whether a session request carried the ticket, even one refused before using it up.
    requested: bool,
}

/// What the WebTransport endpoint knows of a ticket, for a page whose session failed.
#[derive(Debug, PartialEq, Eq)]
enum TicketStatus {
    /// No session request carried it: UDP does not get through, since the ticket itself came
    /// over TCP.
    Waiting,
    /// A session request carried it, so the server refused or ended that session itself.
    Requested,
    /// Used up, expired, or never issued.
    Unknown,
}

impl TicketStatus {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Requested => "requested",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TicketRefusal {
    InvalidOrExpired,
    IssuedToAnotherOrigin,
}

impl std::fmt::Display for TicketRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidOrExpired => "invalid or expired ticket",
            Self::IssuedToAnotherOrigin => "ticket issued to another origin",
        })
    }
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
    let token_hash = match &args.auth {
        AuthMode::TokenFile(path) => Some(read_token_hash(path)?),
        AuthMode::None => {
            log::warn!("authentication is disabled: anyone reaching this server can use it");
            None
        }
    };
    let self_signed_names = args.self_signed.then(|| {
        let mut names = vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "::1".to_string(),
        ];
        names.extend(args.self_signed_names.iter().cloned());
        names
    });
    let allowed_origins = allowed_origins(
        &args.allowed_origins,
        self_signed_names.as_deref(),
        args.listen.port(),
    )?;
    let shell = login_shell();
    let proxy_environment = proxy_environment(
        std::env::vars_os(),
        &args.pass_env,
        &shell,
        args.terminal_memory_mb,
    )?;
    let mut project_server = ProjectServer::new(
        workspace.clone(),
        proxy_environment.clone(),
        prewarm_languages(args.prewarm.as_deref()),
    );
    project_server.replace_leftovers().await?;
    if project_server.prewarms()
        && let Err(error) = project_server.start().await
    {
        log::error!("starting the project server to prewarm it: {error:#}");
    }

    let (identity, tcp_tls) = if let Some(names) = &self_signed_names {
        let identity = Identity::self_signed_builder()
            .subject_alt_names(names)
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
        token_hash,
        allowed_origins,
        tickets: Mutex::default(),
        ticket_requests: Mutex::default(),
        workspace,
        shell,
        proxy_environment,
        www: args.www.clone(),
        certificate_hash,
        port: args.listen.port(),
        active_session: Mutex::default(),
        next_session_id: AtomicU64::new(1),
        project_server_identifier: project_server.identifier().to_string(),
        project_server: tokio::sync::Mutex::new(project_server),
        closed_sessions: Mutex::default(),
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
    log::info!(
        "allowed origins: {}",
        state
            .allowed_origins
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    );
    log::info!("announced shell: {}", state.shell);
    log::info!(
        "project server of the workspace: {:?}",
        state.project_server_identifier
    );
    if let Some(hash) = &state.certificate_hash {
        let port = state.port;
        let workspace = state.workspace.display();
        log::info!("self-signed certificate SHA-256: {hash}");
        log::info!("browser check: http://localhost:{port}/");
        log::info!("Zed desktop: zed 'zed-web://localhost:{port}{workspace}?cert={hash}'");
    }

    let mut webtransport = tokio::spawn(accept_sessions(endpoint.clone(), state.clone()));
    let http = tokio::spawn(serve_http(http_listener, tcp_tls, state.clone(), false));
    let health = tokio::spawn(serve_http(health_listener, None, state.clone(), true));

    let result = tokio::select! {
        result = &mut webtransport => result.context("WebTransport endpoint").and_then(|result| result),
        result = http => result.context("HTTP server").and_then(|result| result),
        result = health => result.context("health server").and_then(|result| result),
        result = shutdown_signal() => {
            log::info!("shutting down");
            result
        }
    };
    // Accepting a session panics once the endpoint is closed: stop first.
    webtransport.abort();
    if let Some(session) = state.active_session.lock().take() {
        session.take_over.send(()).ok();
    }
    state.project_server.lock().await.stop().await;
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

/// Reads the SHA-256 of the access token. The token itself never reaches the server, so that
/// no process of the workspace can read it from a file or from the server's memory.
fn read_token_hash(path: &Path) -> Result<TokenHash> {
    let contents = if path == Path::new("-") {
        // Lets a privileged parent open a file that the server's user cannot read.
        std::io::read_to_string(std::io::stdin()).context("reading the token hash from stdin")?
    } else {
        std::fs::read_to_string(path).with_context(|| format!("reading the token file {path:?}"))?
    };
    parse_token_hash(contents.trim()).with_context(|| format!("invalid token file {path:?}"))
}

/// Never echoes the contents, which may be a token written there by mistake.
fn parse_token_hash(contents: &str) -> Result<TokenHash> {
    anyhow::ensure!(!contents.is_empty(), "the file is empty");
    let Some(hex_digest) = contents.strip_prefix(TOKEN_HASH_PREFIX) else {
        anyhow::bail!(
            "the file must hold `{TOKEN_HASH_PREFIX}` followed by the SHA-256 of the token, not \
             the token itself, e.g. `printf '{TOKEN_HASH_PREFIX}%s' \"$(printf %s \"$TOKEN\" | \
             sha256sum | cut -d' ' -f1)\"`"
        );
    };
    let digest = hex::decode(hex_digest).context("the SHA-256 is not hexadecimal")?;
    digest
        .try_into()
        .map_err(|_| anyhow!("a SHA-256 has 64 hexadecimal digits"))
}

fn hash_token(token: &str) -> TokenHash {
    Sha256::digest(token.as_bytes()).into()
}

/// The configured origins, plus `http://<name>:<port>` for each name of a self-signed
/// certificate: that is where the server serves its web client then.
fn allowed_origins(
    configured: &[String],
    self_signed_names: Option<&[String]>,
    port: u16,
) -> Result<BTreeSet<String>> {
    let mut origins = configured
        .iter()
        .map(|origin| normalize_origin(origin))
        .collect::<Result<BTreeSet<_>>>()?;
    for name in self_signed_names.unwrap_or_default() {
        let host = if name.parse::<Ipv6Addr>().is_ok() {
            format!("[{name}]")
        } else {
            name.clone()
        };
        match normalize_origin(&format!("http://{host}:{port}")) {
            Ok(origin) => {
                origins.insert(origin);
            }
            Err(error) => log::warn!("no origin for the certificate name {name:?}: {error:#}"),
        }
    }
    anyhow::ensure!(
        !origins.is_empty(),
        "pass --allowed-origin with the origin the web client is served from, e.g. \
         https://ide.example.com"
    );
    Ok(origins)
}

/// Serializes an origin the way browsers send it, so that it can be compared exactly.
fn normalize_origin(origin: &str) -> Result<String> {
    let url = Url::parse(origin).with_context(|| format!("invalid origin {origin:?}"))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "invalid origin {origin:?}: expected a scheme, a host and an optional port, like \
         https://ide.example.com"
    );
    Ok(url.origin().ascii_serialization())
}

/// The login shell of the user running the server, from the user database as a login would:
/// `$SHELL` is often unset in containers, or left over from another user.
pub(crate) fn login_shell() -> String {
    #[cfg(unix)]
    match nix::unistd::User::from_uid(nix::unistd::Uid::current()) {
        // An empty shell field means `/bin/sh`.
        Ok(Some(user)) if user.shell.as_os_str().is_empty() => return "/bin/sh".to_string(),
        Ok(Some(user)) => return user.shell.to_string_lossy().into_owned(),
        Ok(None) => log::warn!("the current user has no entry in the user database"),
        Err(error) => log::warn!("looking up the current user: {error}"),
    }
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
}

/// The environment of the `proxy` processes, which the project server and the processes it
/// starts inherit. Built from an allowlist, so that the server's own configuration and secrets
/// handed to it never reach a terminal.
fn proxy_environment(
    inherited: impl IntoIterator<Item = (OsString, OsString)>,
    pass_env: &[String],
    shell: &str,
    terminal_memory_mb: u64,
) -> Result<BTreeMap<OsString, OsString>> {
    for name in pass_env {
        anyhow::ensure!(
            !name.is_empty() && !name.contains('='),
            "invalid variable name {name:?} in --pass-env"
        );
        anyhow::ensure!(
            !name.starts_with(CONFIG_ENV_PREFIX),
            "{name} configures the server and cannot be passed with --pass-env"
        );
    }
    let mut environment = inherited
        .into_iter()
        .filter(|(name, _)| {
            name.to_str().is_some_and(|name| {
                is_inherited_env_var(name)
                    || (!name.starts_with(CONFIG_ENV_PREFIX)
                        && pass_env.iter().any(|passed| passed == name))
            })
        })
        .collect::<BTreeMap<_, _>>();
    environment
        .entry(OsString::from("PATH"))
        .or_insert_with(|| OsString::from(DEFAULT_PATH));
    // The shell announced to clients, which the project server then uses too.
    environment.insert(OsString::from("SHELL"), OsString::from(shell));
    environment.insert(OsString::from(IDLE_TIMEOUT_ENV_VAR), OsString::from("0"));
    environment.insert(
        OsString::from(TERMINAL_MEMORY_ENV_VAR),
        OsString::from(terminal_memory_mb.to_string()),
    );
    Ok(environment)
}

/// The languages to prewarm, from the value of `--prewarm`: off when absent or false.
fn prewarm_languages(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    match value.to_ascii_lowercase().as_str() {
        "" | "0" | "false" | "off" | "no" => None,
        "1" | "true" | "on" | "yes" => Some("all".to_string()),
        _ => Some(value.to_string()),
    }
}

/// The single `Origin` header of a request, if any.
fn request_origin(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let origin = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(origin)
}

impl ServerState {
    fn is_origin_allowed(&self, origin: Option<&str>) -> bool {
        origin.is_some_and(|origin| self.allowed_origins.contains(origin))
    }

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
        let Some(token_hash) = &self.token_hash else {
            return true;
        };
        let Some(provided) = authorization
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return false;
        };
        constant_time_eq(&hash_token(provided.trim()), token_hash)
    }

    /// Issues a ticket that only opens a session from `origin`.
    fn issue_ticket(&self, origin: &str) -> TicketResponse {
        let ticket = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let now = Instant::now();
        let mut tickets = self.tickets.lock();
        tickets.retain(|_, pending| pending.expiry > now);
        tickets.insert(
            ticket.clone(),
            PendingTicket {
                expiry: now + TICKET_LIFETIME,
                origin: origin.to_string(),
                requested: false,
            },
        );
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

    /// Tickets are single use: a ticket is removed as it is checked, even when refused.
    fn consume_ticket(&self, ticket: &str, origin: &str) -> Result<(), TicketRefusal> {
        match self.tickets.lock().remove(ticket) {
            Some(pending) if pending.expiry <= Instant::now() => {
                Err(TicketRefusal::InvalidOrExpired)
            }
            Some(pending) if pending.origin != origin => Err(TicketRefusal::IssuedToAnotherOrigin),
            Some(_) => Ok(()),
            None => Err(TicketRefusal::InvalidOrExpired),
        }
    }

    /// Marks the ticket of a session request as seen, before any check that could refuse it.
    fn note_session_request(&self, ticket: &str) {
        if let Some(pending) = self.tickets.lock().get_mut(ticket) {
            pending.requested = true;
        }
    }

    fn note_session_close(&self, ticket: &str, reason: SessionCloseReason) {
        let now = Instant::now();
        let mut closed_sessions = self.closed_sessions.lock();
        closed_sessions
            .retain(|_, (_, closed_at)| now.duration_since(*closed_at) < CLOSED_SESSION_RETENTION);
        closed_sessions.insert(ticket.to_string(), (reason, now));
    }

    /// Why the server closed the session that `ticket` opened, if it did so recently.
    fn session_close_reason(&self, ticket: &str) -> Option<SessionCloseReason> {
        self.closed_sessions
            .lock()
            .get(ticket)
            .filter(|(_, closed_at)| closed_at.elapsed() < CLOSED_SESSION_RETENTION)
            .map(|(reason, _)| *reason)
    }

    fn ticket_status(&self, ticket: &str) -> TicketStatus {
        match self.tickets.lock().get(ticket) {
            Some(pending) if pending.expiry <= Instant::now() => TicketStatus::Unknown,
            Some(pending) if pending.requested => TicketStatus::Requested,
            Some(_) => TicketStatus::Waiting,
            None => TicketStatus::Unknown,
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
    state.note_session_request(&params.ticket);
    // Browsers attach the origin of the page, and WebTransport has no CORS: this check is what
    // keeps other sites from opening sessions.
    let origin = request.origin().map(ToString::to_string);
    let Some(origin) = origin.filter(|origin| state.is_origin_allowed(Some(origin))) else {
        log::warn!(
            "refused a session from {remote_address}: origin {:?} not allowed",
            request.origin()
        );
        request.forbidden().await;
        return Ok(());
    };
    if let Err(refusal) = state.consume_ticket(&params.ticket, &origin) {
        log::warn!("refused a session from {remote_address} ({origin}): {refusal}");
        request.forbidden().await;
        return Ok(());
    }

    if params.probe {
        let connection = request.accept().await?;
        return run_probe(connection).await;
    }

    // Names the client, not the project server.
    let Some(identifier) = params
        .identifier
        .filter(|identifier| is_valid_identifier(identifier))
    else {
        log::warn!("refused a session from {remote_address}: invalid session identifier");
        request.forbidden().await;
        return Ok(());
    };

    let connection = request.accept().await?;
    let admission = state
        .project_server
        .lock()
        .await
        .admit(&identifier, params.reconnect)
        .await
        .unwrap_or_else(|error| {
            log::error!("serving {identifier:?}: {error:#}");
            Admission::Refused(SessionCloseReason::ProxyExited(1))
        });
    if let Admission::Refused(reason) = admission {
        log::info!(
            "refused a session from {remote_address} ({origin}) for {identifier:?} \
             (reconnect: {}): {reason:?}",
            params.reconnect
        );
        // Closed once the client has opened its control stream, as when a proxy exits: a client
        // reads why from a session that it holds, rather than from a failure to open one.
        if let Err(error) =
            tokio::time::timeout(ACCEPT_CONTROL_STREAM_TIMEOUT, connection.accept_bi()).await
        {
            log::debug!("the refused client opened no control stream: {error}");
        }
        state.note_session_close(&params.ticket, reason);
        connection.close(reason.to_code(), format!("{reason:?}").as_bytes());
        return Ok(());
    }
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
        "session {session_id} opened from {remote_address} ({origin}) for {identifier:?} \
         (reconnect: {})",
        params.reconnect
    );

    let result = relay_session(&state, &connection, take_over_rx).await;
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
    state.note_session_close(&params.ticket, close_reason);
    connection.close(
        close_reason.to_code(),
        format!("{close_reason:?}").as_bytes(),
    );
    Ok(())
}

/// Relays the control stream to a `proxy` subprocess, and the process streams to the process
/// socket of the project server. Returns how the server should close the session, or `None` when
/// the client is already gone.
async fn relay_session(
    state: &ServerState,
    connection: &wtransport::Connection,
    take_over: oneshot::Receiver<()>,
) -> Result<Option<SessionCloseReason>> {
    let identifier = state.project_server_identifier.as_str();
    let (mut send, mut recv) = tokio::time::timeout(ACCEPT_CONTROL_STREAM_TIMEOUT, async {
        let (send, mut recv) = connection.accept_bi().await?;
        let stream_type = read_stream_type(&mut recv).await?;
        anyhow::ensure!(
            stream_type == Ok(StreamType::Control),
            "the first stream is not a control stream: type {stream_type:?}"
        );
        anyhow::Ok((send, recv))
    })
    .await
    .context("the client did not open the control stream")??;
    send.set_priority(StreamType::Control.send_priority());

    let mut command = tokio::process::Command::new(
        std::env::current_exe().context("locating the server binary")?,
    );
    // Attaches to the project server, which `serve` started: the proxy neither starts nor kills
    // one, and the project server tells a new client from one that resumes its session.
    command
        .arg("proxy")
        .arg("--identifier")
        .arg(identifier)
        .arg("--reconnect")
        .env_clear()
        .envs(&state.proxy_environment)
        .current_dir(&state.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut proxy = command.spawn().context("starting the proxy")?;
    let mut proxy_stdin = proxy.stdin.take().context("proxy stdin")?;
    let mut proxy_stdout = proxy.stdout.take().context("proxy stdout")?;
    let proxy_stderr = proxy.stderr.take().context("proxy stderr")?;

    // The proxy forwards the project server's JSON log records on stderr.
    tokio::spawn(async move {
        let mut lines = BufReader::new(proxy_stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut stdout = std::io::stdout().lock();
            if writeln!(stdout, "{}", redact_tickets(&line)).is_err() {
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

    let process_socket = crate::process_socket_path(identifier);
    let outcome = tokio::select! {
        _ = take_over => return Ok(Some(SessionCloseReason::TakenOver)),
        error = connection.closed() => {
            log::debug!("connection closed: {error}");
            return Ok(None);
        }
        () = accept_process_streams(connection, &process_socket) => return Ok(None),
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

/// Relays every further stream of the session until the connection closes. The relays stop when
/// the returned future is dropped, with the session.
async fn accept_process_streams(connection: &wtransport::Connection, process_socket: &Path) {
    let permits = Arc::new(Semaphore::new(MAX_PROCESS_STREAMS_PER_SESSION));
    let mut relays = JoinSet::new();
    loop {
        tokio::select! {
            stream = connection.accept_bi() => match stream {
                Ok((send, recv)) => {
                    relays.spawn(relay_process_stream(
                        send,
                        recv,
                        process_socket.to_path_buf(),
                        permits.clone(),
                    ));
                }
                Err(error) => {
                    log::debug!("no more streams: {error}");
                    return;
                }
            },
            Some(result) = relays.join_next() => {
                if let Err(error) = result {
                    log::error!("a process stream relay failed: {error}");
                }
            }
        }
    }
}

/// Copies a process stream to the process socket and back, without reading its frames: the
/// protocol belongs to the project server.
async fn relay_process_stream(
    send: wtransport::SendStream,
    mut recv: wtransport::RecvStream,
    process_socket: PathBuf,
    permits: Arc<Semaphore>,
) {
    let stream_type =
        match tokio::time::timeout(STREAM_TYPE_TIMEOUT, read_stream_type(&mut recv)).await {
            Ok(Ok(stream_type)) => stream_type,
            Ok(Err(error)) => {
                log::debug!("a stream ended before its type: {error:#}");
                return;
            }
            Err(_) => {
                log::warn!("refused a stream that sent no type");
                return refuse_stream(send, recv, StreamResetReason::UnknownType);
            }
        };
    match stream_type {
        Ok(StreamType::Process) => {}
        Ok(StreamType::Control) => {
            log::warn!("refused a second control stream");
            return refuse_stream(send, recv, StreamResetReason::UnexpectedControl);
        }
        Err(byte) => {
            log::warn!("refused a stream of unknown type {byte:#04x}");
            return refuse_stream(send, recv, StreamResetReason::UnknownType);
        }
    }
    let Ok(_permit) = permits.try_acquire_owned() else {
        log::warn!(
            "refused a process stream: the session already has \
             {MAX_PROCESS_STREAMS_PER_SESSION} of them"
        );
        return refuse_stream(send, recv, StreamResetReason::TooManyStreams);
    };
    send.set_priority(StreamType::Process.send_priority());

    #[cfg(unix)]
    {
        let socket = match tokio::net::UnixStream::connect(&process_socket).await {
            Ok(socket) => socket,
            Err(error) => {
                log::warn!("refused a process stream: connecting to {process_socket:?}: {error}");
                return refuse_stream(send, recv, StreamResetReason::ProcessServerUnavailable);
            }
        };
        relay_process_bytes(recv, send, socket).await;
    }
    #[cfg(not(unix))]
    {
        log::warn!(
            "refused a process stream: terminals need a Unix server, not {process_socket:?}"
        );
        refuse_stream(send, recv, StreamResetReason::ProcessServerUnavailable);
    }
}

/// Copies a process stream to the process socket of the project server and back, until the
/// project server ends its side.
///
/// The two directions fail apart. When the project server ends an attachment, it writes why and
/// closes the socket, maybe before reading what the client sent meanwhile, such as an
/// acknowledgment: relaying that to the closed socket fails, and the reason must still reach the
/// client, followed by the end of the stream.
#[cfg(unix)]
async fn relay_process_bytes(
    client_reader: impl tokio::io::AsyncRead + Unpin,
    mut client_writer: impl tokio::io::AsyncWrite + Unpin,
    socket: tokio::net::UnixStream,
) {
    let (socket_reader, mut socket_writer) = socket.into_split();
    let to_project_server = async {
        let mut client_reader = BufReader::with_capacity(PROCESS_STREAM_BUFFER_SIZE, client_reader);
        if let Err(error) = tokio::io::copy_buf(&mut client_reader, &mut socket_writer).await {
            log::debug!("relaying a process stream to the project server: {error}");
        }
        // The project server then ends its side, which ends the relay.
        if let Err(error) = socket_writer.shutdown().await {
            log::debug!("ending a process stream to the project server: {error}");
        }
        std::future::pending::<()>().await
    };
    let to_client = async {
        let mut socket_reader = BufReader::with_capacity(PROCESS_STREAM_BUFFER_SIZE, socket_reader);
        if let Err(error) = tokio::io::copy_buf(&mut socket_reader, &mut client_writer).await {
            log::debug!("relaying a process stream to the client: {error}");
        }
        if let Err(error) = client_writer.shutdown().await {
            log::debug!("finishing a process stream: {error}");
        }
    };
    tokio::select! {
        () = to_project_server => {}
        () = to_client => {}
    }
}

fn refuse_stream(
    mut send: wtransport::SendStream,
    recv: wtransport::RecvStream,
    reason: StreamResetReason,
) {
    send.reset(reason.to_code()).ok();
    recv.stop(reason.to_code());
}

/// Echoes the first bidirectional stream and every datagram for a while, so that clients can
/// check that UDP gets through and measure the round trip time without starting a project
/// server. Browsers without datagrams, such as Safari on iOS 26.6, measure it on the stream.
async fn run_probe(connection: wtransport::Connection) -> Result<()> {
    let echo_stream = async {
        let (mut send, mut recv) = connection.accept_bi().await?;
        let mut buffer = vec![0; 1024];
        while let Some(count) = recv.read(&mut buffer).await? {
            send.write_all(&buffer[..count]).await?;
        }
        anyhow::Ok(())
    };
    let echo = async {
        // The datagram echo outlives the stream: it ends with the connection.
        let ((), never) = tokio::try_join!(echo_stream, echo_probe_datagrams(&connection))?;
        match never {}
    };
    match tokio::time::timeout(PROBE_DURATION, echo).await {
        // A probe ends with the client closing the connection, which interrupts the read.
        Ok(Err(_)) if connection.closed().now_or_never().is_some() => Ok(()),
        Ok(result) => result,
        Err(_) => Ok(()),
    }
}

/// Returns only when the connection fails or closes.
async fn echo_probe_datagrams(connection: &wtransport::Connection) -> Result<Infallible> {
    loop {
        let datagram = connection.receive_datagram().await?;
        // Datagrams are unreliable anyway: the client counts a lost echo as a lost datagram.
        if let Err(error) = connection.send_datagram(datagram.payload()) {
            log::debug!("probe datagram not echoed: {error}");
        }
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
                        handle_health_request(&state, &request)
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

fn handle_health_request(state: &ServerState, request: &Request<Incoming>) -> HttpResponse {
    match (request.method(), request.uri().path()) {
        (&Method::GET, "/healthz") => plain_response(StatusCode::OK, "ok\n"),
        (&Method::GET, "/readyz") => readiness_response(state),
        _ => plain_response(StatusCode::NOT_FOUND, "not found\n"),
    }
}

/// Whether the project server and its language servers are ready, as JSON: 200 when they are,
/// 503 otherwise. Says nothing that the port must hide: no path, token, nor progress message,
/// which may name parts of the workspace.
fn readiness_response(state: &ServerState) -> HttpResponse {
    use crate::project_server_status::{self, ProjectServerStatus};

    // Starting the project server holds the lock for a while: it is not ready meanwhile.
    let (ready, body) = match state.project_server.try_lock() {
        Ok(mut project_server) => {
            let status = std::fs::read(project_server_status::status_file_path(
                &state.project_server_identifier,
            ))
            .ok()
            .and_then(|contents| serde_json::from_slice::<ProjectServerStatus>(&contents).ok());
            project_server_status::readiness(
                project_server.pid(),
                project_server.generation(),
                project_server.prewarms(),
                status.as_ref(),
                project_server_status::unix_time_ms(std::time::SystemTime::now()),
            )
        }
        Err(_) => (
            false,
            serde_json::json!({ "ready": false, "project_server": { "starting": true } }),
        ),
    };
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
    *response.status_mut() = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    set_header(&mut response, header::CONTENT_TYPE, "application/json");
    set_header(&mut response, header::CACHE_CONTROL, "no-store");
    response
}

async fn handle_http_request(state: &ServerState, request: Request<Incoming>) -> HttpResponse {
    let path = request.uri().path().to_string();
    match (request.method(), path.as_str()) {
        (&Method::POST, TICKET_PATH) => {
            if state.ticket_rate_exceeded() {
                return plain_response(StatusCode::TOO_MANY_REQUESTS, "too many requests\n");
            }
            // Checked before the token: once tickets are issued on the strength of a cookie,
            // this is what stops cross-site requests.
            let origin = request_origin(request.headers());
            let Some(origin) = origin
                .filter(|origin| state.is_origin_allowed(Some(origin)))
                .map(ToString::to_string)
            else {
                log::warn!("refused a ticket request: origin {origin:?} not allowed");
                return plain_response(StatusCode::FORBIDDEN, "origin not allowed\n");
            };
            if !state.token_matches(request.headers().get(header::AUTHORIZATION)) {
                log::warn!("refused a ticket request from {origin}: invalid token");
                return plain_response(StatusCode::UNAUTHORIZED, "invalid token\n");
            }
            // The body is unused, but reading it lets the connection be reused.
            request.into_body().collect().await.ok();
            match serde_json::to_vec(&state.issue_ticket(&origin)) {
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
        (&Method::POST, TICKET_STATUS_PATH) => {
            let origin = request_origin(request.headers());
            if !state.is_origin_allowed(origin) {
                log::warn!("refused a ticket status request: origin {origin:?} not allowed");
                return plain_response(StatusCode::FORBIDDEN, "origin not allowed\n");
            }
            // The ticket travels in the body: in the query, it would end up in logs.
            let body = http_body_util::Limited::new(request.into_body(), MAX_TICKET_STATUS_BODY);
            let ticket = match body.collect().await {
                Ok(body) => body.to_bytes(),
                Err(error) => {
                    log::debug!("reading a ticket status request: {error}");
                    return plain_response(StatusCode::BAD_REQUEST, "unreadable body\n");
                }
            };
            let ticket = String::from_utf8_lossy(&ticket);
            let ticket = ticket.trim();
            let mut body = serde_json::json!({ "status": state.ticket_status(ticket).as_str() });
            if let Some(reason) = state.session_close_reason(ticket) {
                body["close_code"] = reason.to_u32().into();
            }
            let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
            set_header(&mut response, header::CONTENT_TYPE, "application/json");
            set_header(&mut response, header::CACHE_CONTROL, "no-store");
            response
        }
        (&Method::GET, "/zed/dev-info") => {
            let body = serde_json::json!({
                "certificate_hash": state.certificate_hash,
                "port": state.port,
                // The web client asks for a token only when the server checks one.
                "token_required": state.token_hash.is_some(),
            });
            let mut response = Response::new(Full::new(Bytes::from(body.to_string())));
            set_header(&mut response, header::CONTENT_TYPE, "application/json");
            response
        }
        (&Method::GET | &Method::HEAD, _) => {
            let mut response = match &state.www {
                Some(www) => {
                    static_file_response(www, &path, accepts_brotli(request.headers())).await
                }
                None => builtin_page_response(&path),
            };
            set_page_headers(&mut response);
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

fn set_page_headers(response: &mut HttpResponse) {
    // Nothing is allowed unless listed. `'wasm-unsafe-eval'` compiles the web client's module,
    // `connect-src 'self'` covers WebTransport, served on the same host and port. Trusted Types
    // refuse strings in DOM sinks such as `innerHTML`, which neither the page nor GPUI use.
    set_header(
        response,
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; \
         connect-src 'self'; img-src 'self' data: blob:; font-src 'self'; \
         frame-ancestors 'none'; object-src 'none'; base-uri 'none'; \
         require-trusted-types-for 'script'",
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

/// Whether the request's `Accept-Encoding` lists brotli with a non-zero weight.
fn accepts_brotli(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|coding| {
            let mut parameters = coding.split(';').map(str::trim);
            parameters.next() == Some("br")
                && parameters.all(|parameter| {
                    parameter
                        .strip_prefix("q=")
                        .and_then(|weight| weight.parse::<f32>().ok())
                        .is_none_or(|weight| weight > 0.)
                })
        })
}

async fn static_file_response(www: &Path, path: &str, accepts_brotli: bool) -> HttpResponse {
    let Some(relative) = sanitize_request_path(path) else {
        return plain_response(StatusCode::NOT_FOUND, "not found\n");
    };
    let file_path = www.join(&relative);
    // script/build-web writes a brotli copy next to each file of a release bundle.
    let compressed = if accepts_brotli {
        let mut compressed_path = file_path.clone().into_os_string();
        compressed_path.push(".br");
        tokio::fs::read(compressed_path).await.ok()
    } else {
        None
    };
    let is_compressed = compressed.is_some();
    let contents = match compressed {
        Some(contents) => contents,
        None => match tokio::fs::read(&file_path).await {
            Ok(contents) => contents,
            Err(_) => return plain_response(StatusCode::NOT_FOUND, "not found\n"),
        },
    };
    let mut response = Response::new(Full::new(Bytes::from(contents)));
    if is_compressed {
        set_header(&mut response, header::CONTENT_ENCODING, "br");
    }
    set_header(&mut response, header::VARY, "accept-encoding");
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

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    mod process_stream_relay {
        use std::time::Duration;

        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        use super::super::relay_process_bytes;

        const TIMEOUT: Duration = Duration::from_secs(10);

        #[tokio::test]
        async fn the_last_bytes_of_the_project_server_reach_the_client() {
            let (mut client, relay_side) = tokio::io::duplex(1024);
            let (relay_reader, relay_writer) = tokio::io::split(relay_side);
            let (mut project_server, relay_socket) =
                tokio::net::UnixStream::pair().expect("a socket pair");
            // The client is still writing when the project server says why it ends the
            // attachment, and goes away without reading on.
            client.write_all(b"ack").await.expect("writing");
            project_server.write_all(b"closed").await.expect("writing");
            drop(project_server);

            tokio::time::timeout(
                TIMEOUT,
                relay_process_bytes(relay_reader, relay_writer, relay_socket),
            )
            .await
            .expect("the relay ends with the project server");
            let mut received = Vec::new();
            client.read_to_end(&mut received).await.expect("reading");
            assert_eq!(received, b"closed");
        }

        #[tokio::test]
        async fn the_end_of_the_client_reaches_the_project_server() {
            let (mut client, relay_side) = tokio::io::duplex(1024);
            let (relay_reader, relay_writer) = tokio::io::split(relay_side);
            let (mut project_server, relay_socket) =
                tokio::net::UnixStream::pair().expect("a socket pair");
            let relay = tokio::spawn(relay_process_bytes(
                relay_reader,
                relay_writer,
                relay_socket,
            ));

            client.write_all(b"input").await.expect("writing");
            client.shutdown().await.expect("finishing");
            let mut received = Vec::new();
            tokio::time::timeout(TIMEOUT, project_server.read_to_end(&mut received))
                .await
                .expect("the project server sees the end of the client")
                .expect("reading");
            assert_eq!(received, b"input");

            project_server.write_all(b"bye").await.expect("writing");
            drop(project_server);
            tokio::time::timeout(TIMEOUT, relay)
                .await
                .expect("the relay ends with the project server")
                .expect("the relay does not panic");
            let mut received = Vec::new();
            client.read_to_end(&mut received).await.expect("reading");
            assert_eq!(received, b"bye");
        }
    }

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
    fn brotli_is_negotiated() {
        let accepts = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::ACCEPT_ENCODING,
                HeaderValue::from_str(value).expect("valid header"),
            );
            accepts_brotli(&headers)
        };
        assert!(accepts("gzip, deflate, br, zstd"));
        assert!(accepts("br;q=0.5"));
        assert!(!accepts("gzip, deflate"));
        assert!(!accepts("br;q=0"));
        assert!(!accepts("brotli"));
        assert!(!accepts_brotli(&HeaderMap::new()));
    }

    #[test]
    fn pages_do_not_advertise_http3() {
        let mut response = plain_response(StatusCode::OK, "");
        set_page_headers(&mut response);
        assert!(
            response
                .headers()
                .contains_key(header::CONTENT_SECURITY_POLICY)
        );
        // The QUIC port only accepts WebTransport sessions: browsers would send the requests
        // of the page there, have them rejected, then retry them over TCP.
        assert!(!response.headers().contains_key(header::ALT_SVC));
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

    const ORIGIN: &str = "http://localhost:4433";

    fn test_state(token: Option<&str>) -> ServerState {
        ServerState {
            token_hash: token.map(hash_token),
            allowed_origins: BTreeSet::from([ORIGIN.to_string()]),
            tickets: Mutex::default(),
            ticket_requests: Mutex::default(),
            workspace: PathBuf::from("/workspace/repo"),
            shell: "/bin/sh".to_string(),
            proxy_environment: BTreeMap::default(),
            www: None,
            certificate_hash: None,
            port: 4433,
            active_session: Mutex::default(),
            next_session_id: AtomicU64::new(1),
            project_server: tokio::sync::Mutex::new(ProjectServer::new(
                PathBuf::from("/workspace/repo"),
                BTreeMap::default(),
                None,
            )),
            project_server_identifier: "web-00000000".to_string(),
            closed_sessions: Mutex::default(),
        }
    }

    #[test]
    fn tickets_are_single_use() {
        let state = test_state(Some("secret"));
        let ticket = state.issue_ticket(ORIGIN).ticket;
        assert_eq!(state.consume_ticket(&ticket, ORIGIN), Ok(()));
        assert_eq!(
            state.consume_ticket(&ticket, ORIGIN),
            Err(TicketRefusal::InvalidOrExpired)
        );
        assert_eq!(
            state.consume_ticket("forged", ORIGIN),
            Err(TicketRefusal::InvalidOrExpired)
        );
    }

    #[test]
    fn ticket_status_tells_whether_a_session_request_carried_it() {
        let state = test_state(Some("secret"));
        let ticket = state.issue_ticket(ORIGIN).ticket;
        assert_eq!(state.ticket_status(&ticket), TicketStatus::Waiting);
        // Seen even when the request is then refused, e.g. for its origin.
        state.note_session_request(&ticket);
        assert_eq!(state.ticket_status(&ticket), TicketStatus::Requested);
        assert_eq!(state.consume_ticket(&ticket, ORIGIN), Ok(()));
        assert_eq!(state.ticket_status(&ticket), TicketStatus::Unknown);
        state.note_session_request("forged");
        assert_eq!(state.ticket_status("forged"), TicketStatus::Unknown);

        let expired = state.issue_ticket(ORIGIN).ticket;
        if let Some(pending) = state.tickets.lock().get_mut(&expired) {
            pending.expiry = Instant::now() - Duration::from_secs(1);
        }
        assert_eq!(state.ticket_status(&expired), TicketStatus::Unknown);
    }

    #[test]
    fn closed_sessions_are_reported_by_ticket() {
        let state = test_state(Some("secret"));
        let ticket = state.issue_ticket(ORIGIN).ticket;
        assert_eq!(state.consume_ticket(&ticket, ORIGIN), Ok(()));
        assert_eq!(state.session_close_reason(&ticket), None);
        state.note_session_close(&ticket, SessionCloseReason::TakenOver);
        assert_eq!(
            state.session_close_reason(&ticket),
            Some(SessionCloseReason::TakenOver)
        );
        assert_eq!(state.session_close_reason("forged"), None);

        if let Some((_, closed_at)) = state.closed_sessions.lock().get_mut(&ticket) {
            *closed_at = Instant::now() - CLOSED_SESSION_RETENTION;
        }
        assert_eq!(state.session_close_reason(&ticket), None);
        let other = state.issue_ticket(ORIGIN).ticket;
        state.note_session_close(&other, SessionCloseReason::ProxyExited(90));
        assert_eq!(
            state.closed_sessions.lock().len(),
            1,
            "old entries are dropped"
        );
    }

    #[test]
    fn expired_tickets_are_refused() {
        let state = test_state(Some("secret"));
        let ticket = state.issue_ticket(ORIGIN).ticket;
        if let Some(pending) = state.tickets.lock().get_mut(&ticket) {
            pending.expiry = Instant::now() - Duration::from_secs(1);
        }
        assert_eq!(
            state.consume_ticket(&ticket, ORIGIN),
            Err(TicketRefusal::InvalidOrExpired)
        );
    }

    #[test]
    fn tickets_are_bound_to_their_origin() {
        let state = test_state(Some("secret"));
        let ticket = state.issue_ticket(ORIGIN).ticket;
        assert_eq!(
            state.consume_ticket(&ticket, "http://127.0.0.1:4433"),
            Err(TicketRefusal::IssuedToAnotherOrigin)
        );
        // The failed attempt used the ticket up.
        assert_eq!(
            state.consume_ticket(&ticket, ORIGIN),
            Err(TicketRefusal::InvalidOrExpired)
        );
    }

    #[test]
    fn origins_are_checked_exactly() {
        let state = test_state(None);
        assert!(state.is_origin_allowed(Some(ORIGIN)));
        assert!(!state.is_origin_allowed(None));
        assert!(!state.is_origin_allowed(Some("null")));
        assert!(!state.is_origin_allowed(Some("https://evil.example")));
        assert!(!state.is_origin_allowed(Some("http://localhost:4433/")));
        assert!(!state.is_origin_allowed(Some("http://LOCALHOST:4433")));
        assert!(!state.is_origin_allowed(Some("http://localhost:4434")));
        assert!(!state.is_origin_allowed(Some("https://localhost:4433")));
    }

    #[test]
    fn requests_need_a_single_origin() {
        let mut headers = HeaderMap::new();
        assert_eq!(request_origin(&headers), None);
        headers.append(header::ORIGIN, HeaderValue::from_static(ORIGIN));
        assert_eq!(request_origin(&headers), Some(ORIGIN));
        headers.append(header::ORIGIN, HeaderValue::from_static(ORIGIN));
        assert_eq!(request_origin(&headers), None);
    }

    #[test]
    fn allowed_origins_are_normalized() {
        let configured = vec![
            "https://IDE.example.com:443/".to_string(),
            "http://localhost:9443".to_string(),
        ];
        let origins = allowed_origins(&configured, None, 4433).expect("valid origins");
        assert_eq!(
            origins.into_iter().collect::<Vec<_>>(),
            ["http://localhost:9443", "https://ide.example.com"]
        );

        let names = ["localhost", "::1", "ws-demo"].map(ToString::to_string);
        let origins = allowed_origins(&[], Some(&names), 4433).expect("valid origins");
        assert_eq!(
            origins.into_iter().collect::<Vec<_>>(),
            [
                "http://[::1]:4433",
                "http://localhost:4433",
                "http://ws-demo:4433"
            ]
        );

        assert!(allowed_origins(&[], None, 443).is_err());
        for invalid in [
            "null",
            "ide.example.com",
            "ftp://ide.example.com",
            "https://ide.example.com/app",
            "https://ide.example.com?x=1",
            "https://user@ide.example.com",
        ] {
            assert!(
                allowed_origins(&[invalid.to_string()], None, 443).is_err(),
                "{invalid} should be refused"
            );
        }
    }

    #[test]
    fn tokens_are_checked_against_their_hash() {
        let state = test_state(Some("secret"));
        assert!(state.token_matches(Some(&HeaderValue::from_static("Bearer secret"))));
        assert!(state.token_matches(Some(&HeaderValue::from_static("Bearer secret "))));
        assert!(!state.token_matches(Some(&HeaderValue::from_static("Bearer other"))));
        assert!(!state.token_matches(Some(&HeaderValue::from_static("secret"))));
        assert!(!state.token_matches(None));
        assert!(test_state(None).token_matches(None));
    }

    #[test]
    fn token_files_hold_a_hash() {
        let digest = hex::encode(hash_token("secret"));
        assert_eq!(
            parse_token_hash(&format!("sha256:{digest}")).expect("valid hash"),
            hash_token("secret")
        );
        assert!(parse_token_hash("").is_err());
        assert!(parse_token_hash("sha256:abcd").is_err());
        assert!(parse_token_hash("sha256:zz").is_err());

        let error = parse_token_hash("my-plain-token").expect_err("a plain token is refused");
        assert!(!format!("{error:#}").contains("my-plain-token"));

        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("token.sha256");
        std::fs::write(&path, format!("sha256:{digest}\n")).expect("writing the token file");
        assert_eq!(
            read_token_hash(&path).expect("valid token file"),
            hash_token("secret")
        );
    }

    #[test]
    fn tickets_are_redacted() {
        assert_eq!(
            redact_tickets("opening /zed/session?ticket=0a1b2c&session=s-1&reconnect=0"),
            "opening /zed/session?ticket=<redacted>&session=s-1&reconnect=0"
        );
        assert_eq!(
            redact_tickets(r#"Headers: {":path": "/zed/session?ticket=a%2Fb", "ticket=": "x"}"#),
            r#"Headers: {":path": "/zed/session?ticket=<redacted>", "ticket=": "x"}"#
        );
        assert_eq!(
            redact_tickets("ticket=one ticket=two"),
            "ticket=<redacted> ticket=<redacted>"
        );
        assert!(matches!(
            redact_tickets("session 1 closed"),
            Cow::Borrowed("session 1 closed")
        ));
    }

    #[test]
    fn proxies_inherit_an_allowlisted_environment() {
        let inherited = [
            ("HOME", "/home/dev"),
            ("PATH", "/usr/local/cargo/bin:/usr/bin"),
            ("LC_ALL", "C.UTF-8"),
            ("SHELL", "/bin/zsh"),
            ("RUSTUP_HOME", "/usr/local/rustup"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
            ("ZED_WEB_AUTH", "token-file:-"),
            ("ZED_WEB_TOKEN", "secret"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let environment =
            proxy_environment(inherited, &["RUSTUP_HOME".to_string()], "/bin/bash", 64)
                .expect("valid environment");
        let environment = environment
            .iter()
            .map(|(name, value)| (name.to_str().unwrap_or(""), value.to_str().unwrap_or("")))
            .collect::<Vec<_>>();
        assert_eq!(
            environment,
            [
                ("HOME", "/home/dev"),
                ("LC_ALL", "C.UTF-8"),
                ("PATH", "/usr/local/cargo/bin:/usr/bin"),
                ("RUSTUP_HOME", "/usr/local/rustup"),
                ("SHELL", "/bin/bash"),
                (IDLE_TIMEOUT_ENV_VAR, "0"),
                (TERMINAL_MEMORY_ENV_VAR, "64"),
            ]
        );

        let environment = proxy_environment([], &[], "/bin/sh", 512).expect("valid environment");
        assert_eq!(
            environment.get(&OsString::from("PATH")),
            Some(&OsString::from(DEFAULT_PATH))
        );
        assert!(proxy_environment([], &["ZED_WEB_TOKEN".to_string()], "/bin/sh", 512).is_err());
        assert!(proxy_environment([], &["A=B".to_string()], "/bin/sh", 512).is_err());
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
