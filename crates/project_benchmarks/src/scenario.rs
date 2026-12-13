//! A scenario: what a user waits for in a remote workspace, measured end to end in a headless
//! GPUI application with its real executors, timed with `Instant`. Never with the test
//! scheduler: with `allow_parking`, it runs a task woken from another thread up to 100 ms late.
//!
//! The scenario file (TOML) names the workspace and its commit, the files to open, positions of
//! completions, definitions and hovers, and searches. Every answer must contain what the file
//! expects: a time measured on an empty answer would be worthless, so it fails the run.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use clap::Args;
use client::proto;
use gpui::{AsyncApp, Entity, Subscription, Task};
use language::{Buffer, LanguageServerId, ParseStatus, Point};
use project::{
    LspStore, LspStoreEvent, Project, ProjectPath,
    lsp_store::OpenLspBufferHandle,
    search::{SearchQuery, SearchResult},
};
use serde::Deserialize;

use crate::{
    ConnectionArgs, POLL_INTERVAL, ProjectDependencies, Session, open_project,
    report::{Measure, MemoryUse, ProgressSpan, Results, parse_key_value, percentile},
    shut_down, trust, wait_for_scan,
};

/// How often the language server's work is read from the project. Its progress reaches the
/// client throttled anyway.
const PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(5);
/// Pause between two completion requests while the language server answers nothing yet.
const RETRY_INTERVAL: Duration = Duration::from_millis(10);
const READY_CHECK_INTERVAL: Duration = Duration::from_millis(100);
const MEMORY_INTERVAL: Duration = Duration::from_secs(2);
const PARSE_TIMEOUT: Duration = Duration::from_secs(60);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const HEAD_COMMIT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Args)]
pub struct ScenarioArgs {
    /// Scenario file, e.g. docker/web-ide/perf/buck2.toml.
    scenario: PathBuf,
    #[command(flatten)]
    pub connection: ConnectionArgs,
    /// Network profile the server runs under, recorded with the measures.
    #[clap(long, default_value = "local")]
    profile: String,
    /// State of the server, recorded with the measures: `first-start` (empty target
    /// directory), `restarted` (target directory kept, language server cold)…
    #[clap(long, default_value = "restarted")]
    server_state: String,
    /// Writes the measures to this JSON file.
    #[clap(long)]
    output: Option<PathBuf>,
    /// `key=value` recorded with the measures, e.g. the resources of Docker.
    #[clap(long = "meta", value_parser = parse_key_value)]
    meta: Vec<(String, String)>,
    /// Shell command that prints the memory of the server, run every 2 s: one line per process,
    /// `<RSS in KiB> <command line>`, and optionally `<KiB> container` for the whole container.
    #[clap(long)]
    memory_command: Option<String>,
    /// Overrides the number of samples of each warm request.
    #[clap(long)]
    samples: Option<usize>,
    /// The language server may be done with its work before the connection, as on a prewarmed
    /// project server, or one that a previous client left running: it is then ready once it
    /// stays quiet, without having reported any work.
    #[clap(long)]
    warm_server: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    name: String,
    /// The commit the workspace must be at, checked against the server's repository.
    commit: String,
    /// Absolute path of the workspace on the server.
    workspace: String,
    /// Name of the language server to wait for.
    language_server: String,
    /// Progress token of the work that produces the disk-based diagnostics (`cargo check` for
    /// rust-analyzer). Measured apart: completions answer before it ends.
    diagnostics_progress_token: String,
    /// The completion that must answer for the language server to be ready, by name.
    readiness_probe: String,
    /// How long the language server must report no work before it may be ready.
    quiet_seconds: f64,
    ready_timeout_seconds: u64,
    pings: usize,
    warmup: usize,
    samples: usize,
    open_samples: usize,
    search_samples: usize,
    files: Vec<FileToOpen>,
    completions: Vec<Position>,
    definitions: Vec<Position>,
    hovers: Vec<Position>,
    searches: Vec<Search>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileToOpen {
    name: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Position {
    name: String,
    /// Relative to the workspace.
    path: String,
    /// Counted from 1, as editors show it.
    line: u32,
    /// Text of that line with `|` where the cursor goes, e.g. `self.items.|iter()`.
    cursor: String,
    /// What the answer must contain: a completion label, part of the path of the definition,
    /// or part of the hover text.
    expect: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    name: String,
    /// Searched as plain, case-sensitive text, outside ignored files, as Zed does by default.
    query: String,
}

#[derive(Clone, Copy)]
enum RequestKind {
    Completion,
    Definition,
    Hover,
}

impl RequestKind {
    fn name(self) -> &'static str {
        match self {
            Self::Completion => "completion",
            Self::Definition => "definition",
            Self::Hover => "hover",
        }
    }
}

impl Scenario {
    fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    fn absolute_path(&self, path: &str) -> PathBuf {
        Path::new(&self.workspace).join(path)
    }
}

/// What a run has measured so far.
struct Run {
    profile: String,
    started: Instant,
    measures: Vec<Measure>,
    counts: BTreeMap<String, u64>,
    meta: BTreeMap<String, String>,
    progress: Vec<ProgressSpan>,
    /// From the language server ready to the end of the warm requests.
    steady: Option<Range<Duration>>,
}

impl Run {
    fn record(&mut self, name: &str, samples: Vec<f64>) {
        let measure = Measure::milliseconds(name, &self.profile, samples);
        println!(
            "{name}: p50 {:.1} ms, p95 {:.1} ms ({} samples)",
            measure.p50,
            measure.p95,
            measure.samples.len()
        );
        self.measures.push(measure);
    }

