//! The web client's connection to its server, as the status bar shows it.
//!
//! Until the web client has a project, it adds the server's workspace as a worktree and counts
//! its entries, like `zed-web-server debug-client handshake`. This model holds what the status
//! bar draws. On wasm, the `session` module drives it and mirrors it in the page, where tests
//! read it.

use std::collections::HashMap;

use gpui::{Entity, SharedString};
use theme::ActiveTheme;
use ui::{Indicator, prelude::*};

use crate::gallery::Gallery;

/// Why the connection failed, as the page reports it in `data-connection-error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// The page got no session ticket from the server.
    TicketRefused,
    /// The session did not open, or the server did not start in it.
    SessionFailed,
    /// The session ended, and reconnecting failed.
    Disconnected,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TicketRefused => "ticket-refused",
            Self::SessionFailed => "session-failed",
            Self::Disconnected => "disconnected",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::TicketRefused => "Ticket refused",
            Self::SessionFailed => "Session refused",
            Self::Disconnected => "Disconnected",
        }
    }
}

/// The state of the session itself, apart from the worktree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Connecting,
    Up,
    Reconnecting,
}

pub struct ServerConnection {
    server: SharedString,
    link: Link,
    /// What the connection is doing while it connects.
    progress: Option<SharedString>,
    failure: Option<(FailureKind, SharedString)>,
    worktree: Option<WorktreeEntries>,
    next_worktree_id: u64,
    /// What the page's pre-test measured.
    preflight: Option<SharedString>,
}

struct WorktreeEntries {
    id: u64,
    root_name: SharedString,
    /// Whether each entry is a directory. An update can repeat an entry, which it then replaces.
    is_dir_by_id: HashMap<u64, bool>,
    scanned: bool,
}

/// The connection as the page exposes it to tests, in the data attributes of `#status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// `connecting`, `connected` once the session is up and the worktree scanned, or `failed`.
    pub connection: &'static str,
    pub worktree: Option<SharedString>,
    /// Files and directories, the worktree's root included.
    pub entries: usize,
    pub files: usize,
    pub failure: Option<(FailureKind, SharedString)>,
}

impl ServerConnection {
    pub fn new(server: impl Into<SharedString>, preflight: Option<SharedString>) -> Self {
        Self {
            server: server.into(),
            link: Link::Connecting,
            progress: None,
            failure: None,
            worktree: None,
            next_worktree_id: 1,
            preflight,
        }
    }

    pub fn set_progress(&mut self, progress: Option<SharedString>, cx: &mut Context<Self>) {
        self.progress = progress;
        cx.notify();
    }

    pub fn set_link(&mut self, link: Link, cx: &mut Context<Self>) {
        self.link = link;
        if link == Link::Up {
            self.progress = None;
        }
        cx.notify();
    }

    pub fn fail(&mut self, kind: FailureKind, message: SharedString, cx: &mut Context<Self>) {
        self.failure = Some((kind, message));
        cx.notify();
    }

    /// The client numbers the worktrees of a remote project, as the project would on desktop.
    pub fn allocate_worktree_id(&mut self) -> u64 {
        let id = self.next_worktree_id;
        self.next_worktree_id += 1;
        id
    }

    /// Applies an `UpdateWorktree` from the server: the entries it adds or changes, with
    /// whether they are directories, and the ids of those it removes. Only the first worktree
    /// counts, the one of the server's workspace.
    pub fn update_worktree(
        &mut self,
        worktree_id: u64,
        root_name: SharedString,
        updated: impl IntoIterator<Item = (u64, bool)>,
        removed: impl IntoIterator<Item = u64>,
        is_last_update: bool,
        cx: &mut Context<Self>,
    ) {
        let worktree = self.worktree.get_or_insert_with(|| WorktreeEntries {
            id: worktree_id,
            root_name: root_name.clone(),
            is_dir_by_id: HashMap::default(),
            scanned: false,
        });
        if worktree.id != worktree_id {
            return;
        }
        worktree.root_name = root_name;
        worktree.is_dir_by_id.extend(updated);
        for id in removed {
            worktree.is_dir_by_id.remove(&id);
        }
        worktree.scanned |= is_last_update;
        cx.notify();
    }

