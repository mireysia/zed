//! The files that the user opened, each in Zed's editor, until the web client has a workspace:
//! a row of tabs, and the editor of the active one. Opening a file opens its buffer in the remote
//! project, colored once its grammar arrives; saving writes it on the server.
//!
//! What the editor shows is reflected in the page for tests, which can't read the canvas
//! (`#editor`, `#editor-lines`, `#editor-completions`, `#editor-diagnostics`), a little after it
//! changes, so that the reflection stays out of the frames that typing draws. The page's
//! timeline gets `zed:buffer-opened` when a buffer opens, `zed:buffer-highlighted` once its
//! colored text is drawn.

use std::{cell::Cell, rc::Rc, time::Duration};

use editor::{Editor, EditorEvent};
use gpui::{Bounds, Entity, Focusable as _, Subscription, Task, WeakEntity, actions, canvas, px};
use language::{Buffer, BufferEvent, LanguageAwareStyling, ParseStatus, Point};
use project::{Project, ProjectPath};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{Indicator, prelude::*};

use crate::page;

actions!(
    zed_web,
    [
        /// Saves the file of the active tab on the server.
        Save
    ]
);

/// Where the web client's own editor actions are bound.
pub const KEY_CONTEXT: &str = "EditorPane";

/// How long the reflection waits after a change, so that a burst of keystrokes reflects once.
const REFLECTION_DELAY: Duration = Duration::from_millis(50);
/// The most lines that the reflection lists: more than a window shows.
const MAX_REFLECTED_LINES: usize = 200;
/// How long a file waits for its language before it shows anyway: a grammar takes a download
/// and a link the first time, about 200 ms on a nearby server.
const LANGUAGE_WAIT_STEP: Duration = Duration::from_millis(10);
const LANGUAGE_WAIT_STEPS: usize = 100;

/// Binds Cmd-S (Ctrl-S elsewhere): `workspace::Save` needs a workspace.
pub fn init(cx: &mut App) {
    crate::bind_keys(vec![("secondary-s", Box::new(Save), Some(KEY_CONTEXT))], cx);
}

struct Tab {
    path: ProjectPath,
    buffer: Entity<Buffer>,
    editor: Entity<Editor>,
    /// When the buffer opened, on the page's clock.
    opened_at: f64,
    /// How long from the opening to colored text, once drawn.
    first_highlight_ms: Option<f64>,
    /// When the last edit happened, until its reparse, and how long the last reparse took.
    edited_at: Option<f64>,
    last_reparse_ms: Option<f64>,
    _subscriptions: Vec<Subscription>,
}

pub struct EditorPane {
    project: Entity<Project>,
    tabs: Vec<Tab>,
    active: Option<usize>,
    opening: Option<(ProjectPath, Task<()>)>,
    reflection: Option<Task<()>>,
    /// Where the active editor was drawn last, and the window's width, to scale positions to
    /// the canvas's size in the page.
    editor_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    viewport_width: Pixels,
}

impl EditorPane {
    pub fn new(project: Entity<Project>) -> Self {
        Self {
            project,
            tabs: Vec::new(),
            active: None,
            opening: None,
            reflection: None,
            editor_bounds: Rc::default(),
            viewport_width: px(0.),
        }
    }

