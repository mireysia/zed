//! The web client's connection to its server, as the status bar shows it.
//!
//! The session opens a remote project on the server's workspace. This model holds what the
//! status bar draws, the state of the workspace's worktree included, and hands the project to the
//! window, which then opens Zed's workspace on it. On wasm, the `session` module drives it and
//! mirrors it in the page, where tests read it.

use gpui::{Entity, SharedString};
use project::{Project, Worktree};
use theme::ActiveTheme;
use ui::{Indicator, prelude::*};
use workspace::{AppState, HideStatusItem, ItemHandle, StatusItemView};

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

/// The worktree of the server's workspace, as the client replicates it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    pub root_name: SharedString,
    /// Files and directories, the root included.
    pub entries: usize,
    pub files: usize,
    /// Whether the client has the whole first scan: the server's last update of it came.
    pub complete: bool,
}

pub struct ServerConnection {
    server: SharedString,
    link: Link,
    /// What the connection is doing while it connects.
    progress: Option<SharedString>,
    failure: Option<(FailureKind, SharedString)>,
    tree: Option<Tree>,
    project: Option<(Entity<Project>, Entity<Worktree>)>,
    /// What the page's pre-test measured.
    preflight: Option<SharedString>,
}

/// The connection as the page exposes it to tests, in the data attributes of `#status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// `connecting`, `connected` once the session is up and the worktree replicated, or
    /// `failed`.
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
            tree: None,
            project: None,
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

    /// The remote project, and the worktree of the server's workspace in it.
    pub fn set_project(
        &mut self,
        project: Entity<Project>,
        worktree: Entity<Worktree>,
        cx: &mut Context<Self>,
    ) {
        self.project = Some((project, worktree));
        cx.notify();
    }

    pub fn project(&self) -> Option<&(Entity<Project>, Entity<Worktree>)> {
        self.project.as_ref()
    }

    pub fn tree_complete(&self) -> bool {
        self.tree.as_ref().is_some_and(|tree| tree.complete)
    }

    pub fn set_tree(&mut self, tree: Tree, cx: &mut Context<Self>) {
        if self.tree.as_ref() != Some(&tree) {
            self.tree = Some(tree);
            cx.notify();
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let connection = if self.failure.is_some() {
            "failed"
        } else if self.link == Link::Up && self.tree.as_ref().is_some_and(|tree| tree.complete) {
            "connected"
        } else {
            "connecting"
        };
        Snapshot {
            connection,
            worktree: self.tree.as_ref().map(|tree| tree.root_name.clone()),
            entries: self.tree.as_ref().map_or(0, |tree| tree.entries),
            files: self.tree.as_ref().map_or(0, |tree| tree.files),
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
                "Replicating worktree {worktree} from {}: {} entries…",
                self.server, snapshot.entries
            )
            .into(),
            (None, _) => match &self.progress {
                Some(progress) => format!("Connecting to {}: {progress}…", self.server).into(),
                None => format!("Connecting to {}…", self.server).into(),
            },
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
        // An item of the status bar, laid out like Zed's own: the bar, or the window before the
        // workspace, draws the background and the border.
        h_flex()
            .id("connection-status")
            .min_w_0()
            .gap_1p5()
            .font(ui_font)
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

impl StatusItemView for ServerConnection {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    // The connection to the server: what the client is, not a preference to hide.
    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}

/// What the web client's window shows until Zed's workspace replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    /// The project: the connection's progress, then Zed's workspace on the remote project.
    Project,
    /// The gallery of Zed's components, themes and fonts.
    Gallery,
}

/// The web client's window while it connects, or the gallery, with the connection in a status
/// bar. Once the project is there, Zed's workspace replaces it as the window's root.
pub struct WebClientWindow {
    view: View,
    gallery: Option<Entity<Gallery>>,
    connection: Option<Entity<ServerConnection>>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl WebClientWindow {
    pub fn new(
        view: View,
        connection: Option<Entity<ServerConnection>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let gallery = (view == View::Gallery).then(|| cx.new(|cx| Gallery::new(window, cx)));
        let subscriptions = connection
            .iter()
            .map(|connection| {
                cx.observe_in(connection, window, |this, connection, window, cx| {
                    this.open_workspace(&connection, window, cx)
                })
            })
            .collect();
        Self {
            view,
            gallery,
            connection,
            _subscriptions: subscriptions,
        }
    }

    fn open_workspace(
        &mut self,
        connection: &Entity<ServerConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.view != View::Project {
            return;
        }
        let Some((project, worktree)) = connection.read(cx).project().cloned() else {
            return;
        };
        let Some(app_state) = AppState::try_global(cx) else {
            log::error!("the project opened before the app state was set");
            return;
        };
        // Once: the workspace replaces this window's root.
        self._subscriptions.clear();
        crate::workspace_client::open(connection.clone(), project, worktree, app_state, window, cx);
    }
}

impl Render for WebClientWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let main = match self.view {
            View::Gallery => div()
                .size_full()
                .children(self.gallery.clone())
                .into_any_element(),
            View::Project => div()
                .size_full()
                .bg(colors.editor_background)
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(div().flex_1().min_h_0().w_full().child(main))
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .bg(colors.status_bar_background)
                    .border_t_1()
                    .border_color(colors.border)
                    .child(div().flex_1().min_w_0().children(self.connection.clone())),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn tree(entries: usize, files: usize, complete: bool) -> Tree {
        Tree {
            root_name: "repo".into(),
            entries,
            files,
            complete,
        }
    }

    #[gpui::test]
    fn the_worktree_replication_drives_the_status(cx: &mut TestAppContext) {
        let connection = cx.new(|_| ServerConnection::new("127.0.0.1:4433", None));
        connection.update(cx, |connection, cx| {
            assert_eq!(connection.snapshot().connection, "connecting");
            connection.set_link(Link::Up, cx);
            connection.set_tree(tree(3, 1, false), cx);
            assert_eq!(connection.snapshot().connection, "connecting");
            assert_eq!(
                connection.summary(),
                "Replicating worktree repo from 127.0.0.1:4433: 3 entries…"
            );
            connection.set_tree(tree(4, 2, true), cx);
            let snapshot = connection.snapshot();
            assert_eq!(snapshot.connection, "connected");
            assert_eq!(snapshot.worktree.as_deref(), Some("repo"));
            assert_eq!((snapshot.entries, snapshot.files), (4, 2));
            assert_eq!(connection.summary(), "connected — worktree repo, 2 files");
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
            connection.set_tree(tree(1, 0, true), cx);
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
            |window, cx| WebClientWindow::new(View::Gallery, Some(connection), window, cx)
        });
        let steps: [&dyn Fn(&mut ServerConnection, &mut Context<ServerConnection>); 4] = [
            &|connection, cx| connection.set_link(Link::Up, cx),
            &|connection, cx| connection.set_tree(tree(1, 0, false), cx),
            &|connection, cx| connection.set_tree(tree(2, 1, true), cx),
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
