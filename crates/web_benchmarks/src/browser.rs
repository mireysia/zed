//! Runs the benchmarks in the browser, as GPUI background tasks: on the main thread in the
//! single-threaded build, on web workers in the multithreaded one. The page measures what the
//! main thread goes through meanwhile (frame gaps, long animation frames), from the start and end
//! of each run reported here.

use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use fuzzy::{PathMatch, PathMatchCandidate};
use gpui::{App, AsyncApp, BackgroundExecutor};
use js_sys::{Function, Reflect, Uint8Array, WebAssembly};
use path::PathStyle;
use serde_json::{Value, json};
use wasm_bindgen::{JsCast as _, JsValue, prelude::wasm_bindgen};
use web_time::Instant;

use crate::data::{self, TreeEntry};

unsafe extern "C" {
    /// Synthesized by the wasm linker: runs the static constructors of `inventory`, which GPUI's
    /// action registry relies on.
    fn __wasm_call_ctors();
}

/// The largest memory of the multithreaded build, in 64 KiB pages: the `--max-memory` of
/// script/lib/wasm-threads.sh. A grammar's memory import must declare the same maximum.
const THREADS_MAX_MEMORY_PAGES: u32 = 65_536;

/// How many results the file finder keeps, as on desktop.
const MAX_PATH_MATCHES: usize = 100;

/// Runs the benchmarks that the page asks for, then calls `onDone`. `options`:
///
/// - `tree`: the paths of buck2, one per line (`d` or `f`, a tab, the path);
/// - `files`: `[name, text]` pairs, the files to parse;
/// - `grammar`: the Rust grammar, a `.wasm` module for tree-sitter's `js-loader`;
/// - `runs`, `warmup`: how many measured runs, and how many before them;
/// - `parallelism`: how many tasks the parallel benchmarks split their work into, the number of
///   GPUI's workers in the multithreaded build (`navigator.hardwareConcurrency`);
/// - `only`: a substring of the names of the benchmarks to run, or null for all;
/// - `workerScriptUrl`: in the multithreaded build, the script that web workers start from;
/// - `onResult(json)`: called with the runs of each benchmark;
/// - `onDone(json)`: called once, with what the run found out about its threads.
#[wasm_bindgen]
pub fn run(options: JsValue) -> Result<(), JsValue> {
    let options = Options::from_js(&options).map_err(|error| js_error(&error))?;
    let worker_script_url = options.worker_script_url.clone();
    start_application(worker_script_url.as_deref(), move |cx| {
        cx.spawn(async move |cx| {
            let on_done = options.on_done.clone();
            let summary = match run_benchmarks(options, cx).await {
                Ok(summary) => summary,
                Err(error) => json!({ "error": format!("{error:#}") }),
            };
            call(&on_done, &summary);
        })
        .detach();
    });
    Ok(())
}

/// Starts GPUI on the web platform, with threads if the build has them, then calls `on_start`.
pub(crate) fn start_application(
    #[cfg_attr(not(feature = "multithreaded"), allow(unused_variables))] worker_script_url: Option<
        &str,
    >,
    on_start: impl FnOnce(&mut App) + 'static,
) {
    // SAFETY: called before anything reads a registry. The constructors only link `inventory`
    // nodes and are idempotent.
    unsafe { __wasm_call_ctors() };
    gpui_platform::web_init();
    #[cfg(feature = "multithreaded")]
    if let Some(url) = worker_script_url {
        // GPUI's dispatcher spawns its workers with `wasm_thread::Builder::new()`, which starts
        // from this default.
        wasm_thread::Builder::empty()
            .worker_script_url(url.to_string())
            .set_default();
    }
    let platform = gpui_platform_web::WebPlatform::new(true);
    gpui::Application::with_platform(Rc::new(platform)).run(on_start);
}

struct Options {
    tree: String,
    files: Vec<(String, String)>,
    grammar: Vec<u8>,
    runs: usize,
    warmup: usize,
    parallelism: usize,
    only: Option<String>,
    worker_script_url: Option<String>,
    on_result: Function,
    on_done: Function,
}

