//! A minimal file search, until the web client has Zed's file finder: the files of the project
//! that match what the user types, with the matcher and the options of the file finder. Each
//! keystroke cancels the search that the previous one started. Enter opens the first result, a
//! click the one clicked. The results are reflected in the page (`#file-search-results`), for
//! tests.

use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{self, AtomicBool},
    },
};

use fuzzy_nucleo::{MaxResults, PathMatch, PathMatchOptions};
use gpui::{
    Bounds, Entity, EventEmitter, Focusable as _, Subscription, Task, canvas, px, uniform_list,
};
use project::{Candidates, PathMatchCandidateSet, Project, ProjectPath, WorktreeId};
use ui::prelude::*;

use crate::{
    page,
    project_panel::OpenFile,
    text_field::{TextField, TextFieldEvent},
};

/// Where Enter opens the first result.
pub const KEY_CONTEXT: &str = "FileSearch";

/// As the file finder: more would not be read.
const MAX_RESULTS: MaxResults = MaxResults::limit::<100>();
/// The results that show at once, above the editor: the others scroll.
const MAX_SHOWN_RESULTS: usize = 10;
const ROW_HEIGHT: Pixels = px(22.);

pub struct FileSearch {
    project: Entity<Project>,
    field: Entity<TextField>,
    query: SharedString,
    results: Vec<PathMatch>,
    /// The search that runs, set when a newer query replaces it.
    cancel_flag: Arc<AtomicBool>,
    search: Option<Task<()>>,
    /// Results that the page has yet to see drawn.
    results_to_mark: bool,
    /// Where the field was drawn last, which the page reflects for tests that click it, and the
    /// window's width, to scale it to the canvas's size in the page.
    field_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    viewport_width: Pixels,
    _subscription: Subscription,
}

impl EventEmitter<OpenFile> for FileSearch {}

impl FileSearch {
    pub fn new(project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let field = cx.new(|cx| TextField::new(window, cx));
        let subscription = cx.subscribe(&field, |this, field, event, cx| {
            if *event == TextFieldEvent::Edited {
                let query = field.read(cx).text().clone();
                this.search(query, cx);
            }
        });
        Self {
            project,
            field,
            query: SharedString::default(),
            results: Vec::new(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            search: None,
            results_to_mark: false,
            field_bounds: Rc::default(),
            viewport_width: px(0.),
            _subscription: subscription,
        }
    }

    fn reflect_field(&self) {
        let Some(bounds) = self.field_bounds.get() else {
            return;
        };
        page::reflect_list(
            "file-search-field",
            &[
                ("left", format!("{:.1}", f32::from(bounds.left()))),
                ("top", format!("{:.1}", f32::from(bounds.top()))),
                ("width", format!("{:.1}", f32::from(bounds.size.width))),
                ("height", format!("{:.1}", f32::from(bounds.size.height))),
                (
                    "viewport-width",
                    format!("{:.1}", f32::from(self.viewport_width)),
                ),
            ],
            &[],
        );
    }

    /// Opens the result at `index`, and clears the search, as the file finder closes.
    fn open(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(result) = self.results.get(index) else {
            return;
        };
        let path = ProjectPath {
            worktree_id: WorktreeId::from_usize(result.worktree_id),
            path: result.path.clone(),
        };
        cx.emit(OpenFile(path));
        self.field
            .update(cx, |field, cx| field.set_text("", window, cx));
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        let focus_handle = self.field.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
    }

    #[cfg(test)]
    pub fn results(&self) -> &[PathMatch] {
        &self.results
    }

    /// Searches the files of the project's visible worktrees, as the file finder does.
    pub fn search(&mut self, query: SharedString, cx: &mut Context<Self>) {
        page::mark("zed:finder-query");
        self.cancel_flag.store(true, atomic::Ordering::Release);
        self.query = query.clone();
        if query.trim().is_empty() {
            self.search = None;
            self.set_results(Vec::new(), cx);
            return;
        }
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.cancel_flag = cancel_flag.clone();
        let worktrees = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .collect::<Vec<_>>();
        let include_root_name = worktrees.len() > 1;
        let candidate_sets = worktrees
            .into_iter()
            .map(|worktree| {
                let worktree = worktree.read(cx);
                PathMatchCandidateSet {
                    snapshot: worktree.snapshot(),
                    include_ignored: worktree.root_entry().is_some_and(|entry| entry.is_ignored),
                    include_root_name,
                    candidates: Candidates::Files,
                }
            })
            .collect::<Vec<_>>();
        let executor = cx.background_executor().clone();
        self.search = Some(cx.spawn(async move |this, cx| {
            let matches = fuzzy_nucleo::match_path_sets(
                &candidate_sets,
                &query,
                &None,
                PathMatchOptions {
                    max_results: MAX_RESULTS,
                    cancel_flag: Some(&cancel_flag),
                    ..Default::default()
                },
                executor,
            )
            .await;
            if cancel_flag.load(atomic::Ordering::Acquire) {
                return;
            }
            this.update(cx, |this, cx| this.set_results(matches, cx))
                .ok();
        }));
    }

    fn set_results(&mut self, results: Vec<PathMatch>, cx: &mut Context<Self>) {
        self.results = results;
        self.results_to_mark = true;
        let items = self
            .results
            .iter()
            .map(|result| {
                vec![
                    ("path", result.path.as_unix_str().to_string()),
                    (
                        "positions",
                        result
                            .positions
                            .iter()
                            .map(|position| position.to_string())
                            .collect::<Vec<_>>()
                            .join(","),
                    ),
                ]
            })
            .collect::<Vec<_>>();
        page::reflect_list(
            "file-search-results",
            &[
                ("query", self.query.to_string()),
                ("count", self.results.len().to_string()),
            ],
            &items,
        );
        cx.notify();
    }

    fn render_result(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let result = &self.results[index];
        let path = result.path.as_unix_str();
        let (directory, file_name) = match path.rsplit_once('/') {
            Some((directory, file_name)) => (Some(directory), file_name),
            None => (None, path),
        };
        h_flex()
            .id(index)
            .h(ROW_HEIGHT)
            .w_full()
            .gap_2()
            .px_2()
            .hover(|style| style.bg(cx.theme().colors().ghost_element_hover))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| this.open(index, window, cx)))
            .child(Label::new(file_name.to_string()).size(LabelSize::Small))
            .when_some(directory, |this, directory| {
                this.child(
                    Label::new(directory.to_string())
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
            })
            .into_any_element()
    }
}

