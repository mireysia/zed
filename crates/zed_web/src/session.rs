//! The web client's session with the server that serves it.
//!
//! The page starts the module once its pre-test passed, with what the session needs: a function
//! that requests tickets, which keeps the access token out of the module, and the certificate and
//! port of the WebTransport endpoint. The session opens through `RemoteClient`, as on desktop,
//! then adds the server's workspace as a worktree and counts its entries.

use std::{borrow::Cow, path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use futures::channel::oneshot;
use gpui::{App, AppContext as _, AsyncApp, Entity, Global, Subscription, Task, WeakEntity};
use js_sys::{Array, Function, Reflect, Uint8Array};
use release_channel::ReleaseChannel;
use remote::{
    ConnectionIdentifier, ConnectionState, RemoteClient, RemoteClientDelegate, RemoteClientEvent,
    RemoteConnectionOptions, RemotePlatform,
    web_transport::{SessionCloseReason, WebClientPage, WebTransportConnectionOptions},
};
use rpc::{
    TypedEnvelope,
    proto::{self, REMOTE_SERVER_PROJECT_ID},
};
use semver::Version;
use util::ResultExt as _;
use wasm_bindgen::{JsCast as _, JsValue};

use crate::connection::{FailureKind, Link, ServerConnection, Snapshot};

/// Where the browser keeps its session identifier, see [`browser_identifier`].
const IDENTIFIER_KEY: &str = "zed-session-id";

/// What the page passes to `start`, once its pre-test passed.
pub struct StartOptions {
    request_ticket: Function,
    session_close_code: Option<Function>,
    certificate_hash: Option<String>,
    port: u16,
    /// How the pre-test measured the round trip: `available` over datagrams, `unsupported` or
    /// `lost` on a stream.
    datagrams: Option<String>,
    rtt_ms: Option<f64>,
    /// Time the page spent waiting for the user to type the access token, left out of the
    /// timings it reports.
    token_wait_ms: f64,
    /// The script that web workers start from.
    #[cfg(feature = "multithreaded")]
    worker_script_url: Option<String>,
    /// The font files, which the page downloads next to the module.
    fonts: Vec<Cow<'static, [u8]>>,
}

impl StartOptions {
    pub fn from_js(options: &JsValue) -> Result<Self, JsValue> {
        let get = |name: &str| Reflect::get(options, &JsValue::from_str(name));
        let request_ticket = get("requestTicket")?
            .dyn_into::<Function>()
            .map_err(|_| JsValue::from_str("start: requestTicket must be a function"))?;
        let port = get("port")?
            .as_f64()
            .filter(|port| port.fract() == 0.0 && (1.0..=65535.0).contains(port))
            .ok_or_else(|| JsValue::from_str("start: port must be a port number"))?;
        Ok(Self {
            request_ticket,
            session_close_code: get("sessionCloseCode")?.dyn_into::<Function>().ok(),
            certificate_hash: get("certificateHash")?.as_string(),
            port: port as u16,
            datagrams: get("datagrams")?.as_string(),
            rtt_ms: get("rttMs")?.as_f64(),
            token_wait_ms: get("tokenWaitMs")?.as_f64().unwrap_or(0.0),
            #[cfg(feature = "multithreaded")]
            worker_script_url: get("workerScriptUrl")?.as_string(),
            fonts: fonts_from_js(&get("fonts")?)?,
        })
    }

    /// The font files, to give to the text system once.
    pub fn take_fonts(&mut self) -> Vec<Cow<'static, [u8]>> {
        std::mem::take(&mut self.fonts)
    }

    #[cfg(feature = "multithreaded")]
    pub fn worker_script_url(&self) -> Option<&str> {
        self.worker_script_url.as_deref()
    }

    fn preflight_summary(&self) -> Option<gpui::SharedString> {
        let rtt_ms = self.rtt_ms?;
        let via = match self.datagrams.as_deref() {
            Some("available") => "over datagrams",
            _ => "on a stream",
        };
        Some(format!("RTT {rtt_ms:.1} ms {via}").into())
    }
}

