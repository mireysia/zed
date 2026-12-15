//! The grammars of the web client: WebAssembly modules of their own next to the client's
//! (`script/build-web-grammars`), downloaded when a file of their language first opens, and
//! linked into the client's instance by tree-sitter's loader for the browser (`js-loader`).
//!
//! A grammar linked this way shares the client's memory, without the isolation that wasmtime
//! gives the grammars of extensions on desktop. So the client only loads the grammars that its
//! build compiled, which `boot.js` lists with the SHA-256 of their content: a grammar whose
//! content differs, from a cache or a server that changed it, is refused. No other grammar
//! loads: not those of extensions.
//!
//! A grammar only works in the instance that linked it, and each worker of the multithreaded
//! client is an instance of its own. The main thread links a grammar when it loads, as it must:
//! a browser's main thread only compiles WebAssembly asynchronously. A worker links its own
//! copy, synchronously, the first time it parses with it.

use std::{cell::RefCell, collections::HashMap, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use futures::{
    FutureExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    future::BoxFuture,
};
use gpui::App;
use js_sys::{Object, Reflect, Uint8Array, WebAssembly};
use language::{BundledGrammarLoader, LanguageRegistry, TreeSitterGrammar};
use wasm_bindgen::{JsCast as _, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_time::Instant;

/// The largest memory of the multithreaded client, in 64 KiB pages: the `--max-memory` of
/// script/lib/wasm-threads.sh. The loader gives a grammar's memory import the same maximum.
const THREADS_MAX_MEMORY_PAGES: u32 = 65_536;

/// A grammar of the bundle, as the page lists it.
struct BundledGrammar {
    url: String,
    sha256: String,
}

/// The grammars of the bundle, by name.
pub struct GrammarManifest(HashMap<Arc<str>, BundledGrammar>);

impl GrammarManifest {
    /// The `grammars` that the page passes to `start`: grammar names to `{url, sha256}`, the
    /// address of the module and the SHA-256 of its content in hexadecimal.
    pub fn from_js(grammars: &JsValue) -> Result<Self, JsValue> {
        let mut manifest = HashMap::new();
        if grammars.is_undefined() || grammars.is_null() {
            return Ok(Self(manifest));
        }
        let invalid = || JsValue::from_str("start: grammars must map names to {url, sha256}");
        let grammars = grammars.dyn_ref::<Object>().ok_or_else(invalid)?;
        for name in Object::keys(grammars).iter() {
            let entry = Reflect::get(grammars, &name)?;
            let field = |field: &str| {
                Reflect::get(&entry, &JsValue::from_str(field))
                    .ok()
                    .and_then(|value| value.as_string())
            };
            let (Some(name), Some(url), Some(sha256)) =
                (name.as_string(), field("url"), field("sha256"))
            else {
                return Err(invalid());
            };
            manifest.insert(name.into(), BundledGrammar { url, sha256 });
        }
        Ok(Self(manifest))
    }
}

/// Registers the grammars of the bundle with `languages`, and serves their loading on the main
/// thread.
pub fn register(languages: &LanguageRegistry, manifest: GrammarManifest, cx: &mut App) {
    let (requests, mut pending) = mpsc::unbounded::<Request>();
    languages.register_bundled_grammars(
        manifest.0.keys().cloned().collect::<Vec<_>>(),
        Arc::new(Loader { requests }),
    );
    let manifest = Arc::new(manifest);
    cx.spawn(async move |cx| {
        while let Some(Request { name, reply }) = pending.next().await {
            let manifest = manifest.clone();
            cx.foreground_executor()
                .spawn(async move {
                    let result = match manifest.0.get(&name) {
                        Some(grammar) => load(&name, grammar).await,
                        None => Err(anyhow!("the web client has no grammar {name}")),
                    };
                    if let Err(error) = &result {
                        log::error!("cannot load the grammar {name}: {error:#}");
                    }
                    reply.send(result).ok();
                })
                .detach();
        }
    })
    .detach();
}

struct Request {
    name: Arc<str>,
    reply: oneshot::Sender<Result<TreeSitterGrammar>>,
}

/// Hands the registry's requests, which come from any thread, to the main thread.
struct Loader {
    requests: mpsc::UnboundedSender<Request>,
}

impl BundledGrammarLoader for Loader {
    fn load(&self, name: Arc<str>) -> BoxFuture<'static, Result<TreeSitterGrammar>> {
        let (reply, response) = oneshot::channel();
        let sent = self.requests.unbounded_send(Request {
            name: name.clone(),
            reply,
        });
        async move {
            sent.map_err(|_| anyhow!("the web client no longer loads grammars"))?;
            response
                .await
                .map_err(|_| anyhow!("the loading of the grammar {name} stopped"))?
        }
        .boxed()
    }
}

/// Downloads a grammar, checks its content, and links it on the main thread.
async fn load(name: &str, grammar: &BundledGrammar) -> Result<TreeSitterGrammar> {
    let started = Instant::now();
    let module = download(&grammar.url)
        .await
        .with_context(|| format!("downloading {}", grammar.url))?;
    let digest = sha256(&module).await?;
    anyhow::ensure!(
        digest == grammar.sha256,
        "{} is not the grammar that this client was built with: its SHA-256 is {digest}, not {}",
        grammar.url,
        grammar.sha256
    );
    let downloaded = started.elapsed();
    let (memory, table) = (memory(), function_table());
    // SAFETY: the memory and table are this instance's own, and the grammar is the one that the
    // build compiled, checked above.
    let language = unsafe {
        tree_sitter::js_loader::load_language(&memory, &table, &module, memory_maximum_pages())
    }
    .await
    .map_err(|error| anyhow!("cannot link the grammar: {error:?}"))?;
    let key: Arc<str> = grammar.sha256.as_str().into();
    LINKED.with_borrow_mut(|linked| linked.insert(key.clone(), language));
    log::info!(
        "grammar {name}: {} bytes, downloaded and checked in {:.0} ms, linked in {:.0} ms",
        module.length(),
        downloaded.as_secs_f64() * 1000.0,
        (started.elapsed() - downloaded).as_secs_f64() * 1000.0
    );
    crate::page::mark(&format!("zed:grammar-loaded:{name}"));
    // For the workers, which link their own copy from these bytes.
    let bytes: Arc<[u8]> = module.to_vec().into();
    Ok(TreeSitterGrammar::from_resolver(Arc::new(move || {
        resolve(&key, &bytes)
    })))
}

thread_local! {
    /// The grammars linked into this thread's instance, by the SHA-256 of their module.
    static LINKED: RefCell<HashMap<Arc<str>, tree_sitter::Language>> =
        RefCell::new(HashMap::new());
}

/// The grammar of `key` on the calling thread, which links it if it hasn't yet. Only a worker
/// can need that: the main thread links a grammar when it loads it.
fn resolve(key: &Arc<str>, bytes: &[u8]) -> Result<tree_sitter::Language> {
    if let Some(language) = LINKED.with_borrow(|linked| linked.get(key).cloned()) {
        return Ok(language);
    }
    // SAFETY: the memory and table are this instance's own, and the grammar was checked when
    // the main thread loaded it.
    let language = unsafe {
        tree_sitter::js_loader::load_language_sync(
            &memory(),
            &function_table(),
            &Uint8Array::from(bytes),
            memory_maximum_pages(),
        )
    }
    .map_err(|error| anyhow!("cannot link a grammar on this thread: {error:?}"))?;
    LINKED.with_borrow_mut(|linked| linked.insert(key.clone(), language.clone()));
    Ok(language)
}

/// The module at `url`, in a buffer of its own: outside of the client's memory, which may be
/// shared with workers, and which `crypto.subtle` doesn't read.
async fn download(url: &str) -> Result<Uint8Array> {
    let window = web_sys::window().context("no window")?;
    let response: web_sys::Response = JsFuture::from(window.fetch_with_str(url))
        .await
        .map_err(js_error)?
        .dyn_into()
        .map_err(js_error)?;
    anyhow::ensure!(response.ok(), "HTTP status {}", response.status());
    let body = JsFuture::from(response.array_buffer().map_err(js_error)?)
        .await
        .map_err(js_error)?;
    Ok(Uint8Array::new(&body))
}

/// The SHA-256 of `bytes`, in hexadecimal, by the browser's own implementation.
async fn sha256(bytes: &Uint8Array) -> Result<String> {
    let subtle = web_sys::window()
        .context("no window")?
        .crypto()
        .map_err(js_error)?
        .subtle();
    let digest = JsFuture::from(
        subtle
            .digest_with_str_and_js_u8_array("SHA-256", bytes)
            .map_err(js_error)?,
    )
    .await
    .map_err(js_error)?;
    Ok(Uint8Array::new(&digest)
        .to_vec()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn js_error(error: JsValue) -> anyhow::Error {
    anyhow!("{error:?}")
}

fn memory() -> WebAssembly::Memory {
    wasm_bindgen::memory().unchecked_into()
}

fn function_table() -> WebAssembly::Table {
    wasm_bindgen::function_table().unchecked_into()
}

fn memory_maximum_pages() -> Option<u32> {
    cfg!(target_feature = "atomics").then_some(THREADS_MAX_MEMORY_PAGES)
}