impl Render for FileSearch {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.results_to_mark {
            self.results_to_mark = false;
            window.on_next_frame(|_, _| page::mark("zed:finder-results"));
        }
        self.viewport_width = window.viewport_size().width;
        window.on_next_frame({
            let search = cx.entity().downgrade();
            move |_, cx| {
                if let Some(search) = search.upgrade() {
                    search.read(cx).reflect_field();
                }
            }
        });
        let field_bounds = self.field_bounds.clone();
        let colors = cx.theme().colors();
        v_flex()
            .key_context(KEY_CONTEXT)
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.open(0, window, cx)))
            .w_full()
            .flex_none()
            .child(
                h_flex()
                    .id("file-search-field")
                    .flex_none()
                    .gap_2()
                    .m_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.editor_background)
                    .relative()
                    .child(
                        canvas(
                            move |bounds, _, _| field_bounds.set(Some(bounds)),
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .child(
                        Icon::new(IconName::MagnifyingGlass)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(self.field.clone()),
            )
            .child(
                div()
                    .h(ROW_HEIGHT * self.results.len().min(MAX_SHOWN_RESULTS) as f32)
                    .child(
                        uniform_list(
                            "file-search-results",
                            self.results.len(),
                            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                                range.map(|index| this.render_result(index, cx)).collect()
                            }),
                        )
                        .size_full(),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;

    #[gpui::test]
    async fn finds_files_as_the_file_finder_does(cx: &mut TestAppContext) {
        cx.update(|cx| crate::init(cx).expect("the web client initializes"));
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/repo",
            json!({
                "Cargo.toml": "",
                "src": { "main.rs": "", "lib.rs": "", "domain.rs": "" },
                "docs": { "maintenance.md": "" },
            }),
        )
        .await;
        let project = Project::test(fs, [std::path::Path::new("/repo")], cx).await;
        let (search, cx) = cx.add_window_view(|window, cx| FileSearch::new(project, window, cx));

        search.update(cx, |search, cx| search.search("main".into(), cx));
        cx.run_until_parked();
        let paths = search.read_with(cx, |search, _| {
            search
                .results()
                .iter()
                .map(|result| result.path.as_unix_str().to_string())
                .collect::<Vec<_>>()
        });
        assert_eq!(paths.first().map(String::as_str), Some("src/main.rs"));
        assert!(!paths.iter().any(|path| path == "src" || path == "docs"));

        // A newer query replaces the results of the previous one.
        search.update(cx, |search, cx| {
            search.search("lib".into(), cx);
            search.search("cargo".into(), cx);
        });
        cx.run_until_parked();
        let paths = search.read_with(cx, |search, _| {
            search
                .results()
                .iter()
                .map(|result| result.path.as_unix_str().to_string())
                .collect::<Vec<_>>()
        });
        assert_eq!(paths, ["Cargo.toml"]);

        search.update(cx, |search, cx| search.search("".into(), cx));
        cx.run_until_parked();
        assert!(search.read_with(cx, |search, _| search.results().is_empty()));
    }
}
