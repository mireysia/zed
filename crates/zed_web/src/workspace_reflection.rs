//! What the workspace shows, reflected in the page for tests, which can't read the canvas, a
//! little after it changes, so that the reflection stays out of the frames that typing draws:
//!
//! - the active editor (`#editor`, `#editor-lines`, `#editor-completions`,
//!   `#editor-diagnostics`), as in E17;
//! - the panes and their tabs (`#workspace-panes`);
//! - the rows that the project panel drew (`#project-panel-rows`);
//! - the file finder's query and matches (`#file-search-results`), while it is open;
//! - the active terminal of the terminal panel (`#terminal`): the lines it shows, its cursor.
//!
//! The page's timeline gets `zed:buffer-opened` when an editor of a file is added to a pane, and
//! `zed:buffer-highlighted` once its colored text is drawn; `zed:terminal-output` when the
//! terminal gets output after a key typed in it, and `zed:terminal-drawn` once it is drawn, which
//! time the echo of a key; `zed:terminal-watch` once the terminal shows the text that the page
//! watches for (`data-zed-terminal-watch` on its root element).

use std::{collections::HashMap, time::Duration};

use editor::{Editor, EditorEvent};
use file_finder::FileFinder;
use gpui::{Entity, EntityId, Focusable as _, Subscription, Task, WeakEntity};
use language::{Buffer, BufferEvent, LanguageAwareStyling, ParseStatus, Point};
use project_panel::ProjectPanel;
use settings::Settings as _;
use terminal::{Terminal, TerminalNotice};
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use theme_settings::ThemeSettings;
use ui::prelude::*;
use workspace::Workspace;

use crate::page;

/// How long the reflection waits after a change, so that a burst of keystrokes reflects once.
const REFLECTION_DELAY: Duration = Duration::from_millis(50);
/// How many reflections follow one another while the project panel drew no row yet: 5 s.
const PANEL_ROWS_RETRIES: u32 = 100;
/// The most lines that the reflection lists: more than a window shows.
const MAX_REFLECTED_LINES: usize = 200;

/// What the reflection keeps of an editor's buffer, for the timings it reports.
struct BufferTimes {
    /// When its editor was added to a pane, on the page's clock.
    opened_at: f64,
    /// How long from the opening to colored text, once drawn.
    first_highlight_ms: Option<f64>,
    /// When the last edit happened, until its reparse, and how long the last reparse took.
    edited_at: Option<f64>,
    last_reparse_ms: Option<f64>,
    _subscription: Subscription,
}

