//! Zed's interface in a browser, on GPUI's web platform.
//!
//! `script/build-web` builds this crate for wasm32-unknown-unknown and bundles it for
//! `remote-server serve --www`. Only the entry point is specific to wasm: the views compile on
//! every target, so that `cargo check`, clippy and the tests cover them natively too.

mod text_field;

use assets::Assets;
use gpui::{App, Entity, Focusable, Font, Pixels, WindowOptions, font};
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
    // The web platform starts without any font. `Assets::load_fonts` reads them one after the
    // other: desktop Zed loads them in parallel with `BackgroundExecutor::scoped`, which doesn't
    // exist on wasm.
    Assets.load_fonts(cx)?;
    theme::init(theme::LoadThemes::All(Box::new(Assets)), cx);
    theme::set_theme_settings_provider(Box::new(WebThemeSettings::default()), cx);
    text_field::init(cx);
    Ok(())
}

pub fn open_window(cx: &mut App) {
    cx.open_window(WindowOptions::default(), |window, cx| {
        cx.new(|cx| HelloZed::new(window, cx))
    })
    .detach_and_log_err(cx);
}

/// The theme settings of the web client until `settings` compiles for wasm: Zed's defaults, from
/// `assets/settings/default.json`.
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

impl ThemeSettingsProvider for WebThemeSettings {
    fn ui_font<'a>(&'a self, _: &'a App) -> &'a Font {
        &self.ui_font
    }

    fn buffer_font<'a>(&'a self, _: &'a App) -> &'a Font {
        &self.buffer_font
    }

    fn ui_font_size(&self, _: &App) -> Pixels {
        self.ui_font_size
    }

    fn buffer_font_size(&self, _: &App) -> Pixels {
        self.buffer_font_size
    }

    fn ui_density(&self, _: &App) -> UiDensity {
        self.ui_density
    }
}

/// The first page of the web client: Zed's logo, fonts and colors, and a field to type in.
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = theme::theme_settings(cx);
        let ui_font = settings.ui_font(cx).clone();
        let buffer_font = settings.buffer_font(cx).clone();
        let buffer_font_size = settings.buffer_font_size(cx);
        // Like the workspace on desktop: rems follow the UI font size.
        window.set_rem_size(settings.ui_font_size(cx));
        let colors = cx.theme().colors();

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_6()
            .p_8()
            .font(ui_font)
            .text_color(colors.text)
            .bg(colors.background)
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