impl Options {
    fn from_js(options: &JsValue) -> Result<Self> {
        let get = |name: &str| {
            Reflect::get(options, &JsValue::from_str(name))
                .map_err(|error| anyhow!("cannot read option {name}: {error:?}"))
        };
        let files = js_sys::Array::from(&get("files")?)
            .iter()
            .map(|pair| {
                let pair = js_sys::Array::from(&pair);
                let name = pair.get(0).as_string().context("a file without a name")?;
                let text = pair.get(1).as_string().context("a file without a text")?;
                Ok((name, text))
            })
            .collect::<Result<Vec<_>>>()?;
        let count = |name: &str, default: usize| -> Result<usize> {
            Ok(get(name)?.as_f64().map_or(default, |count| count as usize))
        };
        Ok(Self {
            tree: get("tree")?.as_string().context("missing option tree")?,
            files,
            grammar: get("grammar")?
                .dyn_into::<Uint8Array>()
                .map_err(|_| anyhow!("option grammar is not a Uint8Array"))?
                .to_vec(),
            runs: count("runs", 30)?,
            warmup: count("warmup", 3)?,
            parallelism: count("parallelism", 1)?.max(1),
            only: get("only")?.as_string().filter(|only| !only.is_empty()),
            worker_script_url: get("workerScriptUrl")?.as_string(),
            on_result: get("onResult")?
                .dyn_into()
                .map_err(|_| anyhow!("option onResult is not a function"))?,
            on_done: get("onDone")?
                .dyn_into()
                .map_err(|_| anyhow!("option onDone is not a function"))?,
        })
    }
}

/// What every benchmark reads, shared with the threads that run it.
struct Data {
    tree: Vec<TreeEntry>,
    worktree_updates: Vec<Vec<u8>>,
    files: Vec<(String, Arc<str>)>,
}