pub struct WorkspaceReflection {
    workspace: WeakEntity<Workspace>,
    active_editor: Option<(Entity<Editor>, Subscription)>,
    /// The project panel and the terminal panel, which notify themselves, not the workspace.
    panel: Option<(EntityId, Subscription)>,
    terminal_panel: Option<(EntityId, Subscription)>,
    /// The terminal panel's active terminal, and whether a key was typed in it since its last
    /// output.
    terminal: Option<(Entity<TerminalView>, Subscription)>,
    awaiting_terminal_output: bool,
    /// What the browser's policies last decided about a program's request, in any terminal.
    last_terminal_notice: Option<TerminalNotice>,
    /// Whether a check for the watched text waits for the terminal's next frames, and how many
    /// outputs came since it was scheduled.
    watch_check_pending: bool,
    outputs_since_watch_check: u64,
    /// Whether a reflection waits for the terminal to draw its latest output.
    reflection_after_draw_pending: bool,
    buffers: HashMap<EntityId, BufferTimes>,
    reflection: Option<Task<()>>,
    /// The reflections that followed one another while the project panel drew no row.
    panel_rows_retries: u32,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceReflection {
    pub fn new(workspace: &Entity<Workspace>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![
            cx.subscribe_in(workspace, window, |this, workspace, event, window, cx| {
                match event {
                    workspace::Event::ItemAdded { item } => {
                        if let Some(editor) = item.act_as::<Editor>(cx) {
                            this.editor_added(&editor, window, cx);
                        }
                    }
                    workspace::Event::ActiveItemChanged => {
                        this.follow_active_editor(workspace, window, cx)
                    }
                    workspace::Event::PanelAdded(_) | workspace::Event::ModalOpened => {
                        this.follow_panel(workspace, window, cx)
                    }
                    workspace::Event::ItemRemoved { .. }
                    | workspace::Event::PaneAdded(_)
                    | workspace::Event::PaneRemoved => {}
                    _ => return,
                }
                this.schedule_reflection(window, cx);
            }),
            // Panes, docks, the panel's rows and the finder's matches change the workspace's
            // rendering.
            cx.observe_in(workspace, window, |this, _, window, cx| {
                this.schedule_reflection(window, cx)
            }),
            // A question that a key opens or answers, such as whether to save a closing tab,
            // changes no entity that the reflection follows.
            cx.observe_keystrokes(|this, _, window, cx| {
                this.follow_terminal(window, cx);
                if let Some(workspace) = this.workspace.upgrade()
                    && let Some(panel) = workspace.read(cx).panel::<TerminalPanel>(cx)
                    && panel.focus_handle(cx).contains_focused(window, cx)
                {
                    this.awaiting_terminal_output = true;
                }
                this.schedule_reflection(window, cx)
            }),
        ];
        Self {
            workspace: workspace.downgrade(),
            active_editor: None,
            panel: None,
            terminal_panel: None,
            terminal: None,
            awaiting_terminal_output: false,
            last_terminal_notice: None,
            watch_check_pending: false,
            outputs_since_watch_check: 0,
            reflection_after_draw_pending: false,
            buffers: HashMap::new(),
            reflection: None,
            panel_rows_retries: 0,
            _subscriptions: subscriptions,
        }
    }

    fn editor_added(
        &mut self,
        editor: &Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
            return;
        };
        if self.buffers.contains_key(&buffer.entity_id()) {
            return;
        }
        page::mark("zed:buffer-opened");
        let opened_at = page::now_ms();
        let subscription = cx.subscribe_in(&buffer, window, |this, buffer, event, window, cx| {
            let now = page::now_ms();
            let Some(times) = this.buffers.get_mut(&buffer.entity_id()) else {
                return;
            };
            match event {
                BufferEvent::Edited { .. } => {
                    times.edited_at.get_or_insert(now);
                }
                BufferEvent::Reparsed => {
                    if let Some(edited_at) = times.edited_at.take() {
                        times.last_reparse_ms = Some(now - edited_at);
                    }
                    if times.first_highlight_ms.is_none() && is_highlighted(buffer, cx) {
                        let this = cx.entity().downgrade();
                        let buffer = buffer.downgrade();
                        // Once the editor drew the colored text.
                        window.on_next_frame(move |_, cx| mark_highlighted(&this, &buffer, cx));
                    }
                }
                BufferEvent::DiagnosticsUpdated | BufferEvent::LanguageChanged(_) => {}
                _ => return,
            }
            this.schedule_reflection(window, cx);
        });
        // A buffer that the project already had, or that parsed before this subscription, sends
        // no more `Reparsed`.
        if is_highlighted(&buffer, cx) {
            let this = cx.entity().downgrade();
            let weak_buffer = buffer.downgrade();
            window.on_next_frame(move |_, cx| mark_highlighted(&this, &weak_buffer, cx));
        }
        self.buffers.insert(
            buffer.entity_id(),
            BufferTimes {
                opened_at,
                first_highlight_ms: None,
                edited_at: None,
                last_reparse_ms: None,
                _subscription: subscription,
            },
        );
    }

    fn follow_panel(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(panel) = workspace.read(cx).panel::<ProjectPanel>(cx)
            && self.panel.as_ref().map(|(id, _)| *id) != Some(panel.entity_id())
        {
            let subscription = cx.observe_in(&panel, window, |this, _, window, cx| {
                this.schedule_reflection(window, cx)
            });
            self.panel = Some((panel.entity_id(), subscription));
        }
        if let Some(panel) = workspace.read(cx).panel::<TerminalPanel>(cx)
            && self.terminal_panel.as_ref().map(|(id, _)| *id) != Some(panel.entity_id())
        {
            // Its terminals come and go; the reflection follows the one it shows.
            let subscription = cx.observe_in(&panel, window, |this, _, window, cx| {
                this.follow_terminal(window, cx);
                this.schedule_reflection(window, cx)
            });
            self.terminal_panel = Some((panel.entity_id(), subscription));
        }
    }

