//! Zed's interface in a browser, on GPUI's web platform.
//!
//! `script/build-web` builds this crate for wasm32-unknown-unknown and bundles it for
//! `remote-server serve --www`. Only the entry point is specific to wasm: the views compile on
//! every target, so that `cargo check`, clippy and the tests cover them natively too.

mod gallery;
mod text_field;

use std::rc::Rc;

use anyhow::Context as _;
use assets::Assets;
use gpui::{
    Action, App, AssetSource as _, Entity, Focusable, Font, Global, KeyBinding,
    KeyBindingContextPredicate, Pixels, WindowOptions, font,
};
use theme::{ActiveTheme, ThemeSettingsProvider, UiDensity};
use ui::{Vector, VectorName, prelude::*};
use ui_input::InputField;

#[cfg(target_family = "wasm")]
unsafe extern "C" {
    /// Synthesized by the wasm linker: runs the static constructors that fill the `inventory`
    /// registries, such as the one of UI components. A module whose exports may be called more
    /// than once must run them itself, as the `inventory` documentation explains.
    fn __wasm_call_ctors();
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    // SAFETY: called once, before any registry is read. The constructors only link `inventory`
    // nodes and are idempotent.
    unsafe { __wasm_call_ctors() };
    gpui_platform::web_init();
    // Debug builds log at the debug level, and the console then gets a line from cosmic-text for
    // every emoji it shapes. Desktop Zed logs at the info level by default.
    log::set_max_level(log::LevelFilter::Info);
    // The fonts Zed bundles have no CJK glyphs: the browser draws them, like emoji.
    let platform = gpui_platform_web::WebPlatform::new_with_backend_and_font_fallback(
        true,
        requested_backend(),
        gpui_platform_web::CanvasFontFallback::EmojiAndCjk,
    );
    gpui::Application::with_platform(std::rc::Rc::new(platform))
        .with_assets(Assets)
        .run(|cx| {
            if let Err(error) = init(cx) {
                log::error!("failed to initialize Zed: {error:#}");
                return;
            }
            open_window(cx);
        });
}

/// `?backend=webgl` or `?backend=webgpu` forces a graphics backend, to compare them.
#[cfg(target_family = "wasm")]
fn requested_backend() -> gpui_platform::WebBackendPreference {
    let search = web_sys::window()
        .and_then(|window| window.location().search().ok())
        .unwrap_or_default();
    let backend = search
        .trim_start_matches('?')
        .split('&')
        .find_map(|parameter| parameter.strip_prefix("backend="));
    match backend {
        Some("webgl") => gpui_platform::WebBackendPreference::WebGl,
        Some("webgpu") => gpui_platform::WebBackendPreference::WebGpu,
        _ => gpui_platform::WebBackendPreference::Auto,
    }
}

/// Sets up what the views need: fonts, themes and the editor behind `ui_input` fields.
pub fn init(cx: &mut App) -> anyhow::Result<()> {
    load_fonts(cx)?;
    theme::init(theme::LoadThemes::All(Box::new(Assets)), cx);
    cx.set_global(WebThemeSettings::default());
    theme::set_theme_settings_provider(Box::new(WebThemeSettingsProvider), cx);
    component::init();
    text_field::init(cx);
    gallery::init(cx);
    Ok(())
}

/// Binds keys by hand, until the web client loads Zed's keymap. Unlike `KeyBinding::new`,
/// `KeyBinding::load` resolves `secondary` to cmd or ctrl, for the OS the browser reports.
fn bind_keys(bindings: Vec<(&str, Box<dyn Action>, Option<&str>)>, cx: &mut App) {
    let bindings = bindings
        .into_iter()
        .filter_map(|(keystrokes, action, context)| {
            let context = match context {
                Some(context) => Some(Rc::new(
                    KeyBindingContextPredicate::parse(context)
                        .inspect_err(|error| {
                            log::error!("invalid key context {context}: {error:#}")
                        })
                        .ok()?,
                )),
                None => None,
            };
            KeyBinding::load(keystrokes, action, context, false, None, cx)
                .inspect_err(|error| log::error!("invalid key binding {keystrokes}: {error}"))
                .ok()
        })
        .collect::<Vec<_>>();
    cx.bind_keys(bindings);
}

