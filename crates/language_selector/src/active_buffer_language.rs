use editor::Editor;
use gpui::{
    App, Context, Entity, EntityId, IntoElement, ParentElement, Render, Styled, Subscription,
    WeakEntity, Window, div,
};
use language::LanguageName;
use settings::Settings as _;
use ui::{Button, ButtonCommon, Clickable, FluentBuilder, LabelSize, Tooltip};
use workspace::{HideStatusItem, StatusBarSettings, StatusItemView, Workspace, item::ItemHandle};

use crate::{LanguageSelector, Toggle};

pub struct ActiveBufferLanguage {
    active_language: Option<Option<LanguageName>>,
    workspace: WeakEntity<Workspace>,
    /// The editor whose language this shows, and the observation that follows it.
    active_editor: Option<(EntityId, Subscription)>,
}

impl ActiveBufferLanguage {
    pub fn new(workspace: &Workspace) -> Self {
        Self {
            active_language: None,
            workspace: workspace.weak_handle(),
            active_editor: None,
        }
    }

    fn update_language(&mut self, editor: Entity<Editor>, _: &mut Window, cx: &mut Context<Self>) {
        let editor = editor.read(cx);
        let active_language = Some(
            editor
                .active_buffer(cx)
                .and_then(|buffer| buffer.read(cx).language().map(|language| language.name())),
        );

        // Called whenever the editor notifies, every keystroke included: notifying only when the
        // language changes spares the status bar a render, and keeps it reusable when cached.
        if active_language != self.active_language {
            self.active_language = active_language;
            cx.notify();
        }
    }
}

impl Render for ActiveBufferLanguage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !StatusBarSettings::get_global(cx).active_language_button {
            return div().hidden();
        }

        div().when_some(self.active_language.as_ref(), |el, active_language| {
            let active_language_text = if let Some(active_language_text) = active_language {
                active_language_text.to_string()
            } else {
                "Unknown".to_string()
            };

            el.child(
                Button::new("change-language", active_language_text.clone())
                    .label_size(LabelSize::Small)
                    .tab_index(0isize)
                    .aria_label(format!("Language: {active_language_text}"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(workspace) = this.workspace.upgrade() {
                            workspace.update(cx, |workspace, cx| {
                                LanguageSelector::toggle(workspace, window, cx)
                            });
                        }
                    }))
                    .tooltip(|_window, cx| Tooltip::for_action("Select Language", &Toggle, cx)),
            )
        })
    }
}

impl StatusItemView for ActiveBufferLanguage {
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
                .active_editor
                .as_ref()
                .is_some_and(|(id, _)| *id == editor.entity_id())
            {
                return;
            }
            self.active_editor = Some((
                editor.entity_id(),
                cx.observe_in(&editor, window, Self::update_language),
            ));
            self.update_language(editor, window, cx);
        } else {
            self.active_editor = None;
            if self.active_language.take().is_some() {
                cx.notify();
            }
        }
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        Some(HideStatusItem::new(|settings| {
            settings
                .status_bar
                .get_or_insert_default()
                .active_language_button = Some(false);
        }))
    }
}
