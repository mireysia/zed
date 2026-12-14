//! Stresses the locks that the browser's main thread shares with web workers. With atomics,
//! `parking_lot` parks a thread that waits for a lock with `memory.atomic.wait32`, which browsers
//! forbid on the main thread: it traps there. The multithreaded build patches `parking_lot_core`
//! to spin on the main thread instead; built without the patch, these stresses show the trap.
//!
//! - `mutex`: workers hold a `parking_lot::Mutex` for half a millisecond at a time, while the main
//!   thread takes it every millisecond: the smallest reproduction;
//! - `text`: workers measure characters with GPUI's text system, as `wrap_map` does on a
//!   background thread, while a window draws new text at every frame: GPUI's own locks.

use std::{
    borrow::Cow,
    cell::Cell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use gpui::{
    App, AppContext as _, AsyncApp, Context, IntoElement, ParentElement as _, Render, Styled as _,
    TaskExt as _, Window, WindowOptions, div, px, rgb,
};
use js_sys::{Function, Reflect, Uint8Array};
use serde_json::{Value, json};
use wasm_bindgen::{JsCast as _, JsValue, prelude::wasm_bindgen};
use web_time::Instant;

use crate::browser::{call, js_error, milliseconds, on_main_thread, start_application};

/// The font of the `text` stress: Zed's monospace font, which the page loads.
const FONT_FAMILY: &str = "Lilex";
const FONT_SIZE: f32 = 13.;
/// Characters that the workers measure, a few scripts so that shaping does some work.
const SAMPLE: &str = "fn wrap_line(text: &str) -> Vec<usize> { é ü ñ ß ø Ω λ π Ж я → ≠ ≤ }";

static CONTENDED: parking_lot::Mutex<u64> = parking_lot::const_mutex(0);
static STOP: AtomicBool = AtomicBool::new(false);

/// Runs a stress for `seconds`, then calls `onDone(json)`. `options`: `kind` (`mutex` or `text`),
/// `seconds`, `parallelism` (how many worker tasks), `font` (a `Uint8Array`, for `text`), and
/// `workerScriptUrl` in the multithreaded build. If the main thread traps, `onDone` never comes:
/// the page reports the error it caught instead.
#[wasm_bindgen]
pub fn stress(options: JsValue) -> Result<(), JsValue> {
    let options = StressOptions::from_js(&options).map_err(|error| js_error(&error))?;
    let worker_script_url = options.worker_script_url.clone();
    start_application(worker_script_url.as_deref(), move |cx| {
        let on_done = options.on_done.clone();
        let task = match options.kind.as_str() {
            "mutex" => cx.spawn(async move |cx| mutex_stress(&options, cx).await),
            "text" => match text_stress(&options, cx) {
                Ok(task) => task,
                Err(error) => {
                    call(&on_done, &json!({ "error": format!("{error:#}") }));
                    return;
                }
            },
            kind => {
                call(
                    &on_done,
                    &json!({ "error": format!("unknown stress {kind}") }),
                );
                return;
            }
        };
        cx.spawn(async move |_| {
            let summary = match task.await {
                Ok(summary) => summary,
                Err(error) => json!({ "error": format!("{error:#}") }),
            };
            call(&on_done, &summary);
        })
        .detach();
    });
    Ok(())
}

struct StressOptions {
    kind: String,
    seconds: f64,
    parallelism: usize,
    font: Option<Vec<u8>>,
    worker_script_url: Option<String>,
    on_done: Function,
}

impl StressOptions {
    fn from_js(options: &JsValue) -> Result<Self> {
        let get = |name: &str| {
            Reflect::get(options, &JsValue::from_str(name))
                .map_err(|error| anyhow!("cannot read option {name}: {error:?}"))
        };
        Ok(Self {
            kind: get("kind")?.as_string().context("missing option kind")?,
            seconds: get("seconds")?.as_f64().unwrap_or(10.),
            parallelism: get("parallelism")?
                .as_f64()
                .map_or(1, |count| count as usize),
            font: get("font")?
                .dyn_into::<Uint8Array>()
                .ok()
                .map(|font| font.to_vec()),
            worker_script_url: get("workerScriptUrl")?.as_string(),
            on_done: get("onDone")?
                .dyn_into()
                .map_err(|_| anyhow!("option onDone is not a function"))?,
        })
    }
}

/// Waits on the main thread's own timer. GPUI's timers are background tasks, which would wait
/// for a worker that the stress keeps busy.
async fn main_thread_sleep(duration: Duration) -> Result<()> {
    let window = web_sys::window().context("no window: not on the main thread")?;
    let milliseconds = duration.as_millis().min(i32::MAX as u128) as i32;
    let timer = js_sys::Promise::new(&mut |resolve, _| {
        if let Err(error) =
            window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, milliseconds)
        {
            log::error!("setTimeout failed: {error:?}");
        }
    });
    wasm_bindgen_futures::JsFuture::from(timer)
        .await
        .map_err(|error| anyhow!("the timer failed: {error:?}"))?;
    Ok(())
}

/// Spins for `duration` without yielding, as a thread holding a lock while it works.
fn busy_wait(duration: Duration) {
    let started = Instant::now();
    while started.elapsed() < duration {
        std::hint::spin_loop();
    }
}