    /// Records the time from the start of the connection.
    fn record_since_connection(&mut self, name: &str) -> Duration {
        let elapsed = self.started.elapsed();
        self.record(name, vec![milliseconds(elapsed)]);
        elapsed
    }

    fn count(&mut self, name: &str, count: usize) {
        self.counts.insert(name.to_string(), count as u64);
    }
}

pub async fn run(
    args: ScenarioArgs,
    dependencies: ProjectDependencies,
    cx: &mut AsyncApp,
) -> Result<()> {
    let scenario = Scenario::read(&args.scenario)?;
    let samples = args.samples.unwrap_or(scenario.samples);
    let mut meta = args.meta.iter().cloned().collect::<BTreeMap<_, _>>();
    meta.insert("scenario_commit".to_string(), scenario.commit.clone());

    let started = Instant::now();
    let memory = args
        .memory_command
        .clone()
        .map(|command| MemorySampler::start(command, started));
    let mut run = Run {
        profile: args.profile.clone(),
        started,
        measures: Vec::new(),
        counts: BTreeMap::new(),
        meta,
        progress: Vec::new(),
        steady: None,
    };

    let session = open_project(&args.connection, dependencies, cx).await?;
    run.record_since_connection("connect");
    let outcome = measure(&scenario, samples, args.warm_server, &session, &mut run, cx).await;
    shut_down(&session, cx).await;

    let results = Results {
        scenario: scenario.name.clone(),
        profile: args.profile,
        server_state: args.server_state,
        passes: 1,
        meta: run.meta,
        measures: run.measures,
        counts: run.counts,
        memory: memory
            .map(|sampler| sampler.stop(run.steady))
            .unwrap_or_default(),
        progress: run.progress,
    };
    println!();
    print!("{}", results.table());
    if !results.progress.is_empty() {
        println!("\n{} reported work (s since connection)", scenario.language_server);
        for span in &results.progress {
            let end = span
                .end_ms
                .map(|end| format!("{:>8.1}", end / 1000.0))
                .unwrap_or_else(|| "       —".to_string());
            println!(
                "  {:<40} {:>8.1} → {end}",
                span.title,
                span.start_ms / 1000.0
            );
        }
    }
    outcome?;
    if let Some(output) = &args.output {
        results.write(output)?;
        println!("\nWrote {}", output.display());
    }
    Ok(())
}

async fn measure(
    scenario: &Scenario,
    samples: usize,
    warm_server: bool,
    session: &Session,
    run: &mut Run,
    cx: &mut AsyncApp,
) -> Result<()> {
    let project = &session.project;

    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree(&scenario.workspace, true, cx)
        })
        .await?;
    trust(project, &worktree, cx);
    wait_for_scan(&worktree, cx).await;
    run.record_since_connection("tree");
    let (entries, files) =
        worktree.read_with(cx, |worktree, _| (worktree.entry_count(), worktree.file_count()));
    run.count("tree.entries", entries);
    run.count("tree.files", files);

    // The user opens a file as soon as the tree is there, which starts the language server.
    let monitor = ProgressMonitor::start(
        project,
        &scenario.language_server,
        &scenario.diagnostics_progress_token,
        warm_server,
        run.started,
        cx,
    );
    let probe = scenario
        .completions
        .iter()
        .find(|position| position.name == scenario.readiness_probe)
        .with_context(|| format!("no completion named {}", scenario.readiness_probe))?;
    let ready_timeout = Duration::from_secs(scenario.ready_timeout_seconds);
    let mut buffers = LanguageServerBuffers::default();
    let probe_buffer = buffers.open(project, scenario, &probe.path, cx).await?;
    let probe_offset = offset_of(probe, &probe_buffer, cx)?;

    let mut attempts = 0;
    loop {
        attempts += 1;
        match completion_labels(project, &probe_buffer, probe_offset, cx).await {
            Ok(labels) if !labels.is_empty() => break,
            Ok(_) => {}
            Err(error) => log::debug!("completion while the language server starts: {error:#}"),
        }
        monitor.ensure_running(&scenario.language_server)?;
        anyhow::ensure!(
            run.started.elapsed() < ready_timeout,
            "no completion {ready_timeout:?} after the connection"
        );
        cx.background_executor().timer(RETRY_INTERVAL).await;
    }
    run.record_since_connection("first_completion");
    run.count("first_completion.attempts", attempts);
    if let Some(seen_at) = monitor.state.borrow().seen_at {
        run.record("language_server_started", vec![milliseconds(seen_at)]);
    }

    let quiet = Duration::from_secs_f64(scenario.quiet_seconds);
    let ready_at = loop {
        monitor.ensure_running(&scenario.language_server)?;
        let now = run.started.elapsed();
        anyhow::ensure!(
            now < ready_timeout,
            "{} not ready {ready_timeout:?} after the connection",
            scenario.language_server
        );
        let idle_since = monitor.idle_since();
        if let Some(idle_since) = idle_since
            && now.saturating_sub(idle_since) >= quiet
        {
            match request(
                RequestKind::Completion,
                project,
                &probe_buffer,
                probe_offset,
                &probe.expect,
                cx,
            )
            .await
            {
                // The probe may answer only after new work started: then it is not ready yet.
                Ok(()) if monitor.idle_since() == Some(idle_since) => break idle_since,
                Ok(()) => {}
                Err(error) => log::info!("idle, but the readiness probe failed: {error:#}"),
            }
        }
        cx.background_executor().timer(READY_CHECK_INTERVAL).await;
    };
    run.record("language_server_ready", vec![milliseconds(ready_at)]);

    // Then it checks the workspace for its diagnostics. The warm requests wait for the end of
    // that check, so that they measure an idle server.
    let settled_at = loop {
        monitor.ensure_running(&scenario.language_server)?;
        let now = run.started.elapsed();
        anyhow::ensure!(
            now < ready_timeout,
            "{} still busy {ready_timeout:?} after the connection",
            scenario.language_server
        );
        if let Some(idle_since) = monitor.settled_since()
            && now.saturating_sub(idle_since) >= quiet
        {
            break idle_since;
        }
        cx.background_executor().timer(READY_CHECK_INTERVAL).await;
    };
    if monitor.state.borrow().diagnostics_seen {
        run.record("diagnostics_done", vec![milliseconds(settled_at)]);
    }

    let commit = head_commit(project, cx).await?;
    anyhow::ensure!(
        commit == scenario.commit,
        "{} is at {commit}, the scenario expects {}",
        scenario.workspace,
        scenario.commit
    );
    run.meta.insert("workspace_commit".to_string(), commit);

    // Once the language server has settled: the server is idle, as when the user opens files
    // and asks for completions later on.
    if let Some(remote_client) = &session.remote_client {
        let client = remote_client.read_with(cx, |remote_client, _| remote_client.proto_client());
        let mut round_trips = Vec::with_capacity(scenario.pings);
        for _ in 0..scenario.pings {
            let start = Instant::now();
            client.request(proto::Ping {}).await?;
            round_trips.push(milliseconds(start.elapsed()));
        }
        run.record("rtt", round_trips);
    }
    // Files that no editor holds open yet: their buffers are released between two openings.
    for file in &scenario.files {
        measure_opens(project, scenario, file, run, cx).await?;
    }


    for (kind, positions) in [
        (RequestKind::Completion, &scenario.completions),
        (RequestKind::Definition, &scenario.definitions),
        (RequestKind::Hover, &scenario.hovers),
    ] {
        for position in positions {
            let buffer = buffers.open(project, scenario, &position.path, cx).await?;
            let offset = offset_of(position, &buffer, cx)?;
            let name = format!("warm.{}.{}", kind.name(), position.name);
            for _ in 0..scenario.warmup {
                request(kind, project, &buffer, offset, &position.expect, cx)
                    .await
                    .with_context(|| format!("{name} (warm-up)"))?;
            }
            let mut times = Vec::with_capacity(samples);
            for _ in 0..samples {
                let start = Instant::now();
                request(kind, project, &buffer, offset, &position.expect, cx)
                    .await
                    .with_context(|| name.clone())?;
                times.push(milliseconds(start.elapsed()));
            }
            run.record(&name, times);
        }
    }
    run.steady = Some(settled_at..run.started.elapsed());

    for search in &scenario.searches {
        measure_search(project, search, scenario.search_samples, run, cx).await?;
    }
    run.progress = monitor.stop();
    Ok(())
}