    /// Follows the active terminal of the terminal panel, which may change with any key.
    fn follow_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = self
            .workspace
            .upgrade()
            .and_then(|workspace| active_terminal_view(&workspace, cx));
        if self.terminal.as_ref().map(|(view, _)| view) == view.as_ref() {
            return;
        }
        self.terminal = view.map(|view| {
            let subscription = cx.subscribe_in(&view, window, |this, _, event, window, cx| {
                match event {
                    terminal::Event::Wakeup => {
                        if std::mem::take(&mut this.awaiting_terminal_output) {
                            page::mark("zed:terminal-output");
                            window.on_next_frame(|_, _| page::mark("zed:terminal-drawn"));
                        }
                        this.outputs_since_watch_check += 1;
                        if page::watched_terminal_text().is_some() && !this.watch_check_pending {
                            this.schedule_watch_check(window, cx);
                        }
                        if !this.reflection_after_draw_pending {
                            this.schedule_reflection_after_draw(window, cx);
                        }
                    }
                    terminal::Event::Notice(notice) => {
                        this.last_terminal_notice = Some(notice.clone());
                    }
                    _ => return,
                }
                this.schedule_reflection(window, cx);
            });
            (view, subscription)
        });
    }

    /// Reflects the terminal once it drew its output: it takes the content that it shows when it
    /// draws, after the output's event, and a frame may take longer than the reflection's delay.
    fn schedule_reflection_after_draw(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reflection_after_draw_pending = true;
        let this = cx.entity().downgrade();
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| {
                this.update(cx, |this, cx| {
                    this.reflection_after_draw_pending = false;
                    this.schedule_reflection(window, cx);
                })
                .ok();
            })
        });
    }

    /// Looks for the watched text once the terminal drew its output: the terminal takes its
    /// content when it draws, after the output's event.
    fn schedule_watch_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.watch_check_pending = true;
        self.outputs_since_watch_check = 0;
        let this = cx.entity().downgrade();
        window.on_next_frame(move |window, _| {
            window.on_next_frame(move |window, cx| {
                this.update(cx, |this, cx| this.check_watched_text(window, cx))
                    .ok();
            })
        });
    }

    fn check_watched_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.watch_check_pending = false;
        let Some(watched) = page::watched_terminal_text() else {
            return;
        };
        let shown = self.terminal.as_ref().is_some_and(|(view, _)| {
            terminal_lines(view.read(cx).terminal().read(cx))
                .iter()
                .any(|line| line.contains(&watched))
        });
        if shown {
            page::clear_watched_terminal_text();
            page::mark("zed:terminal-watch");
        } else if self.outputs_since_watch_check > 0 {
            self.schedule_watch_check(window, cx);
        }
    }

    fn follow_active_editor(
        &mut self,
        workspace: &Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = workspace.read(cx).active_item_as::<Editor>(cx);
        if self.active_editor.as_ref().map(|(active, _)| active) == editor.as_ref() {
            return;
        }
        self.active_editor = editor.map(|editor| {
            let subscription =
                cx.subscribe_in(&editor, window, |this, _, event, window, cx| match event {
                    EditorEvent::Edited { .. }
                    | EditorEvent::SelectionsChanged { .. }
                    | EditorEvent::ScrollPositionChanged { .. }
                    | EditorEvent::DirtyChanged
                    | EditorEvent::Saved => this.schedule_reflection(window, cx),
                    _ => {}
                });
            (editor, subscription)
        });
    }

    fn schedule_reflection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reflection.is_some() {
            return;
        }
        self.reflection = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(REFLECTION_DELAY).await;
            this.update_in(cx, |this, window, cx| {
                this.reflection = None;
                this.reflect(window, cx);
                // The file finder's matches change in its picker, which notifies nothing here:
                // while it is open, the reflection follows it.
                let finder_open = this.workspace.upgrade().is_some_and(|workspace| {
                    workspace.read(cx).active_modal::<FileFinder>(cx).is_some()
                });
                // The panel's rows are known once it drew them, which notifies nothing either: until
                // then, such as while the trust dialog opens with the workspace, again a little
                // later, for a while.
                let panel_rows_pending = this.workspace.upgrade().is_some_and(|workspace| {
                    workspace
                        .read(cx)
                        .panel::<ProjectPanel>(cx)
                        .is_some_and(|panel| panel.read(cx).drawn_entries().is_empty())
                });
                if !panel_rows_pending {
                    this.panel_rows_retries = 0;
                }
                let retry_panel_rows =
                    panel_rows_pending && this.panel_rows_retries < PANEL_ROWS_RETRIES;
                if retry_panel_rows {
                    this.panel_rows_retries += 1;
                }
                if finder_open || retry_panel_rows {
                    this.schedule_reflection(window, cx);
                }
            })
            .ok();
        }));
    }

    fn reflect(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let viewport_width = format!("{:.1}", f32::from(window.viewport_size().width));
        self.reflect_editor(&viewport_width, cx);
        reflect_panes(&workspace, window.has_active_prompt(), cx);
        reflect_project_panel(&workspace, &viewport_width, cx);
        reflect_file_finder(&workspace, cx);
        reflect_terminal(&workspace, self.last_terminal_notice.as_ref(), cx);
    }

    /// Mirrors the active editor: the file, the cursor and the selections, the lines on screen
    /// with the highlight names of their tokens, the completion menu, the diagnostics on screen.
    fn reflect_editor(&self, viewport_width: &str, cx: &mut Context<Self>) {
        let Some((editor, _)) = &self.active_editor else {
            return;
        };
        let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
            return;
        };
        let times = self.buffers.get(&buffer.entity_id());
        let theme_settings = ThemeSettings::get_global(cx);
        let line_height = theme_settings.buffer_font_size(cx) * theme_settings.line_height();
        let (first_row, visible_rows, cursor, selections, completions, bounds) =
            editor.update(cx, |editor, cx| {
                let display_snapshot = editor.display_snapshot(cx);
                let scroll_top = editor.scroll_position(cx).y.max(0.) as u32;
                let first_row = editor::display_map::DisplayPoint::new(
                    editor::display_map::DisplayRow(scroll_top),
                    0,
                )
                .to_point(&display_snapshot)
                .row;
                let visible_rows = editor.visible_line_count().unwrap_or(0.).ceil() as u32;
                let cursor = editor.selections.newest::<Point>(&display_snapshot).head();
                (
                    first_row,
                    visible_rows,
                    cursor,
                    editor.selections.count(),
                    editor.visible_completion_labels(),
                    editor.last_bounds().copied().unwrap_or_default(),
                )
            });
        let path = buffer
            .read(cx)
            .file()
            .map(|file| file.path().as_unix_str().to_string())
            .unwrap_or_default();
        let buffer_read = buffer.read(cx);
        let snapshot = buffer_read.snapshot();
        let last_row = (first_row + visible_rows).min(snapshot.max_point().row);
        let rows = first_row..last_row + 1;
        let syntax_theme = cx.theme().syntax().clone();

        let lines = rows
            .clone()
            .take(MAX_REFLECTED_LINES)
            .map(|row| {
                let range = Point::new(row, 0)..Point::new(row, snapshot.line_len(row));
                let mut text = String::new();
                let mut highlights = Vec::<&str>::new();
                for chunk in snapshot.chunks(
                    range,
                    LanguageAwareStyling {
                        tree_sitter: true,
                        diagnostics: false,
                    },
                ) {
                    text.push_str(chunk.text);
                    let name = chunk
                        .syntax_highlight_id
                        .and_then(|id| syntax_theme.get_capture_name(id));
                    if let Some(name) = name
                        && !highlights.contains(&name)
                    {
                        highlights.push(name);
                    }
                }
                vec![
                    ("row", (row + 1).to_string()),
                    ("text", text),
                    ("highlights", highlights.join(",")),
                ]
            })
            .collect::<Vec<_>>();

        let start = snapshot.point_to_offset(Point::new(rows.start, 0));
        let end = snapshot.point_to_offset(Point::new(rows.end.min(snapshot.max_point().row), 0));
        let diagnostics = snapshot
            .diagnostics_in_range::<_, Point>(start..end.max(start), false)
            .map(|entry| {
                vec![
                    ("row", (entry.range.start.row + 1).to_string()),
                    ("column", (entry.range.start.column + 1).to_string()),
                    ("severity", format!("{:?}", entry.diagnostic.severity)),
                    ("message", entry.diagnostic.message.to_string()),
                ]
            })
            .collect::<Vec<_>>();

        page::reflect_list(
            "editor",
            &[
                ("path", path),
                ("dirty", buffer_read.is_dirty().to_string()),
                (
                    "language",
                    buffer_read
                        .language()
                        .map(|language| language.name().to_string())
                        .unwrap_or_default(),
                ),
                ("highlighted", is_highlighted(&buffer, cx).to_string()),
                (
                    "cursor",
                    format!("{}:{}", cursor.row + 1, cursor.column + 1),
                ),
                ("selections", selections.to_string()),
                ("lines", (snapshot.max_point().row + 1).to_string()),
                ("first-row", (first_row + 1).to_string()),
                ("line-height", format!("{:.1}", f32::from(line_height))),
                ("left", format!("{:.1}", f32::from(bounds.left()))),
                ("top", format!("{:.1}", f32::from(bounds.top()))),
                ("width", format!("{:.1}", f32::from(bounds.size.width))),
                ("height", format!("{:.1}", f32::from(bounds.size.height))),
                ("viewport-width", viewport_width.to_string()),
                (
                    "first-highlight-ms",
                    milliseconds(times.and_then(|times| times.first_highlight_ms)),
                ),
                (
                    "last-reparse-ms",
                    milliseconds(times.and_then(|times| times.last_reparse_ms)),
                ),
            ],
            &[],
        );
        page::reflect_list("editor-lines", &[], &lines);
        page::reflect_list(
            "editor-completions",
            &[("visible", completions.is_some().to_string())],
            &completions
                .unwrap_or_default()
                .into_iter()
                .map(|label| vec![("label", label.to_string())])
                .collect::<Vec<_>>(),
        );
        page::reflect_list("editor-diagnostics", &[], &diagnostics);
    }
}