async fn mutex_stress(options: &StressOptions, cx: &mut AsyncApp) -> Result<Value> {
    let executor = cx.background_executor().clone();
    STOP.store(false, Ordering::Release);
    let workers = (0..options.parallelism)
        .map(|_| {
            executor.spawn(async move {
                let on_worker = !on_main_thread();
                let mut iterations = 0u64;
                while !STOP.load(Ordering::Acquire) {
                    let mut contended = CONTENDED.lock();
                    *contended += 1;
                    busy_wait(Duration::from_micros(500));
                    drop(contended);
                    busy_wait(Duration::from_micros(100));
                    iterations += 1;
                    // On the main thread, each task would otherwise hold it until the end.
                    if !on_worker {
                        break;
                    }
                }
                iterations
            })
        })
        .collect::<Vec<_>>();

    let started = Instant::now();
    let mut main_acquisitions = 0u64;
    let mut longest_main_wait_ms = 0f64;
    while started.elapsed().as_secs_f64() < options.seconds {
        main_thread_sleep(Duration::from_millis(1)).await?;
        let waiting = Instant::now();
        let mut contended = CONTENDED.lock();
        longest_main_wait_ms = longest_main_wait_ms.max(milliseconds(waiting.elapsed()));
        *contended += 1;
        main_acquisitions += 1;
    }
    STOP.store(true, Ordering::Release);
    let worker_iterations = futures::future::join_all(workers)
        .await
        .into_iter()
        .sum::<u64>();
    Ok(json!({
        "kind": "mutex",
        "seconds": milliseconds(started.elapsed()) / 1000.,
        "mainAcquisitions": main_acquisitions,
        "longestMainWaitMs": longest_main_wait_ms,
        "workerIterations": worker_iterations,
        "spinningWaits": spinning_waits(),
    }))
}

fn text_stress(options: &StressOptions, cx: &mut App) -> Result<gpui::Task<Result<Value>>> {
    let font = options
        .font
        .clone()
        .context("the text stress needs a font")?;
    cx.text_system().add_fonts(vec![Cow::Owned(font)])?;
    let frames = Rc::new(Cell::new(0u64));
    let view_frames = frames.clone();
    cx.open_window(WindowOptions::default(), |_, cx| {
        cx.new(|_| TextStressView {
            frames: view_frames,
        })
    })
    .detach_and_log_err(cx);

    let text_system = cx.text_system().clone();
    let font_id = text_system.resolve_font(&gpui::font(FONT_FAMILY));
    let executor = cx.background_executor().clone();
    let seconds = options.seconds;
    let parallelism = options.parallelism;
    STOP.store(false, Ordering::Release);
    let workers = (0..parallelism)
        .map(|_| {
            let text_system = Arc::clone(&text_system);
            executor.spawn(async move {
                let on_worker = !on_main_thread();
                let mut measured = 0u64;
                while !STOP.load(Ordering::Acquire) {
                    for character in SAMPLE.chars() {
                        let width = text_system.layout_width(font_id, px(FONT_SIZE), character);
                        if width > px(0.) {
                            measured += 1;
                        }
                    }
                    if !on_worker {
                        break;
                    }
                }
                measured
            })
        })
        .collect::<Vec<_>>();

    Ok(cx.spawn(async move |_| {
        let started = Instant::now();
        main_thread_sleep(Duration::from_secs_f64(seconds)).await?;
        STOP.store(true, Ordering::Release);
        let measured = futures::future::join_all(workers)
            .await
            .into_iter()
            .sum::<u64>();
        let elapsed = started.elapsed();
        Ok(json!({
            "kind": "text",
            "seconds": milliseconds(elapsed) / 1000.,
            "frames": frames.get(),
            "framesPerSecond": frames.get() as f64 / elapsed.as_secs_f64(),
            "charactersMeasured": measured,
            "spinningWaits": spinning_waits(),
        }))
    }))
}

/// Draws forty lines of text that change at every frame, so that each frame shapes new text on
/// the main thread, with the text system's locks.
struct TextStressView {
    frames: Rc<Cell<u64>>,
}

impl Render for TextStressView {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let frame = self.frames.get() + 1;
        self.frames.set(frame);
        window.request_animation_frame();
        div()
            .size_full()
            .bg(rgb(0xffffff))
            .text_color(rgb(0x1f2328))
            .font_family(FONT_FAMILY)
            .text_size(px(FONT_SIZE))
            .flex()
            .flex_col()
            .children((0..40).map(|row| {
                div().child(format!(
                    "{frame:>8} {row:>3} {}",
                    &SAMPLE[..(frame as usize + row) % 20 + 20]
                ))
            }))
    }
}

/// The waits that the patched `parking_lot_core` turned into spins, if the build has the patch.
pub(crate) fn spinning_waits() -> Value {
    #[cfg(feature = "spinning-waits")]
    {
        let waits = parking_lot_core::spinning_waits();
        json!({
            "waits": waits.waits,
            "spins": waits.spins,
            "longestWaitSpins": waits.longest_wait_spins,
        })
    }
    #[cfg(not(feature = "spinning-waits"))]
    Value::Null
}