    pub fn snapshot(&self) -> Snapshot {
        let (entries, files) = self.counts();
        let connection = if self.failure.is_some() {
            "failed"
        } else if self.link == Link::Up && self.worktree.as_ref().is_some_and(|tree| tree.scanned) {
            "connected"
        } else {
            "connecting"
        };
        Snapshot {
            connection,
            worktree: self.worktree.as_ref().map(|tree| tree.root_name.clone()),
            entries,
            files,
            failure: self.failure.clone(),
        }
    }

    /// The line the status bar shows, and the console once connected.
    pub fn summary(&self) -> SharedString {
        let snapshot = self.snapshot();
        if let Some((kind, message)) = &snapshot.failure {
            return format!("{} — {}: {message}", kind.title(), self.server).into();
        }
        match (&snapshot.worktree, snapshot.connection) {
            (Some(worktree), "connected") => {
                format!("connected — worktree {worktree}, {} files", snapshot.files).into()
            }
            _ if self.link == Link::Reconnecting => {
                format!("Reconnecting to {}…", self.server).into()
            }
            (Some(worktree), _) => format!(
                "Scanning worktree {worktree} on {}: {} entries…",
                self.server, snapshot.entries
            )
            .into(),
            (None, _) => match &self.progress {
                Some(progress) => format!("Connecting to {}: {progress}…", self.server).into(),
                None => format!("Connecting to {}…", self.server).into(),
            },
        }
    }

    fn counts(&self) -> (usize, usize) {
        match &self.worktree {
            Some(worktree) => {
                let files = worktree
                    .is_dir_by_id
                    .values()
                    .filter(|is_dir| !**is_dir)
                    .count();
                (worktree.is_dir_by_id.len(), files)
            }
            None => (0, 0),
        }
    }
}

impl Render for ServerConnection {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_font = theme_settings::setup_ui_font(window, cx);
        let snapshot = self.snapshot();
        let (color, icon) = match snapshot.connection {
            "connected" => (Color::Success, IconName::Server),
            "failed" => (Color::Error, IconName::XCircle),
            _ => (Color::Warning, IconName::Server),
        };
        let details = match snapshot.connection {
            "connected" => {
                let mut details = format!("{} entries · {}", snapshot.entries, self.server);
                if let Some(preflight) = &self.preflight {
                    details.push_str(" · ");
                    details.push_str(preflight);
                }
                Some(details)
            }
            _ => None,
        };
        let colors = cx.theme().colors();

        h_flex()
            .id("connection-status")
            .w_full()
            .flex_none()
            .gap_2()
            .px_2()
            .py_1()
            .font(ui_font)
            .bg(colors.status_bar_background)
            .border_t_1()
            .border_color(colors.border)
            .child(Indicator::dot().color(color))
            .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
            .child(
                Label::new(self.summary())
                    .size(LabelSize::Small)
                    .color(if snapshot.connection == "failed" {
                        Color::Error
                    } else {
                        Color::Default
                    })
                    .truncate(),
            )
            .when_some(details, |this, details| {
                this.child(
                    Label::new(details)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
            })
    }
}

/// The web client's window: the gallery, and the connection in a status bar.
pub struct WebClientWindow {
    gallery: Entity<Gallery>,
    connection: Option<Entity<ServerConnection>>,
}

impl WebClientWindow {
    pub fn new(
        connection: Option<Entity<ServerConnection>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let gallery = cx.new(|cx| Gallery::new(window, cx));
        Self {
            gallery,
            connection,
        }
    }
}

