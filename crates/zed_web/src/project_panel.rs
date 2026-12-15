//! A minimal project panel: the tree of the server's workspace, until the web client has Zed's
//! own panel. Directories come first, in the order of Zed's panel, and fold; a click on a file
//! opens it. The rows the panel draws are reflected in the page (`#project-panel-rows`), with
//! where they are, so that tests can read them and click them in the canvas.

use std::{collections::HashSet, ops::Range, path::Path, sync::Arc};

use file_icons::FileIcons;
use gpui::{
    Entity, EventEmitter, ListSizingBehavior, Subscription, UniformListScrollHandle, px,
    uniform_list,
};
use project::{ProjectEntryId, ProjectPath, Worktree};
use ui::{Icon, prelude::*};
use util::{
    paths::{SortMode, SortOrder, compare_rel_paths_by},
    rel_path::RelPath,
};
use worktree::Snapshot;

use crate::page;

/// The height of a row, in logical pixels: rows are uniform, which `uniform_list` needs, and
/// tests compute where a row is from it.
pub const ROW_HEIGHT: Pixels = px(22.);
const INDENT: Pixels = px(12.);

pub struct ProjectPanel {
    worktree: Entity<Worktree>,
    expanded: HashSet<ProjectEntryId>,
    rows: Vec<Row>,
    scroll: UniformListScrollHandle,
    /// The rows that the list drew last.
    drawn: Range<usize>,
    /// The window's width, in the logical pixels of the reflected positions: tests scale them to
    /// the canvas's size in the page with it.
    viewport_width: Pixels,
    _subscription: Subscription,
}

/// A file to open, which the user picked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenFile(pub ProjectPath);

impl EventEmitter<OpenFile> for ProjectPanel {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: ProjectEntryId,
    pub path: Arc<RelPath>,
    pub name: SharedString,
    pub depth: usize,
    pub is_dir: bool,
    pub is_expanded: bool,
}

impl ProjectPanel {
    pub fn new(worktree: Entity<Worktree>, cx: &mut Context<Self>) -> Self {
        // Remote worktrees also notify their observers, local ones only emit their changes.
        let subscription = cx.subscribe(&worktree, |this, _, event, cx| match event {
            worktree::Event::UpdatedEntries(_) | worktree::Event::DeletedEntry(_) => {
                this.update_rows(cx)
            }
            _ => {}
        });
        let mut this = Self {
            worktree,
            expanded: HashSet::default(),
            rows: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            drawn: 0..0,
            viewport_width: px(0.),
            _subscription: subscription,
        };
        this.update_rows(cx);
        this
    }

    #[cfg(test)]
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// Folds or unfolds a directory.
    pub fn toggle(&mut self, id: ProjectEntryId, cx: &mut Context<Self>) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
        self.update_rows(cx);
    }

    fn update_rows(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.worktree.read(cx).snapshot();
        // The root starts unfolded, as in Zed's panel.
        if let Some(root) = snapshot.root_entry()
            && self.rows.is_empty()
        {
            self.expanded.insert(root.id);
        }
        self.rows = visible_rows(&snapshot, &self.expanded);
        cx.notify();
    }

    /// Reflects the rows the list drew, with where they are in the window: tests click them there.
    fn reflect(&self) {
        let state = self.scroll.0.borrow();
        let bounds = state.base_handle.bounds();
        let scroll_top = state.base_handle.offset().y;
        let rows = self
            .drawn
            .clone()
            .filter_map(|index| {
                let row = self.rows.get(index)?;
                let top = bounds.top() + scroll_top + ROW_HEIGHT * index as f32;
                Some(vec![
                    ("path", row.path.as_unix_str().to_string()),
                    ("dir", row.is_dir.to_string()),
                    ("expanded", row.is_expanded.to_string()),
                    ("depth", row.depth.to_string()),
                    ("top", format!("{:.1}", f32::from(top))),
                ])
            })
            .collect::<Vec<_>>();
        page::reflect_list(
            "project-panel-rows",
            &[
                ("count", self.rows.len().to_string()),
                ("row-height", format!("{:.1}", f32::from(ROW_HEIGHT))),
                ("left", format!("{:.1}", f32::from(bounds.left()))),
                ("width", format!("{:.1}", f32::from(bounds.size.width))),
                (
                    "viewport-width",
                    format!("{:.1}", f32::from(self.viewport_width)),
                ),
            ],
            &rows,
        );
    }

    fn render_row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let row = &self.rows[index];
        let path = Path::new(row.path.as_unix_str());
        let icon = if row.is_dir {
            FileIcons::get_folder_icon(row.is_expanded, path, cx)
        } else {
            FileIcons::get_icon(path, cx)
        };
        let id = row.id;
        let is_dir = row.is_dir;
        let file = (!is_dir).then(|| ProjectPath {
            worktree_id: self.worktree.read(cx).id(),
            path: row.path.clone(),
        });
        h_flex()
            .id(index)
            .h(ROW_HEIGHT)
            .w_full()
            .gap_1()
            .pl(INDENT * row.depth as f32 + px(4.))
            .pr_2()
            .hover(|style| style.bg(cx.theme().colors().ghost_element_hover))
            .child(div().w(px(12.)).flex_none().when(is_dir, |this| {
                this.child(
                    Icon::new(if row.is_expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
                )
            }))
            .when_some(icon, |this, icon| {
                this.child(
                    Icon::from_path(icon)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
            })
            .child(
                Label::new(row.name.clone())
                    .size(LabelSize::Small)
                    .truncate(),
            )
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| match &file {
                Some(file) => cx.emit(OpenFile(file.clone())),
                None => this.toggle(id, cx),
            }))
            .into_any_element()
    }
}

