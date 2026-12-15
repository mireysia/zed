//! The web client's connection to its server, as the status bar shows it.
//!
//! The session opens a remote project on the server's workspace. This model holds what the
//! status bar draws, the state of the workspace's worktree included, and hands the project to the
//! window. On wasm, the `session` module drives it and mirrors it in the page, where tests read it.

use gpui::{Entity, SharedString};
use project::{Project, Worktree};
use theme::ActiveTheme;
use ui::{Indicator, prelude::*};

use crate::{
    editor_pane::EditorPane,
    file_search::FileSearch,
    gallery::Gallery,
    project_panel::{OpenFile, ProjectPanel},
    trust::WorktreeTrust,
};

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

/// What the web client's window shows above the status bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    /// The project: its tree, a file search, and the files that the user opens.
    Project,
    /// The gallery of Zed's components, themes and fonts.
    Gallery,
}

/// The web client's window: the project or the gallery, and the connection in a status bar.
pub struct WebClientWindow {
    view: View,
    gallery: Option<Entity<Gallery>>,
    connection: Option<Entity<ServerConnection>>,
    panel: Option<Entity<ProjectPanel>>,
    search: Option<Entity<FileSearch>>,
    editors: Option<Entity<EditorPane>>,
    trust: Option<Entity<WorktreeTrust>>,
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
                    this.show_project(&connection, window, cx)
                })
            })
            .collect();
        Self {
            view,
            gallery,
            connection,
            panel: None,
            search: None,
            editors: None,
            trust: None,
            _subscriptions: subscriptions,
        }
    }

    fn show_project(
        &mut self,
        connection: &Entity<ServerConnection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.view != View::Project || self.panel.is_some() {
            return;
        }
        let Some((project, worktree)) = connection.read(cx).project().cloned() else {
            return;
        };
        let panel = cx.new(|cx| ProjectPanel::new(worktree.clone(), cx));
        let search = cx.new(|cx| FileSearch::new(project.clone(), window, cx));
        let editors = cx.new(|_| EditorPane::new(project.clone()));
        let trust = cx.new(|cx| WorktreeTrust::new(project, worktree, cx));
        search.update(cx, |search, cx| search.focus(window, cx));
        let open = |this: &mut Self,
                    OpenFile(path): &OpenFile,
                    window: &mut Window,
                    cx: &mut Context<Self>| {
            if let Some(editors) = &this.editors {
                editors.update(cx, |editors, cx| editors.open(path.clone(), window, cx));
            }
        };
        self._subscriptions.extend([
            cx.subscribe_in(&panel, window, move |this, _, event, window, cx| {
                open(this, event, window, cx)
            }),
            cx.subscribe_in(&search, window, move |this, _, event, window, cx| {
                open(this, event, window, cx)
            }),
            // For the dialog that asks for trust, drawn over the window.
            cx.observe(&trust, |_, _, cx| cx.notify()),
        ]);
        self.panel = Some(panel);
        self.search = Some(search);
        self.editors = Some(editors);
        self.trust = Some(trust);
        cx.notify();
    }
}

impl Render for WebClientWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let trust_dialog = self
            .trust
            .as_ref()
            .and_then(|trust| trust.update(cx, |trust, cx| trust.dialog(cx)));
        let colors = cx.theme().colors();
        let main = match self.view {
            View::Gallery => div()
                .size_full()
                .children(self.gallery.clone())
                .into_any_element(),
            View::Project => h_flex()
                .size_full()
                .child(
                    div()
                        .id("project-panel-container")
                        .w(px(320.))
                        .h_full()
                        .flex_none()
                        .border_r_1()
                        .border_color(colors.border)
                        .bg(colors.panel_background)
                        .children(self.panel.clone()),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .bg(colors.editor_background)
                        .children(self.search.clone())
                        .child(
                            div()
                                .flex_1()
                                .min_h_0()
                                .w_full()
                                .children(self.editors.clone()),
                        ),
                )
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .relative()
            .child(div().flex_1().min_h_0().w_full().child(main))
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .bg(colors.status_bar_background)
                    .child(div().flex_1().min_w_0().children(self.connection.clone()))
                    .children(self.trust.clone()),
            )
            .when_some(trust_dialog, |this, dialog| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(gpui::black().opacity(0.3))
                        .child(dialog),
                )
            })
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