impl Render for WebClientWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(self.gallery.clone()),
            )
            .children(self.connection.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn counts_the_entries_of_the_workspace_worktree(cx: &mut TestAppContext) {
        let connection = cx.new(|_| ServerConnection::new("127.0.0.1:4433", None));
        connection.update(cx, |connection, cx| {
            assert_eq!(connection.snapshot().connection, "connecting");
            assert_eq!(connection.allocate_worktree_id(), 1);
            connection.set_link(Link::Up, cx);
            // The root, `src` and `src/main.rs`, then `Cargo.toml`, with `src` repeated.
            connection.update_worktree(
                1,
                "repo".into(),
                [(1, true), (2, true), (3, false)],
                [],
                false,
                cx,
            );
            assert_eq!(connection.snapshot().connection, "connecting");
            assert_eq!(
                connection.summary(),
                "Scanning worktree repo on 127.0.0.1:4433: 3 entries…"
            );
            connection.update_worktree(1, "repo".into(), [(2, true), (4, false)], [], true, cx);
            // Another worktree does not count.
            connection.update_worktree(2, "other".into(), [(9, false)], [], true, cx);
            let snapshot = connection.snapshot();
            assert_eq!(snapshot.connection, "connected");
            assert_eq!(snapshot.worktree.as_deref(), Some("repo"));
            assert_eq!((snapshot.entries, snapshot.files), (4, 2));
            assert_eq!(connection.summary(), "connected — worktree repo, 2 files");

            connection.update_worktree(1, "repo".into(), [(5, false)], [3], true, cx);
            assert_eq!(
                (connection.snapshot().entries, connection.snapshot().files),
                (4, 2)
            );
        });
    }

    #[gpui::test]
    fn failures_and_reconnections_show(cx: &mut TestAppContext) {
        let connection = cx.new(|_| ServerConnection::new("127.0.0.1:4433", None));
        connection.update(cx, |connection, cx| {
            connection.set_progress(Some("Requesting a session ticket".into()), cx);
            assert_eq!(
                connection.summary(),
                "Connecting to 127.0.0.1:4433: Requesting a session ticket…"
            );
            connection.set_link(Link::Up, cx);
            connection.update_worktree(1, "repo".into(), [(1, true)], [], true, cx);
            connection.set_link(Link::Reconnecting, cx);
            assert_eq!(connection.snapshot().connection, "connecting");
            assert_eq!(connection.summary(), "Reconnecting to 127.0.0.1:4433…");
            connection.fail(FailureKind::Disconnected, "the session ended".into(), cx);
            let snapshot = connection.snapshot();
            assert_eq!(snapshot.connection, "failed");
            assert_eq!(
                snapshot.failure.map(|(kind, _)| kind),
                Some(FailureKind::Disconnected)
            );
            assert_eq!(
                connection.summary(),
                "Disconnected — 127.0.0.1:4433: the session ended"
            );
        });
    }

    #[gpui::test]
    fn the_status_bar_renders_every_state(cx: &mut TestAppContext) {
        cx.update(|cx| crate::init(cx).expect("the web client initializes"));
        let connection = cx.new(|_| {
            ServerConnection::new("127.0.0.1:4433", Some("RTT 0.4 ms over datagrams".into()))
        });
        let (_window, cx) = cx.add_window_view({
            let connection = connection.clone();
            |window, cx| WebClientWindow::new(Some(connection), window, cx)
        });
        let steps: [&dyn Fn(&mut ServerConnection, &mut Context<ServerConnection>); 4] = [
            &|connection, cx| connection.set_link(Link::Up, cx),
            &|connection, cx| {
                connection.update_worktree(1, "repo".into(), [(1, true)], [], false, cx)
            },
            &|connection, cx| {
                connection.update_worktree(1, "repo".into(), [(2, false)], [], true, cx)
            },
            &|connection, cx| connection.fail(FailureKind::SessionFailed, "refused".into(), cx),
        ];
        for step in steps {
            connection.update(cx, |connection, cx| step(connection, cx));
            cx.run_until_parked();
        }
        assert_eq!(
            connection.read_with(cx, |connection, _| connection.snapshot().connection),
            "failed"
        );
    }
}
