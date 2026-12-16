//! The restricted mode of the web client, as on desktop: until the user trusts the server's
//! workspace, the server starts no language server for it and runs nothing of the repository's.
//! The status bar shows the restricted mode with a button, which opens the workspace's trust
//! dialog (`SecurityModal`); nothing is trusted otherwise. Trusting goes to the server through
//! the project, as on desktop (`TrustWorktrees`).
//!
//! The state, whether the dialog is open and where the button is are reflected in the page
//! (`#worktree-trust`), for tests that click the button, then confirm the dialog with its key,
//! when the page asks for the reflections (`page::reflections_requested`), and only when one of
//! them changes.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gpui::{Bounds, Entity, Subscription, WeakEntity, canvas};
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
    /// Whether the dialog was open when this item last looked.
    asking: bool,
    /// What the page shows, to write it again only when it changes.
    reflected: Rc<RefCell<Option<TrustReflection>>>,
    _subscriptions: Vec<Subscription>,
}

/// What `#worktree-trust` shows.
#[derive(Clone, PartialEq)]
struct TrustReflection {
    trusted: bool,
    asking: bool,
    button: Option<Bounds<Pixels>>,
    viewport_width: Pixels,
}

impl TrustReflection {
    /// Writes the reflection to the page, unless it shows it already.
    fn write(self, reflected: &RefCell<Option<TrustReflection>>) {
        if reflected.borrow().as_ref() == Some(&self) {
            return;
        }
        let button = self.button.map_or_else(String::new, |bounds| {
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
                ("asking", self.asking.to_string()),
                ("button", button),
                (
                    "viewport-width",
                    format!("{:.1}", f32::from(self.viewport_width)),
                ),
            ],
            &[],
        );
        *reflected.borrow_mut() = Some(self);
    }
}

impl WorktreeTrust {
    pub fn new(
        workspace: &Entity<Workspace>,
        project: Entity<Project>,
        worktree: Entity<Worktree>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![
            // The dialog opens and closes in the workspace's modal layer, whose opening the
            // workspace reports. The workspace also notifies for much else, every keystroke
            // included: only an opening or a closing changes what this item shows.
            cx.observe(workspace, |this, _, cx| this.refresh_asking(cx)),
            cx.subscribe(workspace, |this, _, event, cx| {
                if let workspace::Event::ModalOpened = event {
                    this.refresh_asking(cx);
                }
            }),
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
            asking: false,
            reflected: Rc::default(),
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

    fn refresh_asking(&mut self, cx: &mut Context<Self>) {
        let asking = self.asking(cx);
        if asking != self.asking {
            self.asking = asking;
            cx.notify();
        }
    }

    fn asking(&self, cx: &App) -> bool {
        self.workspace.upgrade().is_some_and(|workspace| {
            workspace
                .read(cx)
                .active_modal::<SecurityModal>(cx)
                .is_some()
        })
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
        // Read at each render: the modal layer may close the dialog without the workspace
        // notifying.
        self.asking = self.asking(cx);
        // Written while the frame lays out the button, where its bounds are known, rather than in
        // a callback of the next frame, which would wake the page for a frame of its own after
        // every frame that renders this item.
        let reflection = page::reflections_requested().then(|| TrustReflection {
            trusted: self.trusted,
            asking: self.asking,
            button: None,
            viewport_width: window.viewport_size().width,
        });
        if self.trusted {
            if let Some(reflection) = reflection {
                reflection.write(&self.reflected);
            }
            return div().into_any_element();
        }
        let button_bounds = self.button_bounds.clone();
        let reflected = self.reflected.clone();
        div()
            .relative()
            .flex_none()
            .child(
                canvas(
                    move |bounds, _, _| {
                        button_bounds.set(Some(bounds));
                        if let Some(reflection) = reflection {
                            TrustReflection {
                                button: Some(bounds),
                                ..reflection
                            }
                            .write(&reflected);
                        }
                    },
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
