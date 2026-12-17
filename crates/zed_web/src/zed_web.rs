//! Zed's interface in a browser, on GPUI's web platform.
//!
//! `script/build-web` builds this crate for wasm32-unknown-unknown and bundles it for
//! `remote-server serve --www`. Only the entry point and the session are specific to wasm: the
//! views compile on every target, so that `cargo check`, clippy and the tests cover them
//! natively too.

mod connection;
mod gallery;
#[cfg(target_family = "wasm")]
mod grammar_loader;
pub mod languages;
mod page;
#[cfg(target_family = "wasm")]
mod session;
mod text_field;
mod trust;
mod workspace_client;
mod workspace_reflection;

use std::rc::Rc;

use assets::Assets;
use gpui::{
    Action, App, Entity, Focusable, KeyBinding, KeyBindingContextPredicate, OperatingSystem,
    UpdateGlobal as _, WindowOptions,
};
use settings::{KeymapFile, Settings as _, SettingsContent, SettingsStore};
use theme::ActiveTheme;
use ui::{Vector, VectorName, prelude::*};
use ui_input::InputField;

#[cfg(target_family = "wasm")]
unsafe extern "C" {
    /// Synthesized by the wasm linker: runs the static constructors that fill the `inventory`
    /// registries, such as the one of UI components. A module whose exports may be called more
    /// than once must run them itself, as the `inventory` documentation explains.
    fn __wasm_call_ctors();
}

/// Starts the web client. The page calls it once its pre-test passed, with what the session
/// needs: see `session::StartOptions`.
#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn start(options: wasm_bindgen::JsValue) -> Result<(), wasm_bindgen::JsValue> {
    mark_startup("zed:start");
    let mut options = session::StartOptions::from_js(&options)?;
    let fonts = options.take_fonts();
    // SAFETY: called before any registry is read. The constructors only link `inventory` nodes
    // and are idempotent.
    unsafe { __wasm_call_ctors() };
    gpui_platform::web_init();
    // Debug builds log at the debug level, and the console then gets a line from cosmic-text for
    // every emoji it shapes. Desktop Zed logs at the info level by default.
    log::set_max_level(log::LevelFilter::Info);
    #[cfg(feature = "multithreaded")]
    gpui_platform_web::set_max_background_threads(MAX_BACKGROUND_THREADS);
    #[cfg(feature = "multithreaded")]
    match options.worker_script_url() {
        // GPUI's workers start from this default, not from a `blob:` script that the CSP refuses.
        Some(url) => wasm_thread::Builder::empty()
            .worker_script_url(url.to_string())
            .set_default(),
        None => log::warn!("no worker script: background tasks stay on the main thread"),
    }
    // The fonts Zed bundles have no CJK glyphs: the browser draws them, like emoji.
    let platform = gpui_platform_web::WebPlatform::new_with_backend_and_font_fallback(
        true,
        requested_backend(),
        gpui_platform_web::CanvasFontFallback::EmojiAndCjk,
    );
    gpui::Application::with_platform(std::rc::Rc::new(platform))
        .with_assets(Assets)
        .run(move |cx| {
            // Before anything reads the key-value store or the database.
            db::init_browser(cx);
            if let Err(error) = cx.text_system().add_fonts(fonts) {
                log::error!("failed to load the fonts that the page downloaded: {error:#}");
            }
            if let Err(error) = init(cx) {
                log::error!("failed to initialize Zed: {error:#}");
                return;
            }
            mark_startup("zed:initialized");
            // The first background task marks when the dispatcher can run background work: at
            // once on the main thread, once a worker started in the multithreaded build.
            let background = cx.background_spawn(async {});
            cx.spawn(async move |_| {
                background.await;
                mark_startup("zed:background-ready");
            })
            .detach();
            let connection = session::connect(options, cx);
            open_window(requested_view(), Some(connection), cx);
        });
    Ok(())
}

/// How long, in milliseconds, a remote terminal of 120 by 40 with 10,000 lines of history takes to
/// parse `megabytes` of output of a kind (`yes`, `text`: lines of base64 like `cat` of a binary
/// file, `color`: SGR sequences on every word), on the calling thread: the parse throughput of
/// the browser, for the measures of the terminal's emulator (J1).
#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(js_name = benchmarkTerminalParse)]
pub fn benchmark_terminal_parse(kind: &str, megabytes: u32) -> f64 {
    let line: &[u8] = match kind {
        "yes" => b"y\n",
        "color" => b"\x1b[1;32mok\x1b[0m \x1b[33mwarning\x1b[0m \x1b[38;5;208mcompiling\x1b[0m crate v1.0\r\n",
        _ => b"VGhlIHF1aWNrIGJyb3duIGZveCBqdW1wcyBvdmVyIHRoZSBsYXp5IGRvZyAwMTIzNDU2Nzg5Cg==\r\n",
    };
    let size = megabytes as usize * 1_000_000;
    let output = line.iter().copied().cycle().take(size).collect::<Vec<_>>();
    terminal::remote_process::time_output_parse(&output, 120, 40, 10_000).as_secs_f64() * 1000.0
}