/// Mirrors every tab of every pane: its pane, its title, its file, whether it is its pane's
/// active tab, and whether it has unsaved changes; and whether the window asks a question, such
/// as whether to save a tab that closes.
fn reflect_panes(workspace: &Entity<Workspace>, prompt: bool, cx: &App) {
    let workspace = workspace.read(cx);
    let active_pane = workspace.active_pane().entity_id();
    let mut tabs = Vec::new();
    for (pane_index, pane) in workspace.panes().iter().enumerate() {
        let pane = pane.read(cx);
        let active_item = pane.active_item().map(|item| item.item_id());
        for item in pane.items() {
            let path = item
                .project_path(cx)
                .map(|path| path.path.as_unix_str().to_string())
                .unwrap_or_default();
            tabs.push(vec![
                ("pane", pane_index.to_string()),
                ("title", item.tab_content_text(0, cx).to_string()),
                ("path", path),
                ("active", (active_item == Some(item.item_id())).to_string()),
                ("dirty", item.is_dirty(cx).to_string()),
            ]);
        }
    }
    let active_pane_index = workspace
        .panes()
        .iter()
        .position(|pane| pane.entity_id() == active_pane)
        .map(|index| index.to_string())
        .unwrap_or_default();
    page::reflect_list(
        "workspace-panes",
        &[
            ("panes", workspace.panes().len().to_string()),
            ("active-pane", active_pane_index),
            ("prompt", prompt.to_string()),
        ],
        &tabs,
    );
}