/// The commit checked out in the workspace, as the client's git store sees it.
async fn head_commit(project: &Entity<Project>, cx: &mut AsyncApp) -> Result<String> {
    let deadline = Instant::now() + HEAD_COMMIT_TIMEOUT;
    loop {
        let commit = project.read_with(cx, |project, cx| {
            project
                .git_store()
                .read(cx)
                .repositories()
                .values()
                .find_map(|repository| {
                    repository
                        .read(cx)
                        .snapshot()
                        .head_commit
                        .map(|commit| commit.sha.to_string())
                })
        });
        if let Some(commit) = commit {
            return Ok(commit);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "no repository with a commit in the workspace after {HEAD_COMMIT_TIMEOUT:?}"
        );
        cx.background_executor().timer(READY_CHECK_INTERVAL).await;
    }
}

fn project_path(
    project: &Entity<Project>,
    scenario: &Scenario,
    path: &str,
    cx: &mut AsyncApp,
) -> Result<ProjectPath> {
    let absolute = scenario.absolute_path(path);
    project
        .read_with(cx, |project, cx| project.find_project_path(&absolute, cx))
        .with_context(|| format!("{} is not in the workspace", absolute.display()))
}

/// Opens a file again and again, from the request to the end of its parse on the client, with
/// the buffer released in between.
async fn measure_opens(
    project: &Entity<Project>,
    scenario: &Scenario,
    file: &FileToOpen,
    run: &mut Run,
    cx: &mut AsyncApp,
) -> Result<()> {
    let project_path = project_path(project, scenario, &file.path, cx)?;
    let already_open = project.read_with(cx, |project, cx| {
        project.get_open_buffer(&project_path, cx).is_some()
    });
    anyhow::ensure!(
        !already_open,
        "{} is already open, for a request of the scenario: opening it would measure nothing",
        file.path
    );
    let mut text_times = Vec::with_capacity(scenario.open_samples);
    let mut parsed_times = Vec::with_capacity(scenario.open_samples);
    let mut size = 0;
    for sample in 0..scenario.open_samples {
        let start = Instant::now();
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(project_path.clone(), cx))
            .await
            .with_context(|| format!("opening {}", file.path))?;
        text_times.push(milliseconds(start.elapsed()));
        wait_for_parse(&buffer, &file.path, cx).await?;
        parsed_times.push(milliseconds(start.elapsed()));
        size = buffer.read_with(cx, |buffer, _| buffer.len());
        drop(buffer);
        if !wait_for_release(project, &project_path, cx).await {
            log::warn!(
                "{} stays open once dropped: {} sample(s) only",
                file.path,
                sample + 1
            );
            break;
        }
    }
    run.count(&format!("open.{}.bytes", file.name), size);
    run.record(&format!("open.{}.text", file.name), text_times);
    run.record(&format!("open.{}.parsed", file.name), parsed_times);
    Ok(())
}