/// The rows of the unfolded directories, depth first: each directory's children with
/// directories first, ordered as Zed's panel orders them by default.
pub fn visible_rows(snapshot: &Snapshot, expanded: &HashSet<ProjectEntryId>) -> Vec<Row> {
    let mut rows = Vec::new();
    let Some(root) = snapshot.root_entry() else {
        return rows;
    };
    let root_name = snapshot.root_name_str();
    let is_expanded = root.is_dir() && expanded.contains(&root.id);
    rows.push(Row {
        id: root.id,
        path: root.path.clone(),
        name: SharedString::from(root_name.to_string()),
        depth: 0,
        is_dir: root.is_dir(),
        is_expanded,
    });
    if is_expanded {
        push_children(snapshot, &root.path, 1, expanded, &mut rows);
    }
    rows
}

fn push_children(
    snapshot: &Snapshot,
    directory: &RelPath,
    depth: usize,
    expanded: &HashSet<ProjectEntryId>,
    rows: &mut Vec<Row>,
) {
    let mut children = snapshot.child_entries(directory).collect::<Vec<_>>();
    children.sort_by(|a, b| {
        compare_rel_paths_by(
            (&a.path, a.is_file()),
            (&b.path, b.is_file()),
            SortMode::DirectoriesFirst,
            SortOrder::Default,
        )
    });
    for child in children {
        let is_expanded = child.is_dir() && expanded.contains(&child.id);
        rows.push(Row {
            id: child.id,
            path: child.path.clone(),
            name: child
                .path
                .file_name()
                .map(|name| SharedString::from(name.to_string()))
                .unwrap_or_default(),
            depth,
            is_dir: child.is_dir(),
            is_expanded,
        });
        if is_expanded {
            push_children(snapshot, &child.path, depth + 1, expanded, rows);
        }
    }
}

impl Render for ProjectPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.viewport_width = window.viewport_size().width;
        // The list's bounds are known once it is laid out: the next frame reflects them.
        window.on_next_frame({
            let panel = cx.entity().downgrade();
            move |_, cx| {
                if let Some(panel) = panel.upgrade() {
                    panel.read(cx).reflect();
                }
            }
        });
        div().size_full().child(
            uniform_list(
                "project-panel",
                self.rows.len(),
                cx.processor(|this, range: Range<usize>, _, cx| {
                    this.drawn = range.clone();
                    range.map(|index| this.render_row(index, cx)).collect()
                }),
            )
            .with_sizing_behavior(ListSizingBehavior::Infer)
            .size_full()
            .track_scroll(&self.scroll),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use project::Project;
    use serde_json::json;

    fn rows(panel: &Entity<ProjectPanel>, cx: &mut gpui::VisualTestContext) -> Vec<String> {
        panel.read_with(cx, |panel, _| {
            panel
                .rows()
                .iter()
                .map(|row| {
                    let marker = match (row.is_dir, row.is_expanded) {
                        (true, true) => "v ",
                        (true, false) => "> ",
                        (false, _) => "  ",
                    };
                    format!("{}{marker}{}", "  ".repeat(row.depth), row.name)
                })
                .collect()
        })
    }

    #[gpui::test]
    async fn directories_come_first_and_fold(cx: &mut TestAppContext) {
        cx.update(|cx| crate::init(cx).expect("the web client initializes"));
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/repo",
            json!({
                "Cargo.toml": "",
                "README.md": "",
                "src": { "main.rs": "", "lib.rs": "", "bin": { "tool.rs": "" } },
                "assets": { "icon.svg": "" },
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [std::path::Path::new("/repo")], cx).await;
        let worktree = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("the project has a worktree")
        });
        let (panel, cx) = cx.add_window_view(|_, cx| ProjectPanel::new(worktree, cx));
        assert_eq!(
            rows(&panel, cx),
            [
                "v repo",
                "  > assets",
                "  > src",
                "    Cargo.toml",
                "    README.md"
            ]
        );

        let src = panel.read_with(cx, |panel, _| panel.rows()[2].id);
        panel.update(cx, |panel, cx| panel.toggle(src, cx));
        assert_eq!(
            rows(&panel, cx),
            [
                "v repo",
                "  > assets",
                "  v src",
                "    > bin",
                "      lib.rs",
                "      main.rs",
                "    Cargo.toml",
                "    README.md",
            ]
        );

        fs.insert_file("/repo/src/new.rs", Vec::new()).await;
        cx.run_until_parked();
        assert!(rows(&panel, cx).contains(&"      new.rs".to_string()));

        panel.update(cx, |panel, cx| panel.toggle(src, cx));
        assert_eq!(rows(&panel, cx).len(), 5);
    }
}