/// Marks a step of the startup on the browser's performance timeline, next to the page's own
/// marks and the Resource Timing of the module, where the startup measures of the bench read
/// them.
#[cfg(target_family = "wasm")]
pub(crate) fn mark_startup(name: &str) {
    let Some(performance) = web_sys::window().and_then(|window| window.performance()) else {
        return;
    };
    if let Err(error) = performance.mark(name) {
        log::warn!("cannot mark {name} on the performance timeline: {error:?}");
    }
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

/// `?view=gallery` shows the gallery of Zed's components instead of the project.
#[cfg(target_family = "wasm")]
fn requested_view() -> connection::View {
    let search = web_sys::window()
        .and_then(|window| window.location().search().ok())
        .unwrap_or_default();
    let gallery = search
        .trim_start_matches('?')
        .split('&')
        .any(|parameter| parameter == "view=gallery");
    if gallery {
        connection::View::Gallery
    } else {
        connection::View::Project
    }
}

/// Sets up what the views need: fonts, settings, themes, key bindings, the editor (also behind
/// `ui_input` fields), the project panel and the file finder. Settings and themes are initialized
/// as on desktop. In a browser, the module embeds no font: `start` adds those that the page
/// downloaded. The workspace itself needs the app state, which the session makes.
pub fn init(cx: &mut App) -> anyhow::Result<()> {
    #[cfg(not(target_family = "wasm"))]
    load_fonts(cx)?;
    settings::init(cx);
    let result = SettingsStore::update_global(cx, |store, cx| {
        store.set_global_settings(include_str!("web_settings.json"), cx)
    });
    if let Err(error) = result.result() {
        log::error!("invalid web client settings: {error:#}");
    }
    // Telemetry goes to zed.dev, which the web client never reaches.
    UserSettings::update(cx, |settings| {
        settings.telemetry = Some(settings::TelemetrySettingsContent {
            diagnostics: Some(false),
            metrics: Some(false),
            ..Default::default()
        });
    });
    theme_settings::init(theme::LoadThemes::All(Box::new(Assets)), cx);
    component::init();
    load_default_keymap(cx);
    // Vim's bindings come and go with its setting, as on desktop.
    let mut vim_mode = vim_mode_setting::VimModeSetting::get_global(cx).0;
    cx.observe_global::<SettingsStore>(move |cx| {
        let enabled = vim_mode_setting::VimModeSetting::get_global(cx).0;
        if enabled != vim_mode {
            vim_mode = enabled;
            cx.clear_key_bindings();
            load_default_keymap(cx);
        }
    })
    .detach();
    // The web client's own field backs `ui_input` fields: the editor's single-line mode would
    // also do, but the gallery and the file search were built and tested with this one.
    text_field::init(cx);
    editor::init(cx);
    project_panel::init(cx);
    file_finder::init(cx);
    terminal_view::init(cx);
    vim::init(cx);
    // What the status bar's items open, as on desktop.
    search::init(cx);
    diagnostics::init(cx);
    go_to_line::init(cx);
    encoding_selector::init(cx);
    language_selector::init(cx);
    line_ending_selector::init(cx);
    language_tools::init(cx);
    which_key::init(cx);
    // A browser has no dialog of its own (GPUI web's prompts return none): Zed's, in the window.
    ui_prompt::init(cx);
    gallery::init(cx);
    Ok(())
}

/// Binds the default keymap of the OS the browser runs on, not of the wasm target, and vim's
/// when its setting is on. Some of their actions belong to crates that the web client doesn't
/// have: only the others are bound.
fn load_default_keymap(cx: &mut App) {
    let path = match cx.platform_info().os {
        OperatingSystem::Mac | OperatingSystem::Ios => "keymaps/default-macos.json",
        OperatingSystem::Windows => "keymaps/default-windows.json",
        _ => "keymaps/default-linux.json",
    };
    let mut paths = vec![path];
    if vim_mode_setting::VimModeSetting::get_global(cx).0 {
        paths.push(settings::VIM_KEYMAP_PATH);
    }
    for path in paths {
        match KeymapFile::load_asset_allow_partial_failure(path, cx) {
            Ok(key_bindings) => {
                log::info!("{} key bindings from {path}", key_bindings.len());
                cx.bind_keys(key_bindings);
            }
            Err(error) => log::error!("failed to load the keymap {path}: {error:#}"),
        }
    }
}

/// Binds keys that Zed's keymap doesn't have. Unlike `KeyBinding::new`, `KeyBinding::load`
/// resolves `secondary` to cmd or ctrl, for the OS the browser reports.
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

/// The fonts that Zed embeds, for the tests: the web client's module embeds none.
#[cfg(not(target_family = "wasm"))]
fn load_fonts(cx: &App) -> anyhow::Result<()> {
    use anyhow::Context as _;
    use gpui::AssetSource as _;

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

pub fn open_window(
    view: connection::View,
    connection: Option<Entity<connection::ServerConnection>>,
    cx: &mut App,
) {
    let options = WindowOptions {
        // A page without the focus may still be watched, while its developer tools have the
        // focus or on a second screen: it keeps the display's rate rather than 30 frames per
        // second. The browser itself stops the animation frames of a hidden page.
        inactive_frame_interval: None,
        ..WindowOptions::default()
    };
    cx.open_window(options, move |window, cx| {
        #[cfg(target_family = "wasm")]
        window.on_next_frame(|_, _| mark_startup("zed:first-frame"));
        cx.new(|cx| connection::WebClientWindow::new(view, connection, window, cx))
    })
    .detach_and_log_err(cx);
}

/// The user's settings: the web client's `settings.json`, kept in memory by the settings store
/// until the server stores it.
pub struct UserSettings;

impl UserSettings {
    /// Changes the user's settings and applies them at once, like saving `settings.json` on
    /// desktop. They start from those of the store, which other crates update too (see
    /// `settings::update_settings_file`).
    pub fn update(cx: &mut App, update: impl FnOnce(&mut SettingsContent)) {
        let mut content = cx
            .global::<SettingsStore>()
            .raw_user_settings()
            .cloned()
            .unwrap_or_default();
        update(&mut content.content);
        let text = match serde_json::to_string_pretty(&content) {
            Ok(text) => text,
            Err(error) => {
                log::error!("failed to serialize the user settings: {error}");
                return;
            }
        };
        let result =
            SettingsStore::update_global(cx, |store, cx| store.set_user_settings(&text, cx));
        if let Err(error) = result.result() {
            log::error!("invalid user settings: {error:#}");
        }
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

/// The most web workers that GPUI starts for background tasks, instead of one per logical core.
/// More workers make nothing that the client does faster: the file finder's search splits into
/// batches, but its workers then wait for one another in the allocator's lock (on buck2, a
/// keystroke's search takes 23 ms at the 95th percentile with 2 workers, 28 with 4 and 59 with
/// 12), and opening a large file starts parses that, past two workers, run at once, each slower
/// and each with a tree of its own (gui_snapshots.rs: highlighted in 354 ms with 2 workers, 454
/// with 3 or 4). Each worker also keeps its stack, its thread-local storage and its own copy of
/// each grammar it links, in a memory that never shrinks. Declared here, after the rest, so that
/// no line that the single-threaded build compiles moves: its panics and logs keep their lines.
#[cfg(all(target_family = "wasm", feature = "multithreaded"))]
const MAX_BACKGROUND_THREADS: usize = 2;

#[cfg(test)]
mod tests {
    use settings::Settings as _;

    /// `inventory` registers the settings of each crate that the module links. The project's are
    /// read as soon as the session opens it, the editor's when a file opens: a missing one would
    /// only show then, as a panic.
    #[gpui::test]
    fn the_settings_of_the_project_and_the_editor_are_registered(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            crate::init(cx).expect("the web client initializes");
            project::project_settings::ProjectSettings::get_global(cx);
            worktree::WorktreeSettings::get_global(cx);
            language::language_settings::AllLanguageSettings::get_global(cx);
            editor::EditorSettings::get_global(cx);
            workspace::WorkspaceSettings::get_global(cx);
            project_panel::project_panel_settings::ProjectPanelSettings::get_global(cx);
            terminal::terminal_settings::TerminalSettings::get_global(cx);
            vim_mode_setting::VimModeSetting::get_global(cx);
            open_path_prompt::file_finder_settings::FileFinderSettings::get_global(cx);
        });
    }
}
