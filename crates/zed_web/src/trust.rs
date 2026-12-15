//! The restricted mode of the web client, as on desktop: until the user trusts the server's
//! workspace, the server starts no language server for it and runs nothing of the repository's.
//! The status bar shows the restricted mode with a button, which asks the user; nothing is
//! trusted otherwise. Trusting goes to the server through the project, as on desktop
//! (`TrustWorktrees`).
//!
//! The state, and where the button and the dialog's buttons are, are reflected in the page
//! (`#worktree-trust`), for tests that click them.

use std::{cell::Cell, collections::HashSet, rc::Rc};

use gpui::{Bounds, Entity, Subscription, canvas, px};
use project::{
    Project, Worktree,
    trusted_worktrees::{PathTrust, TrustedWorktrees, TrustedWorktreesEvent},
};
use ui::{Button, ButtonStyle, prelude::*};

use crate::page;

pub struct WorktreeTrust {
    project: Entity<Project>,
    worktree: Entity<Worktree>,
    trusted: bool,
    asking: bool,
    button_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    trust_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    viewport_width: Pixels,
    _subscription: Option<Subscription>,
}

impl WorktreeTrust {
    pub fn new(
        project: Entity<Project>,
        worktree: Entity<Worktree>,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = TrustedWorktrees::try_get_global(cx).map(|store| {
            cx.subscribe(&store, |this, _, event, cx| match event {
                TrustedWorktreesEvent::Trusted(..) | TrustedWorktreesEvent::Restricted(..) => {
                    this.update(cx)
                }
            })
        });
        let mut this = Self {
            project,
            worktree,
            trusted: false,
            asking: false,
            button_bounds: Rc::default(),
            trust_bounds: Rc::default(),
            viewport_width: px(0.),
            _subscription: subscription,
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
        if self.trusted {
            self.asking = false;
        }
        cx.notify();
    }

    fn trust(&mut self, cx: &mut Context<Self>) {
        let Some(store) = TrustedWorktrees::try_get_global(cx) else {
            log::error!("no trust store: the server can't be trusted");
            return;
        };
        let worktree_store = self.project.read(cx).worktree_store();
        let worktree_id = self.worktree.read(cx).id();
        log::info!(
            "trusting the workspace {}",
            self.worktree.read(cx).abs_path().display()
        );
        store.update(cx, |store, cx| {
            store.trust(
                &worktree_store,
                HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                cx,
            )
        });
        self.update(cx);
    }

    fn reflect(&self) {
        let bounds = |bounds: &Rc<Cell<Option<Bounds<Pixels>>>>| {
            bounds.get().map_or_else(String::new, |bounds| {
                format!(
                    "{:.1},{:.1},{:.1},{:.1}",
                    f32::from(bounds.left()),
                    f32::from(bounds.top()),
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height)
                )
            })
        };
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
                ("asking", self.asking.to_string()),
                ("button", bounds(&self.button_bounds)),
                ("trust-button", bounds(&self.trust_bounds)),
                (
                    "viewport-width",
                    format!("{:.1}", f32::from(self.viewport_width)),
                ),
            ],
            &[],
        );
    }

    /// The dialog that asks the user, over the window, while it asks.
    pub fn dialog(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.asking {
            return None;
        }
        let colors = cx.theme().colors();
        let path = self.worktree.read(cx).abs_path().display().to_string();
        let trust_bounds = self.trust_bounds.clone();
        Some(
            v_flex()
                .id("worktree-trust-dialog")
                .w(px(480.))
                .gap_3()
                .p_4()
                .rounded_md()
                .border_1()
                .border_color(colors.border)
                .bg(colors.elevated_surface_background)
                .shadow_lg()
                .child(Headline::new("Trust this workspace?").size(HeadlineSize::Small))
                .child(Label::new(path).color(Color::Muted))
                .child(Label::new(
                    "Trusting it lets the server start language servers for it, which run code \
                     of the repository (build scripts, procedural macros). Only trust code that \
                     you trust.",
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("worktree-trust-cancel", "Stay Restricted")
                                .style(ButtonStyle::Subtle)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.asking = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .relative()
                                .child(
                                    canvas(
                                        move |bounds, _, _| trust_bounds.set(Some(bounds)),
                                        |_, _, _, _| {},
                                    )
                                    .absolute()
                                    .size_full(),
                                )
                                .child(
                                    Button::new("worktree-trust-confirm", "Trust Workspace")
                                        .style(ButtonStyle::Filled)
                                        .on_click(cx.listener(|this, _, _, cx| this.trust(cx))),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

impl Render for WorktreeTrust {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.viewport_width = window.viewport_size().width;
        window.on_next_frame({
            let this = cx.entity().downgrade();
            move |_, cx| {
                if let Some(this) = this.upgrade() {
                    this.read(cx).reflect();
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
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.asking = true;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }
}
