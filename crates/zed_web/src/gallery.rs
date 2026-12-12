//! A gallery of Zed's UI components, the web client's window until it can open a workspace.
//!
//! Like `component_preview`, it lists the components of the `component` registry, which
//! `inventory` fills, and shows their previews. `component_preview` itself depends on the
//! workspace, the project and the database, which don't compile for wasm yet.

use std::ops::Range;

use component::{ComponentMetadata, ComponentScope};
use gpui::{
    App, Entity, FocusHandle, Focusable, ScrollHandle, ScrollStrategy, UniformListScrollHandle,
    actions, point, uniform_list,
};
use menu::{Cancel, SelectFirst, SelectLast, SelectNext, SelectPrevious};
use settings::{FontSize, Settings as _, ThemeName, ThemeSelection};
use theme::{ActiveTheme, ThemeRegistry, UiDensity};
use theme_settings::ThemeSettings;
use ui::{ContextMenu, Divider, DropdownMenu, ListItem, ListSubHeader, Tooltip, prelude::*};

use crate::{HelloZed, UserSettings};

actions!(
    gallery,
    [
        /// Moves the focus to the next control.
        FocusNext,
        /// Moves the focus to the previous control.
        FocusPrevious,
    ]
);

const KEY_CONTEXT: &str = "Gallery";
const MIN_FONT_SIZE: f32 = 8.;
const MAX_FONT_SIZE: f32 = 32.;

/// Binds tab and shift-tab to move the focus, which Zed's keymap binds to menu actions: the
/// default keymap binds the rest, such as the arrows for the focused list or menu.
pub fn init(cx: &mut App) {
    crate::bind_keys(
        vec![
            ("tab", Box::new(FocusNext), Some(KEY_CONTEXT)),
            ("shift-tab", Box::new(FocusPrevious), Some(KEY_CONTEXT)),
        ],
        cx,
    );
}

enum Page {
    Welcome,
    Header(SharedString),
    Component(ComponentMetadata),
}

impl Page {
    fn is_selectable(&self) -> bool {
        !matches!(self, Page::Header(_))
    }
}

/// The pages of the gallery: the welcome page, then the components grouped by scope, in the order
/// of `component_preview`, with the components without a scope last.
fn pages(mut components: Vec<ComponentMetadata>) -> Vec<Page> {
    components.sort_by_cached_key(|component| {
        (
            component.scope() == ComponentScope::None,
            component.scope().to_string(),
            component.sort_name(),
        )
    });
    let mut pages = vec![Page::Welcome];
    let mut current_scope = None;
    for component in components {
        let scope = component.scope();
        if current_scope.as_ref() != Some(&scope) {
            let title = match scope {
                ComponentScope::None => SharedString::new_static("Uncategorized"),
                ref scope => SharedString::from(scope.to_string()),
            };
            pages.push(Page::Header(title));
            current_scope = Some(scope);
        }
        pages.push(Page::Component(component));
    }
    pages
}

pub struct Gallery {
    pages: Vec<Page>,
    component_count: usize,
    selected_page: usize,
    welcome: Entity<HelloZed>,
    focus_handle: FocusHandle,
    pages_focus_handle: FocusHandle,
    pages_scroll_handle: UniformListScrollHandle,
    preview_scroll_handle: ScrollHandle,
}