#[derive(Clone, Copy)]
enum Benchmark {
    /// Parses a file from scratch, as when it opens.
    Parse { file: usize },
    /// Parses a file again after a keystroke in its middle, reusing the previous tree.
    Reparse { file: usize },
    /// Matches the tree's paths against a query, in one task, as the file finder does per
    /// keystroke.
    Fuzzy { query: &'static str },
    /// The same, split into `tasks` tasks, then merged. On the main thread, these are slices that
    /// let the browser draw in between.
    FuzzySplit { query: &'static str, tasks: usize },
    /// Matches all the paths with the file finder's matcher (nucleo), in one task.
    Nucleo { query: &'static str },
    /// The same, through `fuzzy_nucleo::match_path_sets`: in batches of `fuzzy::batches::BATCH_SIZE`
    /// in a browser, one after the other without workers, in parallel with them.
    NucleoBatched { query: &'static str },
    /// Each batch of `match_path_sets` as a task of its own: the longest is the longest that the
    /// main thread is held, without workers.
    NucleoSlices { query: &'static str },
    /// Decodes one `UpdateWorktree` of 256 entries.
    DecodeBatch,
    /// Decodes every update that replicates buck2's tree.
    DecodeTree,
    /// Parses a file in `tasks` tasks at once: allocations contend for the allocator's lock.
    ParallelParse { file: usize, tasks: usize },
    /// Allocates and frees in `tasks` tasks at once.
    AllocationChurn { tasks: usize },
    /// Sends `hops` empty tasks to the background executor, one after the other.
    RoundTrip { hops: usize },
    /// The same, each task carrying a string of `bytes` bytes and handing it back.
    RoundTripWithString { hops: usize, bytes: usize },
    /// A foreground task that yields `hops` times: each wake-up goes through the dispatcher.
    YieldChain { hops: usize },
}

impl Benchmark {
    fn name(&self, data: &Data) -> String {
        let file_name = |file: usize| data.files[file].0.clone();
        match *self {
            Self::Parse { file } => format!("parse/{}", file_name(file)),
            Self::Reparse { file } => format!("reparse/{}", file_name(file)),
            Self::Fuzzy { query } => format!("fuzzy/{}-chars/{query}", query.chars().count()),
            Self::FuzzySplit { query, tasks } => {
                format!(
                    "fuzzy-split-{tasks}/{}-chars/{query}",
                    query.chars().count()
                )
            }
            Self::Nucleo { query } => format!("nucleo/{}-chars/{query}", query.chars().count()),
            Self::NucleoBatched { query } => {
                format!("nucleo-batched/{}-chars/{query}", query.chars().count())
            }
            Self::NucleoSlices { query } => {
                format!("nucleo-slices/{}-chars/{query}", query.chars().count())
            }
            Self::DecodeBatch => "decode/update-worktree-256".to_string(),
            Self::DecodeTree => format!("decode/whole-tree-{}", data.tree.len()),
            Self::ParallelParse { file, tasks } => {
                format!("parallel-parse/{tasks}x/{}", file_name(file))
            }
            Self::AllocationChurn { tasks } => format!("allocation-churn/{tasks}x"),
            Self::RoundTrip { hops } => format!("round-trip/empty-{hops}"),
            Self::RoundTripWithString { hops, bytes } => {
                format!("round-trip/string-{}k-{hops}", bytes / 1000)
            }
            Self::YieldChain { hops } => format!("yield-chain/{hops}"),
        }
    }
}

/// What one run measured. Times are in milliseconds.
#[derive(Default)]
struct Sample {
    /// The time spent in the measured work, summed over its tasks, wherever they ran.
    work_ms: f64,
    /// The longest single task: in the single-threaded build, the longest the main thread was
    /// held by this benchmark at once.
    longest_task_ms: f64,
    /// Linking the grammar into the thread that ran the task, when it had to.
    grammar_load_ms: Option<f64>,
    /// The time of each hop of a chain.
    hops_ms: Vec<f64>,
    /// A number derived from the work, so that it can't be optimized away, and to check it.
    check: u64,
}

async fn run_benchmarks(options: Options, cx: &mut AsyncApp) -> Result<Value> {
    let executor = cx.background_executor().clone();
    let on_workers = executor.spawn(async { !on_main_thread() }).await;
    let parallelism = options.parallelism;
    log::info!(
        "benchmarks split in {parallelism} tasks, background tasks on workers: {on_workers}"
    );

    GRAMMAR
        .set(options.grammar)
        .map_err(|_| anyhow!("the grammar was already set"))?;
    if !on_workers {
        // Background tasks run on the main thread, which must not compile a grammar
        // synchronously: link it here, as E17 would before the first parse.
        let started = Instant::now();
        let (memory, table) = (memory(), function_table());
        let grammar = Uint8Array::from(grammar_bytes()?);
        // SAFETY: the memory and table are this instance's own, and the grammar is the one the
        // build compiled.
        let language = unsafe {
            tree_sitter::js_loader::load_language(&memory, &table, &grammar, memory_maximum_pages())
        }
        .await
        .map_err(|error| anyhow!("cannot load the Rust grammar: {error:?}"))?;
        RUST_LANGUAGE.set(Some(language));
        log::info!(
            "Rust grammar linked on the main thread in {:.1} ms",
            milliseconds(started.elapsed())
        );
    }

    let tree = data::parse_tree(&options.tree)?;
    let worktree_updates = data::encoded_worktree_updates(&tree);
    let files = options
        .files
        .into_iter()
        .map(|(name, text)| (name, Arc::from(text)))
        .collect();
    let data = Arc::new(Data {
        tree,
        worktree_updates,
        files,
    });

    let largest_file = (0..data.files.len())
        .max_by_key(|&file| data.files[file].1.len())
        .context("no file to parse")?;
    let mut benchmarks = Vec::new();
    for file in 0..data.files.len() {
        benchmarks.push(Benchmark::Parse { file });
        benchmarks.push(Benchmark::Reparse { file });
    }
    // 1, 3 and 8 characters, as someone types in the file finder.
    for query in ["b", "lib", "concurre"] {
        benchmarks.push(Benchmark::Fuzzy { query });
        benchmarks.push(Benchmark::FuzzySplit {
            query,
            tasks: parallelism,
        });
        benchmarks.push(Benchmark::Nucleo { query });
        benchmarks.push(Benchmark::NucleoBatched { query });
        benchmarks.push(Benchmark::NucleoSlices { query });
    }
    benchmarks.extend([Benchmark::DecodeBatch, Benchmark::DecodeTree]);
    // How the allocator's lock scales: one task, a few, then one per worker.
    let mut task_counts = vec![1, 2, 4, parallelism];
    task_counts.dedup();
    task_counts.retain(|&tasks| tasks <= parallelism);
    for tasks in task_counts {
        benchmarks.push(Benchmark::ParallelParse {
            file: largest_file,
            tasks,
        });
        benchmarks.push(Benchmark::AllocationChurn { tasks });
    }
    // Chains long enough for the browser's clamping of nested timers, after five levels.
    benchmarks.extend([
        Benchmark::RoundTrip { hops: 200 },
        Benchmark::RoundTripWithString {
            hops: 100,
            bytes: 450_000,
        },
        Benchmark::YieldChain { hops: 200 },
    ]);

    for benchmark in benchmarks {
        let name = benchmark.name(&data);
        if let Some(only) = &options.only
            && !name.contains(only.as_str())
        {
            continue;
        }
        let mut runs = Vec::new();
        let mut error = None;
        for run_index in 0..options.warmup + options.runs {
            // A frame between runs, so that the page attributes each frame gap to one run.
            executor.timer(Duration::from_millis(20)).await;
            let start = page_now();
            let sample = run_once(benchmark, &data, &executor, cx).await;
            let end = page_now();
            match sample {
                Ok(sample) if run_index >= options.warmup => runs.push(json!({
                    "start": start,
                    "end": end,
                    "totalMs": end - start,
                    "workMs": sample.work_ms,
                    "longestTaskMs": sample.longest_task_ms,
                    "grammarLoadMs": sample.grammar_load_ms,
                    "hopsMs": sample.hops_ms,
                    "check": sample.check,
                })),
                Ok(_) => {}
                Err(run_error) => {
                    error = Some(format!("{run_error:#}"));
                    break;
                }
            }
        }
        call(
            &options.on_result,
            &json!({ "name": name, "runs": runs, "error": error }),
        );
    }

    Ok(json!({
        "parallelism": parallelism,
        "onWorkers": on_workers,
        "wasmMemoryBytes": memory().buffer().unchecked_into::<js_sys::ArrayBuffer>().byte_length(),
        "spinningWaits": crate::stress::spinning_waits(),
    }))
}

async fn run_once(
    benchmark: Benchmark,
    data: &Arc<Data>,
    executor: &BackgroundExecutor,
    cx: &mut AsyncApp,
) -> Result<Sample> {
    match benchmark {
        Benchmark::Parse { file } => {
            let data = data.clone();
            executor
                .spawn(async move { parse(&data.files[file].1, false) })
                .await
        }
        Benchmark::Reparse { file } => {
            let data = data.clone();
            executor
                .spawn(async move { parse(&data.files[file].1, true) })
                .await
        }
        Benchmark::Fuzzy { query } => {
            let data = data.clone();
            let (matches, sample) = executor
                .spawn(async move { match_paths(&data.tree, query) })
                .await;
            Ok(Sample {
                check: matches.len() as u64,
                ..sample
            })
        }
        Benchmark::FuzzySplit { query, tasks } => {
            let segment_size = data.tree.len().div_ceil(tasks);
            let tasks = (0..tasks)
                .map(|segment| {
                    let data = data.clone();
                    executor.spawn(async move {
                        let start = (segment * segment_size).min(data.tree.len());
                        let end = (start + segment_size).min(data.tree.len());
                        match_paths(&data.tree[start..end], query)
                    })
                })
                .collect::<Vec<_>>();
            let mut sample = Sample::default();
            let mut matches = Vec::new();
            for (segment_matches, segment_sample) in futures::future::join_all(tasks).await {
                matches.extend(segment_matches);
                sample.work_ms += segment_sample.work_ms;
                sample.longest_task_ms = sample.longest_task_ms.max(segment_sample.work_ms);
            }
            matches.sort_unstable_by(|a, b| b.cmp(a));
            matches.truncate(MAX_PATH_MATCHES);
            sample.check = matches.len() as u64;
            Ok(sample)
        }
        Benchmark::Nucleo { query } => {
            let data = data.clone();
            let (matches, sample) = executor
                .spawn(async move { nucleo_match_paths(&data.tree, query) })
                .await;
            Ok(Sample {
                check: matches.len() as u64,
                ..sample
            })
        }
        Benchmark::NucleoBatched { query } => {
            let started = Instant::now();
            let candidate_sets = [TreeCandidates(data.clone())];
            let matches = fuzzy_nucleo::match_path_sets(
                &candidate_sets,
                query,
                &None,
                fuzzy_nucleo::PathMatchOptions {
                    max_results: fuzzy_nucleo::MaxResults::limit::<MAX_PATH_MATCHES>(),
                    ..Default::default()
                },
                executor.clone(),
            )
            .await;
            let work_ms = milliseconds(started.elapsed());
            Ok(Sample {
                work_ms,
                check: matches.len() as u64,
                ..Sample::default()
            })
        }
        Benchmark::NucleoSlices { query } => {
            let batches = data.tree.len().div_ceil(fuzzy::batches::BATCH_SIZE);
            let tasks = (0..batches)
                .map(|batch| {
                    let data = data.clone();
                    executor.spawn(async move {
                        let start = batch * fuzzy::batches::BATCH_SIZE;
                        let end = (start + fuzzy::batches::BATCH_SIZE).min(data.tree.len());
                        nucleo_match_paths(&data.tree[start..end], query)
                    })
                })
                .collect::<Vec<_>>();
            let mut sample = Sample::default();
            let mut matches = Vec::new();
            for (batch_matches, batch_sample) in futures::future::join_all(tasks).await {
                matches.extend(batch_matches);
                sample.work_ms += batch_sample.work_ms;
                sample.longest_task_ms = sample.longest_task_ms.max(batch_sample.work_ms);
            }
            matches.sort_unstable_by(|a, b| b.cmp(a));
            matches.truncate(MAX_PATH_MATCHES);
            sample.check = matches.len() as u64;
            Ok(sample)
        }
        Benchmark::DecodeBatch => {
            let data = data.clone();
            executor
                .spawn(async move { decode(data.worktree_updates.iter().take(1)) })
                .await
        }
        Benchmark::DecodeTree => {
            let data = data.clone();
            executor
                .spawn(async move { decode(data.worktree_updates.iter()) })
                .await
        }
        Benchmark::ParallelParse { file, tasks } => {
            let tasks = (0..tasks)
                .map(|_| {
                    let data = data.clone();
                    executor.spawn(async move { parse(&data.files[file].1, false) })
                })
                .collect::<Vec<_>>();
            merge_samples(futures::future::join_all(tasks).await)
        }
        Benchmark::AllocationChurn { tasks } => {
            let tasks = (0..tasks)
                .map(|task| executor.spawn(async move { churn_allocations(task as u64 + 1) }))
                .collect::<Vec<_>>();
            merge_samples(
                futures::future::join_all(tasks)
                    .await
                    .into_iter()
                    .map(Ok)
                    .collect(),
            )
        }
        Benchmark::RoundTrip { hops } => {
            let mut sample = Sample::default();
            for _ in 0..hops {
                let started = Instant::now();
                executor.spawn(async {}).await;
                sample.hops_ms.push(milliseconds(started.elapsed()));
            }
            sample.work_ms = sample.hops_ms.iter().sum();
            Ok(sample)
        }
        Benchmark::RoundTripWithString { hops, bytes } => {
            let mut text = "x".repeat(bytes);
            let mut sample = Sample::default();
            for _ in 0..hops {
                let started = Instant::now();
                text = executor.spawn(async move { text }).await;
                sample.hops_ms.push(milliseconds(started.elapsed()));
            }
            sample.work_ms = sample.hops_ms.iter().sum();
            sample.check = text.len() as u64;
            Ok(sample)
        }
        Benchmark::YieldChain { hops } => {
            let task = cx.spawn(async move |_| {
                let mut hops_ms = Vec::with_capacity(hops);
                for _ in 0..hops {
                    let started = Instant::now();
                    YieldNow::default().await;
                    hops_ms.push(milliseconds(started.elapsed()));
                }
                hops_ms
            });
            let hops_ms = task.await;
            Ok(Sample {
                work_ms: hops_ms.iter().sum(),
                hops_ms,
                ..Sample::default()
            })
        }
    }
}

fn merge_samples(samples: Vec<Result<Sample>>) -> Result<Sample> {
    let mut merged = Sample::default();
    for sample in samples {
        let sample = sample?;
        merged.work_ms += sample.work_ms;
        merged.longest_task_ms = merged.longest_task_ms.max(sample.work_ms);
        merged.grammar_load_ms = match (merged.grammar_load_ms, sample.grammar_load_ms) {
            (Some(merged), Some(load)) => Some(merged.max(load)),
            (merged, load) => merged.or(load),
        };
        merged.check += sample.check;
    }
    Ok(merged)
}

/// Parses `text` with the Rust grammar. With `after_keystroke`, the measured parse is the one
/// that follows an insertion in the middle of the text, given the tree before it.
fn parse(text: &str, after_keystroke: bool) -> Result<Sample> {
    let (language, grammar_load) = rust_language()?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&language)?;
    let (tree, work) = if after_keystroke {
        let mut tree = parser
            .parse(text, None)
            .context("the parse was cancelled")?;
        let offset = data::edit_offset(text);
        let edited = data::insert_at(text, offset, "x");
        let row = text[..offset].matches('\n').count();
        tree.edit(&tree_sitter::InputEdit {
            start_byte: offset,
            old_end_byte: offset,
            new_end_byte: offset + 1,
            start_position: tree_sitter::Point { row, column: 0 },
            old_end_position: tree_sitter::Point { row, column: 0 },
            new_end_position: tree_sitter::Point { row, column: 1 },
        });
        let started = Instant::now();
        let tree = parser
            .parse(&edited, Some(&tree))
            .context("the parse was cancelled")?;
        (tree, started.elapsed())
    } else {
        let started = Instant::now();
        let tree = parser
            .parse(text, None)
            .context("the parse was cancelled")?;
        (tree, started.elapsed())
    };
    let work_ms = milliseconds(work);
    Ok(Sample {
        work_ms,
        longest_task_ms: work_ms,
        grammar_load_ms: grammar_load.map(milliseconds),
        check: tree.root_node().descendant_count() as u64,
        ..Sample::default()
    })
}

fn match_paths(entries: &[TreeEntry], query: &str) -> (Vec<PathMatch>, Sample) {
    let started = Instant::now();
    let candidates = entries
        .iter()
        .map(|entry| PathMatchCandidate {
            is_dir: entry.is_dir,
            path: &entry.path,
            char_bag: entry.char_bag,
        })
        .collect();
    let matches = fuzzy::match_fixed_path_set(
        candidates,
        0,
        None,
        query,
        false,
        MAX_PATH_MATCHES,
        PathStyle::Unix,
    );
    let work_ms = milliseconds(started.elapsed());
    (
        matches,
        Sample {
            work_ms,
            longest_task_ms: work_ms,
            ..Sample::default()
        },
    )
}

fn nucleo_match_paths(entries: &[TreeEntry], query: &str) -> (Vec<fuzzy_nucleo::PathMatch>, Sample) {
    let started = Instant::now();
    let candidates = entries
        .iter()
        .map(|entry| fuzzy_nucleo::PathMatchCandidate::new(&entry.path, entry.is_dir, None))
        .collect();
    let matches = fuzzy_nucleo::match_fixed_path_set(
        candidates,
        0,
        None,
        query,
        fuzzy_nucleo::PathMatchOptions {
            max_results: fuzzy_nucleo::MaxResults::limit::<MAX_PATH_MATCHES>(),
            ..Default::default()
        },
        PathStyle::Unix,
    );
    let work_ms = milliseconds(started.elapsed());
    (
        matches,
        Sample {
            work_ms,
            longest_task_ms: work_ms,
            ..Sample::default()
        },
    )
}

/// buck2's paths as one worktree, for `fuzzy_nucleo::match_path_sets`: cloning it only clones
/// the `Arc` of the data, as cloning a worktree's snapshot clones its trees' `Arc`s.
#[derive(Clone)]
struct TreeCandidates(Arc<Data>);

impl<'a> fuzzy_nucleo::PathMatchCandidateSet<'a> for TreeCandidates {
    type Candidates = std::iter::Map<
        std::slice::Iter<'a, TreeEntry>,
        fn(&'a TreeEntry) -> fuzzy_nucleo::PathMatchCandidate<'a>,
    >;

    fn id(&self) -> usize {
        0
    }

    fn len(&self) -> usize {
        self.0.tree.len()
    }

    fn root_is_file(&self) -> bool {
        false
    }

    fn prefix(&self) -> Arc<path::rel_path::RelPath> {
        path::rel_path::RelPath::empty_arc()
    }

    fn candidates(&'a self, start: usize) -> Self::Candidates {
        self.0.tree[start.min(self.0.tree.len())..]
            .iter()
            .map(|entry| fuzzy_nucleo::PathMatchCandidate::new(&entry.path, entry.is_dir, None))
    }

    fn path_style(&self) -> PathStyle {
        PathStyle::Unix
    }
}

fn decode<'a>(updates: impl Iterator<Item = &'a Vec<u8>>) -> Result<Sample> {
    let started = Instant::now();
    let entries = data::decode_worktree_updates(updates.map(Vec::as_slice))?;
    let work_ms = milliseconds(started.elapsed());
    Ok(Sample {
        work_ms,
        longest_task_ms: work_ms,
        check: entries as u64,
        ..Sample::default()
    })
}

/// Allocates blocks of varied sizes and frees them, keeping a few alive, like a parse or a
/// layout does.
fn churn_allocations(seed: u64) -> Sample {
    const ALLOCATIONS: usize = 100_000;
    const LIVE_BLOCKS: usize = 64;

    let started = Instant::now();
    let mut state = seed;
    let mut next_random = move || {
        // xorshift64
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut live = Vec::<Vec<u8>>::with_capacity(LIVE_BLOCKS);
    let mut check = 0u64;
    for _ in 0..ALLOCATIONS {
        let size = 16 + (next_random() % 4080) as usize;
        let mut block = Vec::with_capacity(size);
        block.push(size as u8);
        if live.len() == LIVE_BLOCKS {
            let removed = live.swap_remove((next_random() % LIVE_BLOCKS as u64) as usize);
            check = check.wrapping_add(removed.capacity() as u64);
        }
        live.push(block);
    }
    let work_ms = milliseconds(started.elapsed());
    Sample {
        work_ms,
        longest_task_ms: work_ms,
        check,
        ..Sample::default()
    }
}

/// Wakes its task once before completing: the next poll goes through the dispatcher.
#[derive(Default)]
struct YieldNow {
    yielded: bool,
}

impl Future for YieldNow {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.yielded {
            return Poll::Ready(());
        }
        self.yielded = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

static GRAMMAR: OnceLock<Vec<u8>> = OnceLock::new();

thread_local! {
    /// The Rust grammar, linked into this thread's instance: a grammar only works in the
    /// instance that linked it, so each worker links its own.
    static RUST_LANGUAGE: RefCell<Option<tree_sitter::Language>> = const { RefCell::new(None) };
}

fn grammar_bytes() -> Result<&'static [u8]> {
    GRAMMAR
        .get()
        .map(Vec::as_slice)
        .context("the grammar is not set")
}

/// The Rust grammar on this thread, and how long linking it took if it had to.
fn rust_language() -> Result<(tree_sitter::Language, Option<Duration>)> {
    if let Some(language) = RUST_LANGUAGE.with_borrow(Clone::clone) {
        return Ok((language, None));
    }
    let started = Instant::now();
    // SAFETY: the memory and table are this instance's own, and the grammar is the one the
    // build compiled.
    let language = unsafe {
        tree_sitter::js_loader::load_language_sync(
            &memory(),
            &function_table(),
            &Uint8Array::from(grammar_bytes()?),
            memory_maximum_pages(),
        )
    }
    .map_err(|error| anyhow!("cannot load the Rust grammar: {error:?}"))?;
    RUST_LANGUAGE.set(Some(language.clone()));
    Ok((language, Some(started.elapsed())))
}

pub(crate) fn memory() -> WebAssembly::Memory {
    wasm_bindgen::memory().unchecked_into()
}

fn function_table() -> WebAssembly::Table {
    wasm_bindgen::function_table().unchecked_into()
}

fn memory_maximum_pages() -> Option<u32> {
    cfg!(target_feature = "atomics").then_some(THREADS_MAX_MEMORY_PAGES)
}

pub(crate) fn on_main_thread() -> bool {
    web_sys::window().is_some()
}

/// `performance.now()` of the page, which the page compares with its frames.
fn page_now() -> f64 {
    web_sys::window()
        .and_then(|window| window.performance())
        .map_or(0., |performance| performance.now())
}

pub(crate) fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

pub(crate) fn call(function: &Function, value: &Value) {
    if let Err(error) = function.call1(&JsValue::NULL, &JsValue::from_str(&value.to_string())) {
        log::error!("the page's callback failed: {error:?}");
    }
}

pub(crate) fn js_error(error: &anyhow::Error) -> JsValue {
    js_sys::Error::new(&format!("{error:#}")).into()
}
