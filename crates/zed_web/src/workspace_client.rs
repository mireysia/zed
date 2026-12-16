//! Zed's workspace in the browser, on the remote project, as desktop opens one: a multi-workspace
//! window whose workspace has its panes and tabs, its docks with the project panel and the
//! terminal panel, the file finder, and the status bar, where the connection and the restricted
//! mode show. The terminals run on the server, in its process server.
//!
//! It replaces the window that showed the connection's progress, once the project has the
//! server's worktree, and asks whether to trust a restricted project. The page's timeline gets
//! `zed:workspace-ready` once the workspace shows the project panel.

use std::sync::Arc;

use gpui::{Entity, Global};
use language_tools::lsp_button::{self, LspButton};
use project::{Project, Worktree};
use project_panel::ProjectPanel;
use terminal_view::terminal_panel::TerminalPanel;
use ui::{PopoverMenuHandle, prelude::*};
use workspace::{AppState, MultiWorkspace, Workspace};

use crate::{
    connection::ServerConnection, page, trust::WorktreeTrust,
    workspace_reflection::WorkspaceReflection,
};

/// Keeps what the workspace's window needs for the life of the page.
struct WebClientWorkspace {
    _reflection: Option<Entity<WorkspaceReflection>>,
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
    // Only for the tests and the benches, which ask for it (`page::reflections_requested`).
    let reflection = page::reflections_requested()
        .then(|| cx.new(|cx| WorkspaceReflection::new(workspace, window, cx)));
    cx.set_global(WebClientWorkspace {
        _reflection: reflection,
    });
    workspace.update(cx, |workspace, cx| {
        add_status_items(workspace, connection, trust, window, cx)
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
                // Asks whether to trust a restricted project, as desktop does once it opens one:
                // until then, the server starts no language server for it.
                workspace.show_worktree_trust_security_modal(false, window, cx);
            })?;
            page::mark("zed:workspace-ready");
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

/// The status bar of desktop's workspace, less what the web client doesn't have (git, edit
/// predictions, toolchains, images), with the connection last on the left and the restricted
/// mode last on the right.
fn add_status_items(
    workspace: &mut Workspace,
    connection: Entity<ServerConnection>,
    trust: Entity<WorktreeTrust>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let search_button = cx.new(|_| search::search_status_button::SearchButton::new());
    let lsp_button_menu_handle = PopoverMenuHandle::default();
    let lsp_button =
        cx.new(|cx| LspButton::new(workspace, lsp_button_menu_handle.clone(), window, cx));
    workspace.register_action(move |_, _: &lsp_button::ToggleMenu, window, cx| {
        lsp_button_menu_handle.toggle(window, cx);
    });
    let diagnostic_summary =
        cx.new(|cx| diagnostics::items::DiagnosticIndicator::new(workspace, cx));
    let active_file_name = cx.new(|_| workspace::active_file_name::ActiveFileName::new());
    let activity_indicator = activity_indicator::ActivityIndicator::new(workspace, window, cx);
    let active_buffer_encoding =
        cx.new(|_| encoding_selector::ActiveBufferEncoding::new(workspace));
    let active_buffer_language =
        cx.new(|_| language_selector::ActiveBufferLanguage::new(workspace));
    let line_ending_indicator = cx.new(|_| line_ending_selector::LineEndingIndicator::default());
    let cursor_position = cx.new(|_| go_to_line::cursor_position::CursorPosition::new(workspace));
    let vim_mode_indicator = cx.new(|cx| vim::ModeIndicator::new(window, cx));
    let pending_keystrokes_indicator =
        cx.new(|cx| which_key::PendingKeystrokesIndicator::new(window, cx));
    workspace.status_bar().update(cx, |status_bar, cx| {
        status_bar.add_left_item(search_button, window, cx);
        status_bar.add_left_item(lsp_button, window, cx);
        status_bar.add_left_item(diagnostic_summary, window, cx);
        status_bar.add_left_item(active_file_name, window, cx);
        status_bar.add_left_item(activity_indicator, window, cx);
        status_bar.add_left_item(connection, window, cx);
        status_bar.add_right_item(trust, window, cx);
        status_bar.add_right_item(active_buffer_encoding, window, cx);
        status_bar.add_right_item(active_buffer_language, window, cx);
        status_bar.add_right_item(line_ending_indicator, window, cx);
        status_bar.add_right_item(cursor_position, window, cx);
        // Last, so that they stay leftmost and change without moving the other items.
        status_bar.add_right_item(vim_mode_indicator, window, cx);
        status_bar.add_right_item(pending_keystrokes_indicator, window, cx);
    });
}