impl Gallery {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let registry = component::components();
        let component_count = registry.len();
        if component_count == 0 {
            log::error!(
                "the component registry is empty: did the inventory constructors run at startup?"
            );
        } else {
            log::info!("{component_count} components in the gallery");
        }
        let welcome = cx.new(|cx| HelloZed::new(window, cx));
        Self {
            pages: pages(registry.sorted_components()),
            component_count,
            selected_page: 0,
            welcome,
            focus_handle: cx.focus_handle(),
            pages_focus_handle: cx.focus_handle(),
            pages_scroll_handle: UniformListScrollHandle::new(),
            preview_scroll_handle: ScrollHandle::new(),
        }
    }

    fn select_page(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.selected_page == index || !self.pages.get(index).is_some_and(Page::is_selectable) {
            return;
        }
        self.selected_page = index;
        self.pages_scroll_handle
            .scroll_to_item(index, ScrollStrategy::Center);
        self.preview_scroll_handle.set_offset(point(px(0.), px(0.)));
        cx.notify();
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        let next = (self.selected_page + 1..self.pages.len())
            .find(|&index| self.pages[index].is_selectable());
        if let Some(index) = next {
            self.select_page(index, cx);
        }
    }

    fn select_previous(&mut self, _: &SelectPrevious, _: &mut Window, cx: &mut Context<Self>) {
        let previous = (0..self.selected_page)
            .rev()
            .find(|&index| self.pages[index].is_selectable());
        if let Some(index) = previous {
            self.select_page(index, cx);
        }
    }

    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.select_page(0, cx);
    }

    fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        let last = (0..self.pages.len())
            .rev()
            .find(|&index| self.pages[index].is_selectable());
        if let Some(index) = last {
            self.select_page(index, cx);
        }
    }

    fn focus_next(&mut self, _: &FocusNext, window: &mut Window, cx: &mut Context<Self>) {
        window.focus_next(cx);
    }

    fn focus_previous(&mut self, _: &FocusPrevious, window: &mut Window, cx: &mut Context<Self>) {
        window.focus_prev(cx);
    }

    /// Escape, when no menu or field handled it: back to the list of pages.
    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.pages_focus_handle, cx);
    }

    fn render_page_entry(&self, index: usize, cx: &Context<Self>) -> AnyElement {
        let Some(page) = self.pages.get(index) else {
            return div().into_any_element();
        };
        let label = match page {
            Page::Header(title) => {
                return ListSubHeader::new(title.clone())
                    .inset(true)
                    .into_any_element();
            }
            Page::Welcome => SharedString::new_static("Welcome"),
            Page::Component(component) => component.scopeless_name(),
        };
        ListItem::new(index)
            .inset(true)
            .toggle_state(index == self.selected_page)
            .child(Label::new(label))
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.pages_focus_handle, cx);
                this.select_page(index, cx);
            }))
            .into_any_element()
    }

    fn render_pages(&self, cx: &Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        v_flex()
            .track_focus(&self.pages_focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .w(rems(16.))
            .h_full()
            .flex_none()
            .border_r_1()
            .border_color(colors.border)
            .bg(colors.panel_background)
            .child(
                uniform_list(
                    "gallery-pages",
                    self.pages.len(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range
                            .map(|index| this.render_page_entry(index, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.pages_scroll_handle)
                .p_1p5()
                .flex_1(),
            )
            .child(
                div().p_2().border_t_1().border_color(colors.border).child(
                    Label::new(format!("{} components", self.component_count))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
            )
    }

    fn render_toolbar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_density = ThemeSettings::get_global(cx).ui_density;
        let font_size_control = |font: FontKind, cx: &App| {
            h_flex()
                .gap_1()
                .child(Label::new(font.label()).color(Color::Muted))
                .child(
                    IconButton::new(font.control_id("smaller"), IconName::Dash)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Smaller"))
                        .on_click(move |_, _, cx| font.adjust_size(-1., cx)),
                )
                .child(Label::new(format!("{}", f32::from(font.size(cx)))))
                .child(
                    IconButton::new(font.control_id("larger"), IconName::Plus)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Larger"))
                        .on_click(move |_, _, cx| font.adjust_size(1., cx)),
                )
        };
        let density_button =
            |label: &'static str, density: UiDensity, setting: settings::UiDensity| {
                Button::new(label, label)
                    .toggle_state(ui_density == density)
                    .on_click(move |_, _, cx| {
                        UserSettings::update(cx, |settings| {
                            settings.theme.ui_density = Some(setting);
                        });
                    })
            };

        let theme_name = cx.theme().name.clone();
        let theme_names = ThemeRegistry::global(cx).list_names();
        let theme_menu = ContextMenu::build(window, cx, {
            let theme_name = theme_name.clone();
            move |mut menu, _, _| {
                for name in theme_names {
                    let selected = name == theme_name;
                    menu = menu.toggleable_entry(
                        name.clone(),
                        selected,
                        IconPosition::Start,
                        None,
                        move |_, cx| {
                            let name = ThemeName(name.as_ref().into());
                            UserSettings::update(cx, |settings| {
                                settings.theme.theme = Some(ThemeSelection::Static(name));
                            });
                        },
                    );
                }
                menu
            }
        });

        h_flex()
            .flex_wrap()
            .gap_4()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .gap_1()
                    .child(Label::new("Theme").color(Color::Muted))
                    .child(DropdownMenu::new("theme", theme_name, theme_menu)),
            )
            .child(font_size_control(FontKind::Ui, cx))
            .child(font_size_control(FontKind::Buffer, cx))
            .child(
                h_flex()
                    .gap_1()
                    .child(Label::new("Density").color(Color::Muted))
                    .child(density_button(
                        "Compact",
                        UiDensity::Compact,
                        settings::UiDensity::Compact,
                    ))
                    .child(density_button(
                        "Default",
                        UiDensity::Default,
                        settings::UiDensity::Default,
                    ))
                    .child(density_button(
                        "Comfortable",
                        UiDensity::Comfortable,
                        settings::UiDensity::Comfortable,
                    )),
            )
    }

    fn render_component(
        &self,
        component: &ComponentMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let scope = component.scope();
        v_flex()
            .gap_4()
            .p_6()
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Headline::new(component.scopeless_name()))
                            .when(scope != ComponentScope::None, |this| {
                                this.child(Label::new(scope.to_string()).color(Color::Muted))
                            }),
                    )
                    .child(
                        Label::new(component.description())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            )
            .child(Divider::horizontal())
            .child((component.preview())(window, cx))
    }
}