/// Mirrors the rows that the project panel drew, where they are, in GPUI's logical pixels.
fn reflect_project_panel(workspace: &Entity<Workspace>, viewport_width: &str, cx: &App) {
    let Some(panel) = workspace.read(cx).panel::<ProjectPanel>(cx) else {
        return;
    };
    let rows = panel.read(cx).drawn_entries();
    let left = rows.first().map_or(0., |row| f32::from(row.bounds.left()));
    let row_height = rows
        .first()
        .map_or(0., |row| f32::from(row.bounds.size.height));
    page::reflect_list(
        "project-panel-rows",
        &[
            ("left", format!("{left:.1}")),
            ("row-height", format!("{row_height:.1}")),
            ("viewport-width", viewport_width.to_string()),
        ],
        &rows
            .iter()
            .map(|row| {
                vec![
                    ("path", row.path.as_unix_str().to_string()),
                    ("dir", row.is_dir.to_string()),
                    ("expanded", row.is_expanded.to_string()),
                    ("top", format!("{:.1}", f32::from(row.bounds.top()))),
                ]
            })
            .collect::<Vec<_>>(),
    );
}

/// Mirrors the file finder while it is open: the query of its matches, and their paths.
fn reflect_file_finder(workspace: &Entity<Workspace>, cx: &App) {
    let finder = workspace.read(cx).active_modal::<FileFinder>(cx);
    let (query, paths) = finder
        .as_ref()
        .map(|finder| finder.read(cx).query_and_matched_paths(cx))
        .unwrap_or_default();
    page::reflect_list(
        "file-search-results",
        &[
            ("open", finder.is_some().to_string()),
            ("query", query.unwrap_or_default()),
            ("count", paths.len().to_string()),
        ],
        &paths
            .iter()
            .map(|path| vec![("path", path.as_unix_str().to_string())])
            .collect::<Vec<_>>(),
    );
}