/// The font files that the page passes to `start`: an array of `ArrayBuffer`s, copied into the
/// module's memory.
fn fonts_from_js(fonts: &JsValue) -> Result<Vec<Cow<'static, [u8]>>, JsValue> {
    let fonts = fonts
        .dyn_ref::<Array>()
        .ok_or_else(|| JsValue::from_str("start: fonts must be an array of font files"))?;
    Ok(fonts
        .iter()
        .map(|font| Cow::Owned(Uint8Array::new(&font).to_vec()))
        .collect())
}

/// Keeps the session alive for the life of the page.
struct ActiveSession {
    _client: Entity<RemoteClient>,
    _subscriptions: Vec<Subscription>,
}

impl Global for ActiveSession {}

/// Connects to the server of the page, and returns the connection that the status bar shows.
pub fn connect(options: StartOptions, cx: &mut App) -> Entity<ServerConnection> {
    let host = web_sys::window()
        .and_then(|window| window.location().hostname().ok())
        .unwrap_or_default();
    let url = format!("https://{host}:{}", options.port);
    let connection =
        cx.new(|_| ServerConnection::new(host_and_port(&url), options.preflight_summary()));
    let token_wait_ms = options.token_wait_ms;
    publish(&connection.read(cx).snapshot(), None);
    let mut announced = false;
    cx.observe(&connection, move |connection, cx| {
        let connection = connection.read(cx);
        let snapshot = connection.snapshot();
        let connected_ms =
            (snapshot.connection == "connected" && !announced).then(|| elapsed_ms(token_wait_ms));
        publish(&snapshot, connected_ms);
        if let Some(connected_ms) = connected_ms {
            crate::mark_startup("zed:connected");
            announced = true;
            web_sys::console::info_1(&JsValue::from_str(&format!(
                "[zed] {} ({} entries) in {connected_ms:.0} ms",
                connection.summary(),
                snapshot.entries
            )));
        }
    })
    .detach();

    release_channel::init(Version::new(0, 0, 0), cx);
    cx.set_global(WebClientPage::new(
        options.request_ticket,
        options.session_close_code,
    ));
    let connection_options = WebTransportConnectionOptions::new(&url, options.certificate_hash);
    let session = connection.clone();
    cx.spawn(async move |cx| {
        let result = match connection_options {
            Ok(options) => open(options, session.clone(), cx).await,
            Err(error) => Err((FailureKind::SessionFailed, error)),
        };
        if let Err((kind, error)) = result {
            let message = format!("{error:#}");
            web_sys::console::error_1(&JsValue::from_str(&format!(
                "[zed] {}: {message}",
                kind.as_str()
            )));
            session.update(cx, |session, cx| session.fail(kind, message.into(), cx));
        }
    })
    .detach();
    connection
}