#[derive(Clone, Copy)]
enum FontKind {
    Ui,
    Buffer,
}

impl FontKind {
    fn label(self) -> &'static str {
        match self {
            FontKind::Ui => "UI font",
            FontKind::Buffer => "Buffer font",
        }
    }

    fn control_id(self, control: &str) -> SharedString {
        let font = match self {
            FontKind::Ui => "ui",
            FontKind::Buffer => "buffer",
        };
        SharedString::from(format!("{font}-font-{control}"))
    }

    fn size(self, cx: &App) -> Pixels {
        let settings = ThemeSettings::get_global(cx);
        match self {
            FontKind::Ui => settings.ui_font_size(cx),
            FontKind::Buffer => settings.buffer_font_size(cx),
        }
    }

    fn adjust_size(self, delta: f32, cx: &mut App) {
        let size = f32::from(self.size(cx)) + delta;
        let size = FontSize(size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE));
        UserSettings::update(cx, |settings| match self {
            FontKind::Ui => settings.theme.ui_font_size = Some(size),
            FontKind::Buffer => settings.theme.buffer_font_size = Some(size),
        });
    }
}

impl Focusable for Gallery {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Gallery {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Like the workspace on desktop: rems follow the UI font size.
        let ui_font = theme_settings::setup_ui_font(window, cx);
        let toolbar = self.render_toolbar(window, cx).into_any_element();

        let preview = match self.pages.get(self.selected_page) {
            Some(Page::Component(component)) => self
                .render_component(component, window, cx)
                .into_any_element(),
            _ => self.welcome.clone().into_any_element(),
        };
        let colors = cx.theme().colors();

        h_flex()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::focus_next))
            .on_action(cx.listener(Self::focus_previous))
            .on_action(cx.listener(Self::cancel))
            .size_full()
            .font(ui_font)
            .text_color(colors.text)
            .bg(colors.background)
            .child(self.render_pages(cx))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .bg(colors.editor_background)
                    .child(toolbar)
                    .child(
                        div()
                            .id("gallery-preview")
                            .flex_1()
                            .overflow_y_scroll()
                            .track_scroll(&self.preview_scroll_handle)
                            .child(preview),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn every_page_renders(cx: &mut TestAppContext) {
        cx.update(|cx| crate::init(cx).expect("the web client initializes"));
        let (gallery, cx) = cx.add_window_view(Gallery::new);
        let (page_count, component_count) = gallery.read_with(cx, |gallery, _| {
            (gallery.pages.len(), gallery.component_count)
        });
        // `ui` and `ui_input` register about fifty components through `inventory`.
        assert!(
            component_count >= 40,
            "only {component_count} components are registered"
        );
        for index in 0..page_count {
            gallery.update(cx, |gallery, cx| {
                gallery.select_page(index, cx);
                cx.notify();
            });
            cx.run_until_parked();
        }
    }
}
