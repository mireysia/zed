//! Zed's workspace in the browser, on the remote project, as desktop opens one: a multi-workspace
//! window whose workspace has its panes and tabs, its docks with the project panel and the
//! terminal panel, the file finder, and the status bar, where the connection and the restricted
//! mode show. The terminals run on the server, in its process server.
//!
//! It replaces the window that showed the connection's progress, once the project has the
//! server's worktree. The page's timeline gets `zed:workspace-ready` once the workspace shows
//! the project panel.

use std::sync::Arc;

use gpui::{Entity, Global};
use project::{Project, Worktree};
use project_panel::ProjectPanel;
use terminal_view::terminal_panel::TerminalPanel;
use ui::prelude::*;
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::{
    connection::ServerConnection, page, trust::WorktreeTrust,
    workspace_reflection::WorkspaceReflection,
};

/// Keeps what the workspace's window needs for the life of the page.
struct WebClientWorkspace {
    _reflection: Entity<WorkspaceReflection>,
}

impl Global for WebClientWorkspace {}

/// Replaces the root of `window` with Zed's workspace on `project`, after the current update.
pub fn open(
    connection: Entity<ServerConnection>,
    project: Entity<Project>,
    worktree: Entity<Worktree>,
    app_state: Arc<AppState>,
    window: &mut Window,
    cx: &mut App,
) {
    window.defer(cx, move |window, cx| {
        let multi_workspace = window.replace_root(cx, |window, cx| {
            let workspace =
                cx.new(|cx| Workspace::new(None, project.clone(), app_state, window, cx));
            MultiWorkspace::new(workspace, window, cx)
        });
        let workspace = multi_workspace.read(cx).workspace().clone();
        set_up(&workspace, connection, project, worktree, window, cx);
    });
}

fn set_up(
    workspace: &Entity<Workspace>,
    connection: Entity<ServerConnection>,
    project: Entity<Project>,
    worktree: Entity<Worktree>,
    window: &mut Window,
    cx: &mut App,
) {
    let trust = cx.new(|cx| WorktreeTrust::new(workspace, project, worktree, cx));
    let reflection = cx.new(|cx| WorkspaceReflection::new(workspace, window, cx));
    cx.set_global(WebClientWorkspace {
        _reflection: reflection,
    });
    workspace.update(cx, |workspace, cx| {
        workspace.status_bar().update(cx, |status_bar, cx| {
            status_bar.add_left_item(connection, window, cx);
            status_bar.add_right_item(trust, window, cx);
        });
    });

    let load_project_panel = ProjectPanel::load(workspace.downgrade(), window.to_async(cx));
    let load_terminal_panel = TerminalPanel::load(workspace.downgrade(), window.to_async(cx));
    let workspace = workspace.downgrade();
    window
        .spawn(cx, async move |cx| {
            let project_panel = load_project_panel.await?;
            let terminal_panel = load_terminal_panel.await?;
            workspace.update_in(cx, |workspace, window, cx| {
                workspace.add_panel(project_panel, window, cx);
                workspace.add_panel(terminal_panel, window, cx);
                workspace.open_panel::<ProjectPanel>(window, cx);
            })?;
            page::mark("zed:workspace-ready");
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}
