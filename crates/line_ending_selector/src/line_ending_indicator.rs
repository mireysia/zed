use editor::Editor;
use gpui::{App, Entity, EntityId, Subscription, WeakEntity};
use language::LineEnding;
use ui::{Tooltip, prelude::*};
use workspace::{
    HideStatusItem, StatusBarSettings, StatusItemView, item::ItemHandle, item::Settings,
};

use crate::{LineEndingSelector, Toggle};

#[derive(Default)]
pub struct LineEndingIndicator {
    line_ending: Option<LineEnding>,
    active_editor: Option<WeakEntity<Editor>>,
    /// The editor that this follows, and the observation that follows it.
    observed_editor: Option<(EntityId, Subscription)>,
}

impl LineEndingIndicator {
    fn update(&mut self, editor: Entity<Editor>, _: &mut Window, cx: &mut Context<Self>) {
        let previous = (
            self.line_ending,
            self.active_editor.as_ref().map(|editor| editor.entity_id()),
        );
        self.line_ending = None;
        self.active_editor = None;

        if let Some(buffer) = editor.read(cx).active_buffer(cx) {
            let line_ending = buffer.read(cx).line_ending();
            self.line_ending = Some(line_ending);
            self.active_editor = Some(editor.downgrade());
        }

        // Called whenever the editor notifies, every keystroke included: notifying only when the
        // line ending changes spares the status bar a render, and keeps it reusable when cached.
        let current = (
            self.line_ending,
            self.active_editor.as_ref().map(|editor| editor.entity_id()),
        );
        if current != previous {
            cx.notify();
        }
    }
}

impl Render for LineEndingIndicator {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !StatusBarSettings::get_global(cx).line_endings_button {
            return div();
        }

        div().when_some(self.line_ending.as_ref(), |el, line_ending| {
            el.child(
                Button::new("change-line-ending", line_ending.label())
                    .label_size(LabelSize::Small)
                    .tab_index(0isize)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(editor) = this.active_editor.as_ref() {
                            LineEndingSelector::toggle(editor, window, cx);
                        }
                    }))
                    .tooltip(|_window, cx| Tooltip::for_action("Select Line Ending", &Toggle, cx)),
            )
        })
    }
}

impl StatusItemView for LineEndingIndicator {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(editor) = active_pane_item.and_then(|item| item.downcast::<Editor>()) {
            // The status bar calls this whenever the active pane notifies, every keystroke
            // included: the same editor needs neither a new observation nor a notification, the
            // observation keeps this item up to date.
            if self
                .observed_editor
                .as_ref()
                .is_some_and(|(id, _)| *id == editor.entity_id())
            {
                return;
            }
            self.observed_editor = Some((
                editor.entity_id(),
                cx.observe_in(&editor, window, Self::update),
            ));
            self.update(editor, window, cx);
        } else {
            self.observed_editor = None;
            self.active_editor = None;
            if self.line_ending.take().is_some() {
                cx.notify();
            }
        }
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .status_bar
                .get_or_insert_default()
                .line_endings_button = Some(false);
        }))
    }
}