    /// Opens `path` in a tab and focuses its editor, or focuses the tab that has it open.
    pub fn open(&mut self, path: ProjectPath, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.tabs.iter().position(|tab| tab.path == path) {
            self.activate(index, window, cx);
            return;
        }
        if self
            .opening
            .as_ref()
            .is_some_and(|(opening, _)| *opening == path)
        {
            return;
        }
        let open_buffer = self
            .project
            .update(cx, |project, cx| project.open_buffer(path.clone(), cx));
        let task = cx.spawn_in(window, {
            let path = path.clone();
            async move |this, cx| {
                let buffer = match open_buffer.await {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        log::error!("cannot open {:?}: {error:#}", path.path);
                        this.update(cx, |this, _| this.opening = None).ok();
                        return;
                    }
                };
                page::mark("zed:buffer-opened");
                let opened_at = page::now_ms();
                // A file shows once it has the language it should have: its grammar comes with
                // it, and so do settings such as Markdown's soft wrap. Shown before, it would
                // change under the user's eyes a few frames later.
                for _ in 0..LANGUAGE_WAIT_STEPS {
                    let waiting = this
                        .update(cx, |this, cx| this.waits_for_language(&buffer, cx))
                        .unwrap_or(false);
                    if !waiting {
                        break;
                    }
                    cx.background_executor().timer(LANGUAGE_WAIT_STEP).await;
                }
                this.update_in(cx, |this, window, cx| {
                    this.opening = None;
                    this.add_tab(path, buffer, opened_at, window, cx);
                })
                .ok();
            }
        });
        self.opening = Some((path, task));
    }

    /// Whether `buffer` has yet to get the language that its file matches.
    fn waits_for_language(&self, buffer: &Entity<Buffer>, cx: &App) -> bool {
        let buffer = buffer.read(cx);
        if buffer.language().is_some() {
            return false;
        }
        let Some(file) = buffer.file() else {
            return false;
        };
        self.project
            .read(cx)
            .languages()
            .language_for_file(file, Some(buffer.as_rope()), cx)
            .is_some()
    }

    fn add_tab(
        &mut self,
        path: ProjectPath,
        buffer: Entity<Buffer>,
        opened_at: f64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = self.project.clone();
        let editor = cx.new(|cx| Editor::for_buffer(buffer.clone(), Some(project), window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&editor, window, |this, _, event, window, cx| {
                match event {
                    EditorEvent::Edited { .. }
                    | EditorEvent::SelectionsChanged { .. }
                    | EditorEvent::ScrollPositionChanged { .. }
                    | EditorEvent::DirtyChanged
                    | EditorEvent::Saved => {}
                    _ => return,
                }
                if matches!(event, EditorEvent::DirtyChanged | EditorEvent::Saved) {
                    cx.notify();
                }
                this.schedule_reflection(window, cx);
            }),
            cx.subscribe_in(&buffer, window, |this, buffer, event, window, cx| {
                let now = page::now_ms();
                let tab = this.tabs.iter_mut().find(|tab| tab.buffer == *buffer);
                match (event, tab) {
                    (BufferEvent::Edited { .. }, Some(tab)) => {
                        tab.edited_at.get_or_insert(now);
                    }
                    (BufferEvent::Reparsed, Some(tab)) => {
                        if let Some(edited_at) = tab.edited_at.take() {
                            tab.last_reparse_ms = Some(now - edited_at);
                        }
                        if tab.first_highlight_ms.is_none() && is_highlighted(buffer, cx) {
                            let opened_at = tab.opened_at;
                            let pane = cx.entity().downgrade();
                            let buffer = buffer.downgrade();
                            // Once the editor drew the colored text.
                            window.on_next_frame(move |_, cx| {
                                mark_highlighted(&pane, &buffer, opened_at, cx)
                            });
                        }
                    }
                    (BufferEvent::DiagnosticsUpdated | BufferEvent::LanguageChanged(_), _) => {}
                    _ => return,
                }
                this.schedule_reflection(window, cx);
            }),
        ];
        // A buffer that the project already had, or that parsed before this tab subscribed to
        // it, sends no more `Reparsed`.
        if is_highlighted(&buffer, cx) {
            let pane = cx.entity().downgrade();
            let buffer = buffer.downgrade();
            window.on_next_frame(move |_, cx| mark_highlighted(&pane, &buffer, opened_at, cx));
        }
        self.tabs.push(Tab {
            path,
            buffer,
            editor,
            opened_at,
            first_highlight_ms: None,
            edited_at: None,
            last_reparse_ms: None,
            _subscriptions: subscriptions,
        });
        self.activate(self.tabs.len() - 1, window, cx);
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.active = Some(index);
        let focus_handle = self.tabs[index].editor.focus_handle(cx);
        window.focus(&focus_handle, cx);
        self.schedule_reflection(window, cx);
        cx.notify();
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active?)
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let path = tab.path.path.clone();
        let save = self.project.update(cx, |project, cx| {
            project.save_buffer(tab.buffer.clone(), cx)
        });
        cx.spawn_in(window, async move |this, cx| {
            match save.await {
                Ok(()) => log::info!("saved {}", path.as_unix_str()),
                Err(error) => log::error!("cannot save {}: {error:#}", path.as_unix_str()),
            }
            this.update(cx, |_, cx| cx.notify()).ok();
        })
        .detach();
    }

    fn schedule_reflection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reflection.is_some() {
            return;
        }
        self.reflection = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(REFLECTION_DELAY).await;
            this.update(cx, |this, cx| {
                this.reflection = None;
                this.reflect(cx);
            })
            .ok();
        }));
    }

    /// Mirrors the active editor in the page: the file, the cursor and the selections, the lines
    /// on screen with the highlight names of their tokens, the completion menu, the diagnostics
    /// on screen.
    fn reflect(&self, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let theme_settings = ThemeSettings::get_global(cx);
        let line_height = theme_settings.buffer_font_size(cx) * theme_settings.line_height();
        let (first_row, visible_rows, cursor, selections, completions) =
            tab.editor.update(cx, |editor, cx| {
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
                )
            });
        let buffer = tab.buffer.read(cx);
        let snapshot = buffer.snapshot();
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

        let bounds = self.editor_bounds.get().unwrap_or_default();
        page::reflect_list(
            "editor",
            &[
                ("path", tab.path.path.as_unix_str().to_string()),
                ("dirty", buffer.is_dirty().to_string()),
                (
                    "language",
                    buffer
                        .language()
                        .map(|language| language.name().to_string())
                        .unwrap_or_default(),
                ),
                ("highlighted", is_highlighted(&tab.buffer, cx).to_string()),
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
                (
                    "viewport-width",
                    format!("{:.1}", f32::from(self.viewport_width)),
                ),
                ("first-highlight-ms", milliseconds(tab.first_highlight_ms)),
                ("last-reparse-ms", milliseconds(tab.last_reparse_ms)),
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

    fn render_tab(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let tab = &self.tabs[index];
        let path = tab.path.path.as_unix_str();
        let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
        let active = self.active == Some(index);
        let dirty = tab.buffer.read(cx).is_dirty();
        let colors = cx.theme().colors().clone();
        h_flex()
            .id(("tab", index))
            .flex_none()
            .gap_1()
            .px_3()
            .h_full()
            .border_r_1()
            .border_color(colors.border)
            .bg(if active {
                colors.tab_active_background
            } else {
                colors.tab_inactive_background
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| this.activate(index, window, cx)))
            .child(
                Label::new(name.to_string())
                    .size(LabelSize::Small)
                    .color(if active { Color::Default } else { Color::Muted }),
            )
            .when(dirty, |this| {
                this.child(Indicator::dot().color(Color::Info))
            })
            .into_any_element()
    }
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
    pane: &WeakEntity<EditorPane>,
    buffer: &gpui::WeakEntity<Buffer>,
    opened_at: f64,
    cx: &mut App,
) {
    let Some(pane) = pane.upgrade() else {
        return;
    };
    pane.update(cx, |pane, _| {
        let Some(tab) = pane
            .tabs
            .iter_mut()
            .find(|tab| tab.buffer.downgrade() == *buffer)
        else {
            return;
        };
        if tab.first_highlight_ms.is_none() {
            let elapsed = page::now_ms() - opened_at;
            tab.first_highlight_ms = Some(elapsed);
            page::mark("zed:buffer-highlighted");
            log::info!(
                "{} highlighted {elapsed:.0} ms after it opened",
                tab.path.path.as_unix_str()
            );
        }
    });
}

fn milliseconds(duration: Option<f64>) -> String {
    duration.map_or_else(String::new, |duration| format!("{duration:.1}"))
}

impl Render for EditorPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.viewport_width = window.viewport_size().width;
        let (tab_bar_background, border) = {
            let colors = cx.theme().colors();
            (colors.tab_bar_background, colors.border)
        };
        let tabs = (0..self.tabs.len())
            .map(|index| self.render_tab(index, cx))
            .collect::<Vec<_>>();
        let editor_bounds = self.editor_bounds.clone();
        let editor = self.active_tab().map(|tab| tab.editor.clone());
        v_flex()
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(Self::save))
            .size_full()
            .when(!self.tabs.is_empty(), |this| {
                this.child(
                    h_flex()
                        .id("editor-tabs")
                        .flex_none()
                        .h(px(32.))
                        .w_full()
                        .overflow_x_scroll()
                        .bg(tab_bar_background)
                        .border_b_1()
                        .border_color(border)
                        .children(tabs),
                )
            })
            .child(
                div()
                    .id("editor-area")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .child(
                        canvas(
                            move |bounds, _, _| editor_bounds.set(Some(bounds)),
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .children(editor),
            )
    }
}