/// The terminal view that the terminal panel shows, if any.
fn active_terminal_view(workspace: &Entity<Workspace>, cx: &App) -> Option<Entity<TerminalView>> {
    let panel = workspace.read(cx).panel::<TerminalPanel>(cx)?;
    let pane = panel.read(cx).panes().into_iter().next()?.clone();
    pane.read(cx).active_item()?.downcast::<TerminalView>()
}

/// The lines that the terminal shows, without their trailing blanks.
fn terminal_lines(terminal: &Terminal) -> Vec<String> {
    let content = terminal.last_content();
    let mut lines = vec![String::new(); content.screen_lines];
    let first_line = content.cells.first().map_or(0, |cell| cell.point.line);
    for cell in &content.cells {
        let row = (cell.point.line - first_line) as usize;
        if let Some(line) = lines.get_mut(row) {
            line.push(cell.character());
        }
    }
    for line in &mut lines {
        line.truncate(line.trim_end().len());
    }
    lines
}

/// Mirrors the active terminal: the lines it shows (no more than its screen), where its cursor
/// is, its title, and what the browser's policies last decided about a program's request.
fn reflect_terminal(workspace: &Entity<Workspace>, notice: Option<&TerminalNotice>, cx: &App) {
    let Some(view) = active_terminal_view(workspace, cx) else {
        page::reflect_list("terminal", &[("open", "false".to_string())], &[]);
        return;
    };
    let terminal = view.read(cx).terminal().read(cx);
    let content = terminal.last_content();
    let lines = terminal_lines(terminal);
    page::reflect_list(
        "terminal",
        &[
            ("open", "true".to_string()),
            ("title", terminal.title(false)),
            (
                "notice",
                notice.map_or_else(String::new, |notice| format!("{notice:?}")),
            ),
            ("columns", content.columns.to_string()),
            (
                "left",
                format!("{:.1}", f32::from(content.terminal_bounds.bounds.left())),
            ),
            (
                "top",
                format!("{:.1}", f32::from(content.terminal_bounds.bounds.top())),
            ),
            (
                "cell-width",
                format!("{:.2}", f32::from(content.terminal_bounds.cell_width())),
            ),
            (
                "line-height",
                format!("{:.2}", f32::from(content.terminal_bounds.line_height())),
            ),
            ("lines", content.screen_lines.to_string()),
            (
                "cursor",
                format!(
                    "{}:{}",
                    content.cursor.point.line + 1,
                    content.cursor.point.column + 1
                ),
            ),
        ],
        &lines
            .into_iter()
            .enumerate()
            .map(|(row, text)| vec![("row", (row + 1).to_string()), ("text", text)])
            .collect::<Vec<_>>(),
    );
}

/// Whether the buffer has its syntax: a language with a grammar, parsed.
fn is_highlighted(buffer: &Entity<Buffer>, cx: &App) -> bool {
    let buffer = buffer.read(cx);
    buffer
        .language()
        .is_some_and(|language| language.grammar().is_some())
        && *buffer.parse_status().borrow() == ParseStatus::Idle
        && buffer.snapshot().syntax_layers().next().is_some()
}

fn mark_highlighted(
    this: &WeakEntity<WorkspaceReflection>,
    buffer: &WeakEntity<Buffer>,
    cx: &mut App,
) {
    let Some(this) = this.upgrade() else {
        return;
    };
    let Some(buffer) = buffer.upgrade() else {
        return;
    };
    let path = buffer
        .read(cx)
        .file()
        .map(|file| file.path().as_unix_str().to_string())
        .unwrap_or_default();
    this.update(cx, |this, _| {
        let Some(times) = this.buffers.get_mut(&buffer.entity_id()) else {
            return;
        };
        if times.first_highlight_ms.is_none() {
            let elapsed = page::now_ms() - times.opened_at;
            times.first_highlight_ms = Some(elapsed);
            page::mark("zed:buffer-highlighted");
            log::info!("{path} highlighted {elapsed:.0} ms after it opened");
        }
    });
}

fn milliseconds(duration: Option<f64>) -> String {
    duration.map_or_else(String::new, |duration| format!("{duration:.1}"))
}

impl Render for WorkspaceReflection {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}