async fn open(
    options: WebTransportConnectionOptions,
    connection: Entity<ServerConnection>,
    cx: &mut AsyncApp,
) -> Result<(), (FailureKind, anyhow::Error)> {
    let delegate: Arc<dyn RemoteClientDelegate> = Arc::new(Delegate {
        connection: connection.downgrade(),
    });
    let remote_connection = remote::connect(
        RemoteConnectionOptions::WebTransport(options),
        delegate.clone(),
        cx,
    )
    .await
    .map_err(|error| (FailureKind::TicketRefused, error))?;

    // Dropping the sender would cancel the connection.
    let (_cancel_tx, cancel_rx) = oneshot::channel();
    let identifier = ConnectionIdentifier::Browser(browser_identifier());
    let client = cx
        .update(|cx| RemoteClient::new(identifier, remote_connection, cancel_rx, delegate, cx))
        .await
        .map_err(|error| {
            let taken_over = cx.update(|cx| {
                WebClientPage::last_close_reason(cx) == Some(SessionCloseReason::TakenOver)
            });
            let error = if taken_over {
                anyhow!("another client took over the server while this one connected")
            } else {
                error
            };
            (FailureKind::SessionFailed, error)
        })?
        .ok_or_else(|| {
            (
                FailureKind::SessionFailed,
                anyhow!("the connection was cancelled"),
            )
        })?;
    crate::mark_startup("zed:session");
    connection.update(cx, |connection, cx| connection.set_link(Link::Up, cx));

    let proto_client = cx.update(|cx| {
        let subscriptions = vec![
            cx.observe(&client, {
                let connection = connection.downgrade();
                move |client, cx| {
                    let link = match client.read(cx).connection_state() {
                        ConnectionState::Connected => Link::Up,
                        ConnectionState::Connecting => Link::Connecting,
                        ConnectionState::HeartbeatMissed
                        | ConnectionState::Reconnecting
                        | ConnectionState::Disconnected => Link::Reconnecting,
                    };
                    connection
                        .update(cx, |connection, cx| connection.set_link(link, cx))
                        .log_err();
                }
            }),
            cx.subscribe(&client, {
                let connection = connection.downgrade();
                move |_, event, cx| {
                    if let RemoteClientEvent::Disconnected { server_not_running } = event {
                        let message = if *server_not_running {
                            "the project server is no longer running: reload the page"
                        } else if WebClientPage::last_close_reason(cx)
                            == Some(SessionCloseReason::TakenOver)
                        {
                            "another client took over the server: reload the page to take it back"
                        } else {
                            "the connection to the server was lost: reload the page"
                        };
                        connection
                            .update(cx, |connection, cx| {
                                connection.fail(FailureKind::Disconnected, message.into(), cx)
                            })
                            .log_err();
                    }
                }
            }),
        ];
        let proto_client = client.read(cx).proto_client();
        cx.set_global(ActiveSession {
            _client: client.clone(),
            _subscriptions: subscriptions,
        });
        proto_client
    });

    proto_client.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &connection);
    proto_client.add_entity_request_handler(handle_allocate_worktree_id);
    proto_client.add_entity_message_handler(handle_update_worktree);
    proto_client.add_entity_request_handler(handle_update_project);
    proto_client.add_entity_message_handler(handle_external_agents_updated);
    let workspace = cx
        .update(|cx| WebClientPage::workspace(cx))
        .context("the server did not report its workspace")
        .map_err(|error| (FailureKind::SessionFailed, error))?;
    let response = proto_client
        .request(proto::AddWorktree {
            path: workspace,
            project_id: REMOTE_SERVER_PROJECT_ID,
            visible: true,
        })
        .await
        .context("adding the workspace as a worktree")
        .map_err(|error| (FailureKind::SessionFailed, error))?;
    crate::mark_startup("zed:worktree");
    log::info!(
        "worktree {} added: {}",
        response.worktree_id,
        response.canonicalized_path
    );
    Ok(())
}

async fn handle_allocate_worktree_id(
    connection: Entity<ServerConnection>,
    _: TypedEnvelope<proto::AllocateWorktreeId>,
    mut cx: AsyncApp,
) -> Result<proto::AllocateWorktreeIdResponse> {
    let worktree_id = connection.update(&mut cx, |connection, _| connection.allocate_worktree_id());
    Ok(proto::AllocateWorktreeIdResponse { worktree_id })
}

async fn handle_update_worktree(
    connection: Entity<ServerConnection>,
    envelope: TypedEnvelope<proto::UpdateWorktree>,
    mut cx: AsyncApp,
) -> Result<()> {
    let update = envelope.payload;
    connection.update(&mut cx, |connection, cx| {
        connection.update_worktree(
            update.worktree_id,
            update.root_name.into(),
            update
                .updated_entries
                .iter()
                .map(|entry| (entry.id, entry.is_dir)),
            update.removed_entries.iter().copied(),
            update.is_last_update,
            cx,
        )
    });
    Ok(())
}

/// The project's worktrees and agents only matter to a project, which the web client does not
/// have yet. Answered all the same: an unhandled message is logged as an error.
async fn handle_update_project(
    _: Entity<ServerConnection>,
    _: TypedEnvelope<proto::UpdateProject>,
    _: AsyncApp,
) -> Result<proto::Ack> {
    Ok(proto::Ack {})
}

async fn handle_external_agents_updated(
    _: Entity<ServerConnection>,
    _: TypedEnvelope<proto::ExternalAgentsUpdated>,
    _: AsyncApp,
) -> Result<()> {
    Ok(())
}

/// Reports the connection's progress in the status bar.
struct Delegate {
    connection: WeakEntity<ServerConnection>,
}

impl RemoteClientDelegate for Delegate {
    fn get_download_url(
        &self,
        _platform: RemotePlatform,
        _release_channel: ReleaseChannel,
        _version: Option<Version>,
        _cx: &mut AsyncApp,
    ) -> Task<Result<Option<String>>> {
        Task::ready(Ok(None))
    }

