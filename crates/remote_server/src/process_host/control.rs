//! Requests of the project server to its process host, on the host socket: one JSON request per
//! connection, then one JSON response. Both carry the version of the server, since a process
//! host outlives the project server that started it and may come from another build.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use remote::command::RemoteCommand;
use rpc::proto;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};

use super::pty::PtySize;

/// Bounds a request, whose environment comes from the project.
const MAX_MESSAGE_LEN: u64 = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct Envelope<T> {
    pub version: String,
    pub body: T,
}

#[derive(Serialize, Deserialize)]
pub(crate) enum HostRequest {
    /// Finds the terminal `terminal_id`, which `client_id` then owns.
    Open {
        terminal_id: String,
        client_id: String,
        persistent: bool,
    },
    /// Starts a terminal, unless one runs under its id already.
    Spawn(SpawnRequest),
    /// Ends a terminal, if `client_id` owns it or `force` is set.
    Close {
        terminal_id: String,
        client_id: String,
        force: bool,
    },
    List,
    /// The client left: the terminals it will not look for again end sooner.
    Goodbye,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SpawnRequest {
    pub terminal_id: String,
    pub client_id: String,
    pub persistent: bool,
    pub command: RemoteCommand,
    /// The name the program sees itself as, `-bash` for a login shell.
    pub arg0: Option<String>,
    pub cwd: PathBuf,
    pub size: PtySize,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum HostResponse {
    Opened(OpenedTerminal),
    NotFound,
    Closed(CloseOutcome),
    Terminals(Vec<TerminalInfo>),
    Done,
    Failed(String),
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum CloseOutcome {
    Closed,
    Unknown,
    OwnedElsewhere,
}

impl From<CloseOutcome> for proto::TerminalCloseResponse {
    fn from(outcome: CloseOutcome) -> Self {
        let outcome = match outcome {
            CloseOutcome::Closed => proto::terminal_close_response::Outcome::Closed,
            CloseOutcome::Unknown => proto::terminal_close_response::Outcome::Unknown,
            CloseOutcome::OwnedElsewhere => proto::terminal_close_response::Outcome::OwnedElsewhere,
        };
        Self {
            outcome: outcome.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TerminalInfo {
    pub terminal_id: String,
    pub pid: u32,
    pub program: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub attached: bool,
    pub detached_secs: Option<u64>,
    pub exit: Option<TerminalExit>,
    pub persistent: bool,
}

impl From<TerminalInfo> for proto::TerminalInfo {
    fn from(info: TerminalInfo) -> Self {
        Self {
            terminal_id: info.terminal_id,
            pid: info.pid,
            program: info.program,
            title: info.title,
            cwd: info.cwd,
            attached: info.attached,
            detached_secs: info.detached_secs,
            exit: info.exit.map(Into::into),
            persistent: info.persistent,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OpenedTerminal {
    /// False when the terminal was running already.
    pub created: bool,
    pub pid: u32,
    pub program: String,
    pub exit: Option<TerminalExit>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct TerminalExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl From<proto::TerminalExit> for TerminalExit {
    fn from(exit: proto::TerminalExit) -> Self {
        Self {
            code: exit.code,
            signal: exit.signal,
        }
    }
}

impl From<TerminalExit> for proto::TerminalExit {
    fn from(exit: TerminalExit) -> Self {
        Self {
            code: exit.code,
            signal: exit.signal,
        }
    }
}

impl From<OpenedTerminal> for proto::TerminalOpenResponse {
    fn from(opened: OpenedTerminal) -> Self {
        Self {
            created: opened.created,
            pid: opened.pid,
            program: opened.program,
            exit: opened.exit.map(Into::into),
        }
    }
}

/// Sends `request` to the process host listening on `socket`, and returns its response.
pub(crate) async fn send(socket: &Path, request: &HostRequest) -> Result<HostResponse> {
    let mut stream = UnixStream::connect(socket).await?;
    write_message(&mut stream, request).await?;
    let response: Envelope<HostResponse> = read_message(&mut stream).await?;
    anyhow::ensure!(
        response.version == *crate::VERSION,
        "the terminals are kept by a process host of version {}, not {}",
        response.version,
        *crate::VERSION
    );
    Ok(response.body)
}

pub(crate) async fn read_message<T: for<'de> Deserialize<'de>>(
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<Envelope<T>> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_MESSAGE_LEN + 1)
        .read_to_end(&mut bytes)
        .await
        .context("reading a process host message")?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_MESSAGE_LEN,
        "a process host message exceeds {MAX_MESSAGE_LEN} bytes"
    );
    serde_json::from_slice(&bytes).context("decoding a process host message")
}

/// Writes `body` as the whole message of this side of the connection.
pub(crate) async fn write_message<T: Serialize>(stream: &mut UnixStream, body: &T) -> Result<()> {
    let bytes = serde_json::to_vec(&Envelope {
        version: crate::VERSION.clone(),
        body,
    })?;
    stream.write_all(&bytes).await?;
    stream.shutdown().await?;
    Ok(())
}