/// Waits until the buffer has its language and a complete syntax tree.
async fn wait_for_parse(buffer: &Entity<Buffer>, path: &str, cx: &mut AsyncApp) -> Result<()> {
    let deadline = Instant::now() + PARSE_TIMEOUT;
    loop {
        let parsed = buffer.read_with(cx, |buffer, _| {
            buffer.language().is_some()
                && *buffer.parse_status().borrow() == ParseStatus::Idle
                && buffer.snapshot().syntax_layers().next().is_some()
        });
        if parsed {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "{path} not parsed after {PARSE_TIMEOUT:?}"
        );
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

async fn wait_for_release(
    project: &Entity<Project>,
    project_path: &ProjectPath,
    cx: &mut AsyncApp,
) -> bool {
    let deadline = Instant::now() + RELEASE_TIMEOUT;
    while Instant::now() < deadline {
        let open = project.read_with(cx, |project, cx| {
            project.get_open_buffer(project_path, cx).is_some()
        });
        if !open {
            return true;
        }
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
    false
}

/// Buffers kept open and registered with their language servers, as an editor keeps them.
#[derive(Default)]
struct LanguageServerBuffers {
    buffers: HashMap<String, (Entity<Buffer>, OpenLspBufferHandle)>,
}

impl LanguageServerBuffers {
    async fn open(
        &mut self,
        project: &Entity<Project>,
        scenario: &Scenario,
        path: &str,
        cx: &mut AsyncApp,
    ) -> Result<Entity<Buffer>> {
        if let Some((buffer, _)) = self.buffers.get(path) {
            return Ok(buffer.clone());
        }
        let project_path = project_path(project, scenario, path, cx)?;
        let buffer = project
            .update(cx, |project, cx| project.open_buffer(project_path, cx))
            .await
            .with_context(|| format!("opening {path}"))?;
        // The client routes requests by the buffer's language.
        wait_for_parse(&buffer, path, cx).await?;
        let handle = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        self.buffers
            .insert(path.to_string(), (buffer.clone(), handle));
        Ok(buffer)
    }
}

fn offset_of(position: &Position, buffer: &Entity<Buffer>, cx: &mut AsyncApp) -> Result<usize> {
    let (before, after) = position
        .cursor
        .split_once('|')
        .with_context(|| format!("{}: no | in {:?}", position.name, position.cursor))?;
    let row = position
        .line
        .checked_sub(1)
        .with_context(|| format!("{}: lines start at 1", position.name))?;
    buffer.read_with(cx, |buffer, _| {
        anyhow::ensure!(
            row <= buffer.max_point().row,
            "{}: {} has no line {}",
            position.name,
            position.path,
            position.line
        );
        let start = Point::new(row, 0);
        let line = buffer
            .text_for_range(start..Point::new(row, buffer.line_len(row)))
            .collect::<String>();
        let column = line
            .find(&format!("{before}{after}"))
            .with_context(|| {
                format!(
                    "{}: line {} of {} is {line:?}, without {:?}",
                    position.name,
                    position.line,
                    position.path,
                    position.cursor
                )
            })?;
        Ok(buffer.point_to_offset(start) + column + before.len())
    })
}

/// Sends one request and checks that its answer contains what the scenario expects.
async fn request(
    kind: RequestKind,
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    offset: usize,
    expect: &str,
    cx: &mut AsyncApp,
) -> Result<()> {
    match kind {
        RequestKind::Completion => {
            let labels = completion_labels(project, buffer, offset, cx).await?;
            anyhow::ensure!(!labels.is_empty(), "no completion");
            anyhow::ensure!(
                labels.iter().any(|label| label.contains(expect)),
                "{} completions, none with {expect:?}",
                labels.len()
            );
        }
        RequestKind::Definition => {
            let links = project
                .update(cx, |project, cx| project.definitions(buffer, offset, cx))
                .await?
                .unwrap_or_default();
            anyhow::ensure!(!links.is_empty(), "no definition");
            let paths = links
                .iter()
                .filter_map(|link| {
                    link.target.buffer.read_with(cx, |buffer, cx| {
                        buffer
                            .file()
                            .map(|file| file.full_path(cx).to_string_lossy().into_owned())
                    })
                })
                .collect::<Vec<_>>();
            anyhow::ensure!(
                paths.iter().any(|path| path.contains(expect)),
                "definitions in {paths:?}, none in {expect:?}"
            );
        }
        RequestKind::Hover => {
            let hovers = project
                .update(cx, |project, cx| project.hover(buffer, offset, cx))
                .await
                .unwrap_or_default();
            let text = hovers
                .iter()
                .flat_map(|hover| hover.contents.iter())
                .map(|block| block.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::ensure!(!text.trim().is_empty(), "no hover");
            anyhow::ensure!(text.contains(expect), "hover without {expect:?}: {text:?}");
        }
    }
    Ok(())
}

async fn completion_labels(
    project: &Entity<Project>,
    buffer: &Entity<Buffer>,
    offset: usize,
    cx: &mut AsyncApp,
) -> Result<Vec<String>> {
    // As when the user asks for completions, rather than typing a trigger character.
    let context = lsp::CompletionContext {
        trigger_kind: lsp::CompletionTriggerKind::INVOKED,
        trigger_character: None,
    };
    let responses = project
        .update(cx, |project, cx| {
            project.completions(buffer, offset, context, cx)
        })
        .await?;
    Ok(responses
        .iter()
        .flat_map(|response| response.completions.iter())
        .map(|completion| completion.label.text.clone())
        .collect())
}

async fn measure_search(
    project: &Entity<Project>,
    search: &Search,
    samples: usize,
    run: &mut Run,
    cx: &mut AsyncApp,
) -> Result<()> {
    let mut first_times = Vec::with_capacity(samples);
    let mut done_times = Vec::with_capacity(samples);
    let mut counts = (0, 0, false);
    for _ in 0..samples {
        let query = SearchQuery::text(
            search.query.clone(),
            false,
            true,
            false,
            Default::default(),
            Default::default(),
            false,
            None,
        )?;
        let start = Instant::now();
        let results = project.update(cx, |project, cx| project.search(query, cx));
        let mut first = None;
        let (mut files, mut matches, mut limit_reached) = (0, 0, false);
        while let Ok(result) = results.rx.recv().await {
            match result {
                SearchResult::Buffer { ranges, .. } => {
                    first.get_or_insert_with(|| start.elapsed());
                    files += 1;
                    matches += ranges.len();
                }
                SearchResult::LimitReached => {
                    limit_reached = true;
                    break;
                }
                SearchResult::WaitingForScan | SearchResult::Searching => {}
            }
        }
        let first = first.with_context(|| format!("searching {:?} found nothing", search.query))?;
        first_times.push(milliseconds(first));
        done_times.push(milliseconds(start.elapsed()));
        counts = (files, matches, limit_reached);
    }
    let (files, matches, limit_reached) = counts;
    run.count(&format!("search.{}.files", search.name), files);
    run.count(&format!("search.{}.matches", search.name), matches);
    if limit_reached {
        run.count(&format!("search.{}.limit_reached", search.name), 1);
    }
    run.record(&format!("search.{}.first", search.name), first_times);
    run.record(&format!("search.{}.done", search.name), done_times);
    Ok(())
}

/// Follows the work that a language server reports to the client (its `$/progress`), which
/// is what Zed shows in its status bar. Each start and end comes as an event: the start and the
/// end of a short piece of work can reach the client together, which polling would miss.
struct ProgressMonitor {
    state: Rc<RefCell<ProgressState>>,
    _presence: Task<()>,
    _work: Subscription,
}

#[derive(Default)]
struct ProgressState {
    /// When the client first knew of the language server.
    seen_at: Option<Duration>,
    /// The language server was known, then disappeared: it stopped or crashed.
    lost: bool,
    diagnostics_token: String,
    work_seen: bool,
    diagnostics_seen: bool,
    /// When its last piece of work other than the diagnostics ended, if none is under way.
    idle_since: Option<Duration>,
    /// When its last piece of work ended, the diagnostics included, if none is under way.
    settled_since: Option<Duration>,
    /// Work under way, by progress token: index in `spans`, and whether it is the diagnostics.
    active: HashMap<String, (usize, bool)>,
    spans: Vec<ProgressSpan>,
}

impl ProgressMonitor {
    fn start(
        project: &Entity<Project>,
        server_name: &str,
        diagnostics_token: &str,
        warm_server: bool,
        started: Instant,
        cx: &mut AsyncApp,
    ) -> Self {
        let state = Rc::new(RefCell::new(ProgressState {
            diagnostics_token: diagnostics_token.to_string(),
            // A cold language server is idle until it starts working, which is not ready.
            work_seen: warm_server,
            ..ProgressState::default()
        }));
        let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
        let is_server = {
            let server_name = server_name.to_string();
            move |lsp_store: &LspStore, server_id: Option<LanguageServerId>| {
                lsp_store.language_server_statuses().any(|(id, status)| {
                    server_id.is_none_or(|server_id| server_id == id)
                        && status.name.0 == server_name.as_str()
                })
            }
        };
        let work = cx.update(|cx| {
            let state = state.clone();
            let is_server = is_server.clone();
            cx.subscribe(&lsp_store, move |lsp_store, event, cx| {
                let LspStoreEvent::LanguageServerUpdate {
                    language_server_id,
                    message,
                    ..
                } = event
                else {
                    return;
                };
                if !is_server(lsp_store.read(cx), Some(*language_server_id)) {
                    return;
                }
                let now = started.elapsed();
                match message {
                    proto::update_language_server::Variant::WorkStart(start) => {
                        state.borrow_mut().work_started(
                            format!("{:?}", start.token),
                            start.title.clone().unwrap_or_default(),
                            now,
                        );
                    }
                    proto::update_language_server::Variant::WorkEnd(end) => {
                        state
                            .borrow_mut()
                            .work_ended(&format!("{:?}", end.token), now);
                    }
                    _ => {}
                }
            })
        });
        let presence = cx.spawn({
            let state = state.clone();
            async move |cx| {
                loop {
                    let found = lsp_store.read_with(cx, |lsp_store, _| is_server(lsp_store, None));
                    state.borrow_mut().observe_presence(found, started.elapsed());
                    cx.background_executor()
                        .timer(PROGRESS_POLL_INTERVAL)
                        .await;
                }
            }
        });
        Self {
            state,
            _presence: presence,
            _work: work,
        }
    }

    fn idle_since(&self) -> Option<Duration> {
        let state = self.state.borrow();
        state.idle_since.filter(|_| state.work_seen)
    }

    fn settled_since(&self) -> Option<Duration> {
        let state = self.state.borrow();
        state.settled_since.filter(|_| state.work_seen)
    }

    fn ensure_running(&self, server_name: &str) -> Result<()> {
        anyhow::ensure!(
            !self.state.borrow().lost,
            "{server_name} stopped: out of memory? (docker compose logs, `dmesg` for an OOM kill)"
        );
        Ok(())
    }

    fn stop(self) -> Vec<ProgressSpan> {
        std::mem::take(&mut self.state.borrow_mut().spans)
    }
}

impl ProgressState {
    fn observe_presence(&mut self, found: bool, now: Duration) {
        if found {
            self.seen_at.get_or_insert(now);
            self.update_idle(now);
        } else {
            self.lost |= self.seen_at.is_some();
        }
    }

    fn work_started(&mut self, token: String, title: String, now: Duration) {
        if self.active.contains_key(&token) {
            return;
        }
        let diagnostics =
            !self.diagnostics_token.is_empty() && token.contains(&self.diagnostics_token);
        self.active.insert(token, (self.spans.len(), diagnostics));
        self.spans.push(ProgressSpan {
            title,
            start_ms: milliseconds(now),
            end_ms: None,
        });
        if diagnostics {
            self.diagnostics_seen = true;
        } else {
            self.work_seen = true;
        }
        self.update_idle(now);
    }

    fn work_ended(&mut self, token: &str, now: Duration) {
        if let Some((index, _)) = self.active.remove(token)
            && let Some(span) = self.spans.get_mut(index)
        {
            span.end_ms = Some(milliseconds(now));
        }
        self.update_idle(now);
    }

    fn update_idle(&mut self, now: Duration) {
        if self.active.values().any(|(_, diagnostics)| !diagnostics) {
            self.idle_since = None;
        } else {
            self.idle_since.get_or_insert(now);
        }
        if self.active.is_empty() {
            self.settled_since.get_or_insert(now);
        } else {
            self.settled_since = None;
        }
    }
}

/// Samples the memory of the server on a thread of its own, by running a shell command.
struct MemorySampler {
    stop: Arc<AtomicBool>,
    samples: mpsc::Receiver<(Duration, BTreeMap<String, u64>)>,
    thread: Option<JoinHandle<()>>,
}

impl MemorySampler {
    fn start(command: String, started: Instant) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, samples) = mpsc::channel();
        let thread = std::thread::spawn({
            let stop = stop.clone();
            move || {
                while !stop.load(Ordering::Relaxed) {
                    // Blocking is what this thread is for: it keeps the command off the
                    // executors that the measures run on.
                    #[allow(clippy::disallowed_methods)]
                    let output = Command::new("sh").arg("-c").arg(&command).output();
                    match output {
                        Ok(output) if output.status.success() => {
                            let kibibytes = memory_by_kind(&String::from_utf8_lossy(&output.stdout));
                            if sender.send((started.elapsed(), kibibytes)).is_err() {
                                return;
                            }
                        }
                        Ok(output) => log::warn!(
                            "the memory command failed ({}): {}",
                            output.status,
                            String::from_utf8_lossy(&output.stderr).trim()
                        ),
                        Err(error) => log::warn!("cannot run the memory command: {error}"),
                    }
                    let next = Instant::now() + MEMORY_INTERVAL;
                    while Instant::now() < next && !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        });
        Self {
            stop,
            samples,
            thread: Some(thread),
        }
    }

    /// Peak over the whole run, and median over `steady`, by kind of process.
    fn stop(mut self, steady: Option<Range<Duration>>) -> BTreeMap<String, MemoryUse> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            log::warn!("the memory sampler panicked");
        }
        let samples = self.samples.try_iter().collect::<Vec<_>>();
        let kinds = samples
            .iter()
            .flat_map(|(_, kibibytes)| kibibytes.keys().cloned())
            .collect::<HashSet<_>>();
        kinds
            .into_iter()
            .map(|kind| {
                let value = |kibibytes: &BTreeMap<String, u64>| {
                    kibibytes.get(&kind).copied().unwrap_or(0) as f64 / 1024.0
                };
                let peak_mib = samples
                    .iter()
                    .map(|(_, kibibytes)| value(kibibytes))
                    .fold(0.0, f64::max);
                let steady_values = samples
                    .iter()
                    .filter(|(at, _)| steady.as_ref().is_some_and(|steady| steady.contains(at)))
                    .map(|(_, kibibytes)| value(kibibytes))
                    .collect::<Vec<_>>();
                let steady_mib = if steady_values.is_empty() {
                    samples.last().map(|(_, kibibytes)| value(kibibytes)).unwrap_or(0.0)
                } else {
                    percentile(&steady_values, 0.5)
                };
                (
                    kind,
                    MemoryUse {
                        peak_mib,
                        steady_mib,
                    },
                )
            })
            .collect()
    }
}

/// Sums the lines `<KiB> <command line>` by kind of process.
fn memory_by_kind(output: &str) -> BTreeMap<String, u64> {
    let mut kibibytes = BTreeMap::new();
    for line in output.lines() {
        let Some((size, command)) = line.trim().split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(size) = size.parse::<u64>() else {
            continue;
        };
        let kind = process_kind(command.trim());
        // Pages shared between processes count once per process: an upper bound.
        if kind != "container" {
            *kibibytes.entry("sum of the processes".to_string()).or_default() += size;
        }
        *kibibytes.entry(kind).or_default() += size;
    }
    kibibytes
}

fn process_kind(command: &str) -> String {
    if command == "container" {
        return command.to_string();
    }
    if command.contains("proc-macro-srv") {
        return "rust-analyzer proc-macro-srv".to_string();
    }
    if command.contains("rust-analyzer") {
        return "rust-analyzer".to_string();
    }
    for binary in ["zed-web-server", "remote-server"] {
        if let Some((_, arguments)) = command.split_once(&format!("{binary} ")) {
            let subcommand = arguments.split_whitespace().next().unwrap_or_default();
            return format!("{binary} {subcommand}");
        }
    }
    "other".to_string()
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_summed_by_kind() {
        let kibibytes = memory_by_kind(
            "  2048 /home/dev/.local/share/zed/languages/rust-analyzer/rust-analyzer-2026-12-08\n\
             1024 /usr/local/rustup/toolchains/nightly/libexec/rust-analyzer-proc-macro-srv\n\
             512 /opt/zed-web/zed-web-server run --log-file x\n\
             256 /opt/zed-web/zed-web-server proxy --identifier y\n\
             128 /bin/bash\n\
             4096 container\n\
             garbage\n",
        );
        assert_eq!(kibibytes["rust-analyzer"], 2048);
        assert_eq!(kibibytes["rust-analyzer proc-macro-srv"], 1024);
        assert_eq!(kibibytes["zed-web-server run"], 512);
        assert_eq!(kibibytes["zed-web-server proxy"], 256);
        assert_eq!(kibibytes["other"], 128);
        assert_eq!(kibibytes["container"], 4096);
        assert_eq!(
            kibibytes["sum of the processes"],
            2048 + 1024 + 512 + 256 + 128
        );
    }

    #[test]
    fn progress_spans_follow_tokens() {
        let mut state = ProgressState {
            diagnostics_token: "flycheck".to_string(),
            ..ProgressState::default()
        };
        let at = Duration::from_millis;
        state.observe_presence(true, at(1));
        assert_eq!(state.seen_at, Some(at(1)));
        assert!(!state.work_seen);
        state.work_started("a".to_string(), "title a".to_string(), at(2));
        state.work_started("b".to_string(), "title b".to_string(), at(3));
        assert_eq!(state.idle_since, None);
        state.work_ended("a", at(4));
        // The start and the end of a short piece of work, delivered together.
        state.work_started("c".to_string(), "title c".to_string(), at(5));
        state.work_ended("c", at(5));
        state.work_ended("b", at(5));
        state.observe_presence(true, at(6));
        assert_eq!(state.idle_since, Some(at(5)));
        let spans = state
            .spans
            .iter()
            .map(|span| (span.title.as_str(), span.start_ms, span.end_ms))
            .collect::<Vec<_>>();
        assert_eq!(
            spans,
            vec![
                ("title a", 2.0, Some(4.0)),
                ("title b", 3.0, Some(5.0)),
                ("title c", 5.0, Some(5.0))
            ]
        );
        state.work_started("flycheck/0".to_string(), "cargo check".to_string(), at(7));
        assert!(state.diagnostics_seen);
        assert_eq!(state.idle_since, Some(at(5)));
        assert_eq!(state.settled_since, None);
        state.work_ended("flycheck/0", at(8));
        assert_eq!(state.settled_since, Some(at(8)));
        state.observe_presence(false, at(9));
        assert!(state.lost);
    }
}