/// The web platform starts without any font. They are read one after the other: desktop Zed
/// loads them in parallel with `BackgroundExecutor::scoped`, which doesn't exist on wasm.
fn load_fonts(cx: &App) -> anyhow::Result<()> {
    let mut fonts = Vec::new();
    for path in Assets.list("fonts")? {
        if path.ends_with(".ttf") {
            let font = Assets
                .load(&path)?
                .with_context(|| format!("missing font {path}"))?;
            fonts.push(font);
        }
    }
    cx.text_system().add_fonts(fonts)
}

pub fn open_window(cx: &mut App) {
    cx.open_window(WindowOptions::default(), |window, cx| {
        cx.new(|cx| gallery::Gallery::new(window, cx))
    })
    .detach_and_log_err(cx);
}

/// The theme settings of the web client until `settings` compiles for wasm: Zed's defaults, from
/// `assets/settings/default.json`. The gallery changes them live.
#[derive(Clone, Debug)]
pub struct WebThemeSettings {
    pub ui_font: Font,
    pub buffer_font: Font,
    pub ui_font_size: Pixels,
    pub buffer_font_size: Pixels,
    pub ui_density: UiDensity,
}

impl Default for WebThemeSettings {
    fn default() -> Self {
        Self {
            ui_font: font(".ZedSans"),
            buffer_font: font(".ZedMono"),
            ui_font_size: px(16.),
            buffer_font_size: px(15.),
            ui_density: UiDensity::Default,
        }
    }
}

impl Global for WebThemeSettings {}

impl WebThemeSettings {
    pub fn update(cx: &mut App, update: impl FnOnce(&mut Self)) {
        update(cx.default_global::<Self>());
        cx.refresh_windows();
    }
}

/// Reads the theme settings from the [`WebThemeSettings`] global, which `init` sets.
struct WebThemeSettingsProvider;

impl ThemeSettingsProvider for WebThemeSettingsProvider {
    fn ui_font<'a>(&'a self, cx: &'a App) -> &'a Font {
        &cx.global::<WebThemeSettings>().ui_font
    }

    fn buffer_font<'a>(&'a self, cx: &'a App) -> &'a Font {
        &cx.global::<WebThemeSettings>().buffer_font
    }

    fn ui_font_size(&self, cx: &App) -> Pixels {
        cx.global::<WebThemeSettings>().ui_font_size
    }

    fn buffer_font_size(&self, cx: &App) -> Pixels {
        cx.global::<WebThemeSettings>().buffer_font_size
    }

    fn ui_density(&self, cx: &App) -> UiDensity {
        cx.global::<WebThemeSettings>().ui_density
    }
}

/// The welcome page of the gallery: Zed's logo, fonts and colors, and a field to type in.
pub struct HelloZed {
    input: Entity<InputField>,
}

impl HelloZed {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            InputField::new(window, cx, "Type here, with accents or an input method")
                .label("Keyboard")
                .label_size(LabelSize::Default)
        });
        let focus_handle = input.read(cx).focus_handle(cx);
        window.focus(&focus_handle, cx);
        Self { input }
    }
}

impl Render for HelloZed {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = theme::theme_settings(cx);
        let buffer_font = settings.buffer_font(cx).clone();
        let buffer_font_size = settings.buffer_font_size(cx);
        let colors = cx.theme().colors();

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_6()
            .p_8()
            .child(Vector::square(VectorName::ZedLogo, rems(5.)).color(Color::Default))
            .child(Headline::new("Zed, in a browser").size(HeadlineSize::XLarge))
            .child(
                Label::new("Zed's components, themes and fonts, drawn by GPUI's web platform.")
                    .color(Color::Muted),
            )
            .child(
                v_flex()
                    .w(rems(36.))
                    .gap_3()
                    .p_4()
                    .rounded_md()
                    .border_1()
                    .border_color(colors.border_variant)
                    .bg(colors.editor_background)
                    .child(
                        div()
                            .font(buffer_font)
                            .text_size(buffer_font_size)
                            .text_color(colors.editor_foreground)
                            .child("fn main() -> Result<()> { a != b && c <= d; x |> f; s => t }"),
                    )
                    .child(Label::new("Emoji 🦀 🎉 👩‍💻 and CJK 漢字 かな カナ 한글"))
                    .child(self.input.clone()),
            )
    }
}
