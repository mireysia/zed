//! The restricted mode of the web client, as on desktop: until the user trusts the server's
//! workspace, the server starts no language server for it and runs nothing of the repository's.
//! The status bar shows the restricted mode with a button, which opens the workspace's trust
//! dialog (`SecurityModal`); nothing is trusted otherwise. Trusting goes to the server through
//! the project, as on desktop (`TrustWorktrees`).
//!
//! The state, whether the dialog is open and where the button is are reflected in the page
//! (`#worktree-trust`), for tests that click the button, then confirm the dialog with its key.

use std::{cell::Cell, rc::Rc};

use gpui::{Bounds, Entity, Subscription, WeakEntity, canvas, px};
use project::{
    Project, Worktree,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use ui::{Button, prelude::*};
use workspace::{
    HideStatusItem, ItemHandle, StatusItemView, Workspace, security_modal::SecurityModal,
};

use crate::page;

pub struct WorktreeTrust {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    worktree: Entity<Worktree>,
    trusted: bool,
    button_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    viewport_width: Pixels,
    _subscriptions: Vec<Subscription>,
}

impl WorktreeTrust {
    pub fn new(
        workspace: &Entity<Workspace>,
        project: Entity<Project>,
        worktree: Entity<Worktree>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![
            // The dialog opens and closes in the workspace's modal layer.
            cx.observe(workspace, |_, _, cx| cx.notify()),
        ];
        subscriptions.extend(TrustedWorktrees::try_get_global(cx).map(|store| {
            cx.subscribe(&store, |this, _, event, cx| match event {
                TrustedWorktreesEvent::Trusted(..) | TrustedWorktreesEvent::Restricted(..) => {
                    this.update(cx)
                }
            })
        }));
        let mut this = Self {
            workspace: workspace.downgrade(),
            project,
            worktree,
            trusted: false,
            button_bounds: Rc::default(),
            viewport_width: px(0.),
            _subscriptions: subscriptions,
        };
        this.update(cx);
        this
    }

    fn update(&mut self, cx: &mut Context<Self>) {
        let worktree_store = self.project.read(cx).worktree_store();
        let worktree_id = self.worktree.read(cx).id();
        self.trusted = TrustedWorktrees::try_get_global(cx).is_some_and(|store| {
            store.update(cx, |store, cx| {
                store.can_trust(&worktree_store, worktree_id, cx)
            })
        });
        cx.notify();
    }

    fn asking(&self, cx: &App) -> bool {
        self.workspace.upgrade().is_some_and(|workspace| {
            workspace
                .read(cx)
                .active_modal::<SecurityModal>(cx)
                .is_some()
        })
    }

    fn reflect(&self, cx: &App) {
        let button = self.button_bounds.get().map_or_else(String::new, |bounds| {
            format!(
                "{:.1},{:.1},{:.1},{:.1}",
                f32::from(bounds.left()),
                f32::from(bounds.top()),
                f32::from(bounds.size.width),
                f32::from(bounds.size.height)
            )
        });
        page::reflect_list(
            "worktree-trust",
            &[
                (
                    "state",
                    if self.trusted {
                        "trusted"
                    } else {
                        "restricted"
                    }
                    .to_string(),
                ),
                ("asking", self.asking(cx).to_string()),
                ("button", button),
                (
                    "viewport-width",
                    format!("{:.1}", f32::from(self.viewport_width)),
                ),
            ],
            &[],
        );
    }
}

impl StatusItemView for WorktreeTrust {
    fn set_active_pane_item(
        &mut self,
        _: Option<&dyn ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    // Shown while restricted only: the trust of the workspace, not a preference to hide.
    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}

impl Render for WorktreeTrust {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.viewport_width = window.viewport_size().width;
        window.on_next_frame({
            let this = cx.entity().downgrade();
            move |_, cx| {
                if let Some(this) = this.upgrade() {
                    this.read(cx).reflect(cx);
                }
            }
        });
        if self.trusted {
            return div().into_any_element();
        }
        let button_bounds = self.button_bounds.clone();
        div()
            .relative()
            .flex_none()
            .child(
                canvas(
                    move |bounds, _, _| button_bounds.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                Button::new("worktree-trust", "Restricted Mode")
                    .start_icon(
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning),
                    )
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(workspace) = this.workspace.upgrade() {
                            workspace.update(cx, |workspace, cx| {
                                workspace.show_worktree_trust_security_modal(true, window, cx)
                            });
                        }
                    })),
            )
            .into_any_element()
    }
}