    fn download_server_binary_locally(
        &self,
        _platform: RemotePlatform,
        _release_channel: ReleaseChannel,
        _version: Option<Version>,
        _cx: &mut AsyncApp,
    ) -> Task<Result<PathBuf>> {
        Task::ready(Err(anyhow!(
            "the web client connects to a running server, it does not install one"
        )))
    }

    fn set_status(&self, status: Option<&str>, cx: &mut AsyncApp) {
        let status = status.map(|status| status.to_string().into());
        self.connection
            .update(cx, |connection, cx| connection.set_progress(status, cx))
            .log_err();
    }
}

/// The session identifier of this browser: random, and kept in `localStorage`, which the tabs of
/// a browser profile share for the server's origin.
///
/// It names the client in the server's logs, not the project server: the server runs one
/// project server for its workspace, which outlives its clients. Every page load joins it as a
/// new client (`reconnect=0`) and finds it warm, language servers running; resuming the session
/// of the previous page would replay messages meant for that page. The connection adds a nonce
/// of its own to the identifier, so that the server tells two tabs apart: a second tab takes the
/// session over, and the first one stops rather than resume a session that is no longer its own.
fn browser_identifier() -> u32 {
    let storage = web_sys::window().and_then(|window| window.local_storage().ok().flatten());
    let stored = storage
        .as_ref()
        .and_then(|storage| storage.get_item(IDENTIFIER_KEY).ok().flatten())
        .and_then(|value| u32::from_str_radix(&value, 16).ok());
    if let Some(identifier) = stored {
        return identifier;
    }
    let identifier = random_u32();
    if let Some(storage) = storage
        && let Err(error) = storage.set_item(IDENTIFIER_KEY, &format!("{identifier:08x}"))
    {
        log::warn!("cannot keep the session identifier of this browser: {error:?}");
    }
    identifier
}

fn random_u32() -> u32 {
    let mut bytes = [0; 4];
    let filled = web_sys::window()
        .and_then(|window| window.crypto().ok())
        .is_some_and(|crypto| crypto.get_random_values_with_u8_array(&mut bytes).is_ok());
    if filled {
        u32::from_le_bytes(bytes)
    } else {
        // Not a secret: the ticket is what grants access, the identifier only names the
        // project server.
        (js_sys::Math::random() * f64::from(u32::MAX)) as u32
    }
}

fn host_and_port(url: &str) -> String {
    url.strip_prefix("https://").unwrap_or(url).to_string()
}

fn elapsed_ms(token_wait_ms: f64) -> f64 {
    let now = web_sys::window()
        .and_then(|window| window.performance())
        .map(|performance| performance.now())
        .unwrap_or_default();
    now - token_wait_ms
}

/// Mirrors the connection in the data attributes of `#status`, for tests: the text is drawn
/// in the canvas, which they cannot read.
fn publish(snapshot: &Snapshot, connected_ms: Option<f64>) {
    let Some(status) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.get_element_by_id("status"))
    else {
        return;
    };
    let entries = snapshot.entries.to_string();
    let files = snapshot.files.to_string();
    let connected_ms = connected_ms.map(|milliseconds| format!("{milliseconds:.0}"));
    let attributes = [
        ("data-connection", Some(snapshot.connection)),
        ("data-worktree", snapshot.worktree.as_deref()),
        ("data-entries", Some(entries.as_str())),
        ("data-files", Some(files.as_str())),
        (
            "data-connection-error",
            snapshot.failure.as_ref().map(|(kind, _)| kind.as_str()),
        ),
        (
            "data-connection-message",
            snapshot
                .failure
                .as_ref()
                .map(|(_, message)| message.as_ref()),
        ),
    ];
    for (name, value) in attributes {
        let result = match value {
            Some(value) => status.set_attribute(name, value),
            None => status.remove_attribute(name),
        };
        if let Err(error) = result {
            log::warn!("cannot set {name} on #status: {error:?}");
        }
    }
    if let Some(connected_ms) = connected_ms
        && let Err(error) = status.set_attribute("data-connected-ms", &connected_ms)
    {
        log::warn!("cannot set data-connected-ms on #status: {error:?}");
    }
}
