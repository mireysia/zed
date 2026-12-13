//! Benchmarks of a Zed project, local or remote, in a headless GPUI application.
//!
//! Without a subcommand, times one project search. `scenario` measures what a user waits for in
//! a remote workspace (see `scenario.rs`), and `report` merges, prints and compares those
//! measures (see `report.rs`).

mod report;
mod scenario;

use std::{
    cell::RefCell,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow};
use askpass::EncryptedPassword;
use clap::{Args, Parser, Subcommand};
use client::{Client, UserStore, proto};
use collections::HashSet;
use futures::{AsyncReadExt as _, FutureExt as _, channel::oneshot};
use gpui::{App, AppContext as _, AsyncApp, Entity};
use http_client::{AsyncBody, FakeHttpClient, HttpClient, HttpClientWithUrl, Response};
use language::LanguageRegistry;
use managed_resources::ManagedResourceStore;
use project::{
    Fs, Project, RealFs, Worktree,
    search::{SearchQuery, SearchResult},
    trusted_worktrees::{PathTrust, TrustedWorktrees},
};
use release_channel::ReleaseChannel;
use remote::{
    ConnectionIdentifier, RemoteClient, RemoteClientDelegate, RemoteConnectionOptions,
    SshConnectionOptions, WebTransportConnectionOptions,
};
use reqwest_client::ReqwestClient;
use semver::Version;

/// How often a condition that no event reports is checked, such as the end of a remote scan.
const POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Benchmarks of a Zed project, local or remote: a project search by default.
#[derive(Parser)]
#[command(args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    search: SearchArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Runs a scenario file against a workspace and records its measures.
    Scenario(scenario::ScenarioArgs),
    /// Merges the measures of several passes, prints them, and fails on a regression from a
    /// baseline.
    Report(report::ReportArgs),
}

#[derive(Args)]
struct SearchArgs {
    /// List of worktrees to run the search against.
    worktrees: Vec<String>,
    #[clap(short)]
    query: Option<String>,
    /// Askpass socket for SSH authentication
    #[clap(long)]
    askpass: Option<String>,
    /// Treat query as a regex.
    #[clap(short, long)]
    regex: bool,
    /// Matches have to be standalone words.
    #[clap(long)]
    whole_word: bool,
    /// Make matching case-sensitive.
    #[clap(long, default_value_t = false)]
    case_sensitive: bool,
    /// Include gitignored files in the search.
    #[clap(long)]
    include_ignored: bool,
    #[command(flatten)]
    connection: ConnectionArgs,
}

// Where the project lives: on this machine without any of these options. Not a doc comment: clap
// would show it as the description of every command that flattens these options.
#[derive(Args, Clone)]
pub(crate) struct ConnectionArgs {
    /// SSH destination of a remote project, e.g. `user@host`.
    #[clap(long, conflicts_with = "web_transport")]
    ssh: Option<String>,
    /// Base URL of a `zed-web-server serve` endpoint, e.g. `https://127.0.0.1:4434`. The access
    /// token is read from ZED_WEB_TOKEN, never from the command line, where `ps` shows it.
    #[clap(long)]
    web_transport: Option<String>,
    /// SHA-256 of the server's self-signed certificate. Read from the server's `/zed/dev-info`
    /// when omitted, as the web client's pre-test does.
    #[clap(long, requires = "web_transport")]
    certificate_hash: Option<String>,
}

impl ConnectionArgs {
    /// `host:port` of the WebTransport server, whose HTTP routes the benchmark may reach.
    fn web_server_authority(&self) -> Result<Option<String>> {
        self.web_transport
            .as_deref()
            .map(|url| Ok(WebTransportConnectionOptions::new(url, None)?.display_name()))
            .transpose()
    }
}

/// What `Project::local` and `Project::remote` need, set up as Zed desktop does.
pub(crate) struct ProjectDependencies {
    client: Arc<Client>,
    node: Entity<ManagedResourceStore>,
    user_store: Entity<UserStore>,
    languages: Arc<LanguageRegistry>,
    fs: Arc<dyn Fs>,
}

/// A project and, when it is remote, the connection it runs on.
pub(crate) struct Session {
    pub project: Entity<Project>,
    pub remote_client: Option<Entity<RemoteClient>>,
}

struct BenchmarkRemoteClient;
impl RemoteClientDelegate for BenchmarkRemoteClient {
    fn ask_password(
        &self,
        prompt: String,
        tx: oneshot::Sender<EncryptedPassword>,
        _cancellation: oneshot::Receiver<()>,
        _cx: &mut gpui::AsyncApp,
    ) {
        eprintln!("SSH asking for password: {}", prompt);
        match rpassword::prompt_password(&prompt) {
            Ok(password) => match EncryptedPassword::try_from(password.as_ref()) {
                Ok(encrypted) => {
                    if tx.send(encrypted).is_err() {
                        eprintln!("Failed to send password");
                    }
                }
                Err(e) => eprintln!("Failed to encrypt password: {e}"),
            },
            Err(e) => eprintln!("Failed to read password: {e}"),
        }
    }

    fn get_download_url(
        &self,
        _platform: remote::RemotePlatform,
        _release_channel: ReleaseChannel,
        _version: Option<Version>,
        _cx: &mut gpui::AsyncApp,
    ) -> gpui::Task<gpui::Result<Option<String>>> {
        gpui::Task::ready(Err(anyhow!(
            "the benchmark does not download the remote server"
        )))
    }

    fn download_server_binary_locally(
        &self,
        _platform: remote::RemotePlatform,
        _release_channel: ReleaseChannel,
        _version: Option<Version>,
        _cx: &mut gpui::AsyncApp,
    ) -> gpui::Task<gpui::Result<std::path::PathBuf>> {
        gpui::Task::ready(Err(anyhow!(
            "the benchmark does not download the remote server"
        )))
    }

    fn set_status(&self, status: Option<&str>, _: &mut gpui::AsyncApp) {
        if let Some(status) = status {
            println!("Remote status: {status}");
        }
    }
}

fn main() -> Result<(), anyhow::Error> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Report(args)) => report::run(args),
        Some(Command::Scenario(args)) => {
            let connection = args.connection.clone();
            run_in_app(connection, move |dependencies, cx| {
                scenario::run(args, dependencies, cx).boxed_local()
            })
        }
        None => {
            let args = cli.search;
            if let Some(socket) = &args.askpass {
                askpass::main(socket);
                return Ok(());
            }
            let connection = args.connection.clone();
            let query = search_query(&args)?;
            run_in_app(connection, move |dependencies, cx| {
                search(args.worktrees, query, args.connection, dependencies, cx).boxed_local()
            })
        }
    }
}

/// Runs `body` in a headless application with real executors, and returns its result once the
/// application quits.
fn run_in_app(
    connection: ConnectionArgs,
    body: impl FnOnce(
        ProjectDependencies,
        &mut AsyncApp,
    ) -> futures::future::LocalBoxFuture<'_, Result<()>>
    + 'static,
) -> Result<()> {
    let web_server_authority = connection.web_server_authority()?;
    let result = Rc::new(RefCell::new(None));
    gpui_platform::headless().run({
        let result = result.clone();
        move |cx| {
            let dependencies = init(web_server_authority, cx);
            cx.spawn(async move |cx| {
                let outcome = body(dependencies, cx).await;
                // On macOS, quitting ends the process before `run` returns the outcome.
                if let Err(error) = &outcome {
                    eprintln!("Error: {error:#}");
                }
                result.replace(Some(outcome));
                cx.update(|cx| cx.quit());
            })
            .detach();
        }
    });
    result
        .take()
        .unwrap_or_else(|| Err(anyhow!("the application quit before the benchmark ended")))
}

fn init(web_server_authority: Option<String>, cx: &mut App) -> ProjectDependencies {
    release_channel::init_test(Version::new(0, 0, 0), ReleaseChannel::Dev, cx);
    settings::init(cx);
    // The WebTransport connection runs its QUIC endpoint on Tokio.
    gpui_tokio::init(cx);
    cx.set_http_client(http_client(web_server_authority));
    let client = Client::production(cx);
    Project::init(&client, cx);
    // As in Zed desktop, which starts with the paths trusted in its database: none here. A
    // remote server then starts no language server until the client trusts the worktree.
    project::trusted_worktrees::init(Default::default(), cx);
    let node = cx.new(|_| ManagedResourceStore::default());
    let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
    let languages = Arc::new(LanguageRegistry::new(cx.background_executor().clone()));
    let fs: Arc<dyn Fs> = RealFs::new(None, cx.background_executor().clone());
    // As in Zed desktop. Without them, a remote buffer has no language, so the client knows no
    // language server for it and sends it no request: a completion comes back empty at once.
    languages::init(languages.clone(), fs.clone(), node.clone(), cx);
    ProjectDependencies {
        client,
        node,
        user_store,
        languages,
        fs,
    }
}

/// Requests to the WebTransport server (ticket, `/zed/dev-info`) go out; any other request,
/// such as those of the collaboration client or of registries, gets a 404, so that nothing
/// else on the network takes part in the measures.
fn http_client(web_server_authority: Option<String>) -> Arc<HttpClientWithUrl> {
    let reqwest = web_server_authority
        .as_ref()
        .map(|_| Arc::new(ReqwestClient::new()));
    FakeHttpClient::create(move |request| {
        let forward_to = reqwest.clone().filter(|_| {
            request.uri().authority().map(|authority| authority.as_str())
                == web_server_authority.as_deref()
        });
        async move {
            match forward_to {
                Some(client) => client.send(request).await,
                None => Ok(Response::builder().status(404).body(AsyncBody::default())?),
            }
        }
    })
}

/// Connects to the project described by `connection`, as Zed desktop does.
pub(crate) async fn open_project(
    connection: &ConnectionArgs,
    dependencies: ProjectDependencies,
    cx: &mut AsyncApp,
) -> Result<Session> {
    let ProjectDependencies {
        client,
        node,
        user_store,
        languages,
        fs,
    } = dependencies;
    let options = if let Some(ssh_target) = &connection.ssh {
        println!("Setting up SSH connection for {ssh_target}");
        Some(RemoteConnectionOptions::from(
            SshConnectionOptions::parse_command_line(ssh_target)?,
        ))
    } else if let Some(url) = &connection.web_transport {
        let certificate_hash = match &connection.certificate_hash {
            Some(hash) => hash.clone(),
            None => certificate_hash(url, cx).await?,
        };
        println!("Setting up WebTransport connection to {url}");
        Some(RemoteConnectionOptions::WebTransport(
            WebTransportConnectionOptions::new(url, Some(certificate_hash))?,
        ))
    } else {
        None
    };

    let Some(options) = options else {
        println!("Setting up local project");
        let project = cx.update(|cx| {
            Project::local(
                client,
                node,
                user_store,
                languages,
                fs,
                Some(Default::default()),
                project::LocalProjectFlags {
                    init_worktree_trust: false,
                    ..Default::default()
                },
                cx,
            )
        });
        return Ok(Session {
            project,
            remote_client: None,
        });
    };

    let delegate = Arc::new(BenchmarkRemoteClient);
    let remote_connection = remote::connect(options, delegate.clone(), cx).await?;
    // Dropping the sender would cancel the connection.
    let (_cancel, cancellation) = oneshot::channel();
    let remote_client = cx
        .update(|cx| {
            RemoteClient::new(
                ConnectionIdentifier::setup(),
                remote_connection,
                cancellation,
                delegate,
                cx,
            )
        })
        .await?
        .context("the remote connection was cancelled")?;
    let project = cx.update(|cx| {
        Project::remote(
            remote_client.clone(),
            client,
            node,
            user_store,
            languages,
            fs,
            // As Zed desktop: the client tracks the trust of the worktrees, and passes it on.
            true,
            cx,
        )
    });
    Ok(Session {
        project,
        remote_client: Some(remote_client),
    })
}

/// The hash of a development server's self-signed certificate, from its `/zed/dev-info`.
async fn certificate_hash(url: &str, cx: &mut AsyncApp) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct DevInfo {
        certificate_hash: Option<String>,
    }

    let authority = WebTransportConnectionOptions::new(url, None)?.display_name();
    let dev_info_url = format!("http://{authority}/zed/dev-info");
    let http_client = cx.update(|cx| cx.http_client());
    let mut response = http_client
        .get(&dev_info_url, AsyncBody::empty(), false)
        .await
        .with_context(|| format!("requesting {dev_info_url}"))?;
    let mut body = String::new();
    response.body_mut().read_to_string(&mut body).await?;
    anyhow::ensure!(
        response.status().is_success(),
        "{dev_info_url} answered {}: pass --certificate-hash",
        response.status()
    );
    serde_json::from_str::<DevInfo>(&body)
        .with_context(|| format!("parsing {dev_info_url}"))?
        .certificate_hash
        .with_context(|| {
            format!("{dev_info_url} has no certificate hash: pass --certificate-hash")
        })
}

/// Waits until the worktree holds its whole first scan.
pub(crate) async fn wait_for_scan(worktree: &Entity<Worktree>, cx: &mut AsyncApp) {
    let scan_complete = worktree.update(cx, |worktree, _| {
        worktree.as_local().map(|local| local.scan_complete())
    });
    if let Some(scan_complete) = scan_complete {
        scan_complete.await;
        return;
    }
    // A remote worktree only completes a scan with the server's last update of that scan.
    while worktree.read_with(cx, |worktree, _| worktree.completed_scan_id()) == 0 {
        cx.background_executor().timer(POLL_INTERVAL).await;
    }
}

/// Trusts the worktree, as the user does from the banner of Zed's restricted mode: until then, a
/// remote server starts no language server for it.
pub(crate) fn trust(project: &Entity<Project>, worktree: &Entity<Worktree>, cx: &mut AsyncApp) {
    cx.update(|cx| {
        let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) else {
            return;
        };
        let worktree_store = project.read(cx).worktree_store();
        let worktree_id = worktree.read(cx).id();
        trusted_worktrees.update(cx, |trusted_worktrees, cx| {
            trusted_worktrees.trust(
                &worktree_store,
                HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                cx,
            );
        });
    });
}

/// Asks the server to exit, as Zed does when its window closes, so that no project server and
/// language server stay behind to weigh on the next measures.
pub(crate) async fn shut_down(session: &Session, cx: &mut AsyncApp) {
    let Some(remote_client) = &session.remote_client else {
        return;
    };
    let shutdown = remote_client.update(cx, |remote_client, cx| {
        remote_client.shutdown_processes(
            Some(proto::ShutdownRemoteServer {}),
            cx.background_executor().clone(),
        )
    });
    if let Some(shutdown) = shutdown {
        let timeout = cx.background_executor().timer(Duration::from_secs(10));
        futures::select! {
            () = shutdown.fuse() => {}
            () = timeout.fuse() => log::warn!("the remote server did not confirm its shutdown"),
        }
    }
}

fn search_query(args: &SearchArgs) -> Result<SearchQuery> {
    let query = args
        .query
        .clone()
        .ok_or_else(|| anyhow!("-q/--query is required"))?;
    if args.regex {
        SearchQuery::regex(
            query,
            args.whole_word,
            args.case_sensitive,
            args.include_ignored,
            false,
            Default::default(),
            Default::default(),
            false,
            None,
        )
    } else {
        SearchQuery::text(
            query,
            args.whole_word,
            args.case_sensitive,
            args.include_ignored,
            Default::default(),
            Default::default(),
            false,
            None,
        )
    }
}

async fn search(
    worktrees: Vec<String>,
    query: SearchQuery,
    connection: ConnectionArgs,
    dependencies: ProjectDependencies,
    cx: &mut AsyncApp,
) -> Result<()> {
    let session = open_project(&connection, dependencies, cx).await?;
    let project = session.project.clone();
    println!("Loading worktrees");
    let worktrees = project.update(cx, |this, cx| {
        worktrees
            .into_iter()
            .map(|worktree| this.find_or_create_worktree(worktree, true, cx))
            .collect::<Vec<_>>()
    });
    let worktrees = futures::future::join_all(worktrees)
        .await
        .into_iter()
        .collect::<Result<Vec<_>, anyhow::Error>>()?;
    for (worktree, _) in &worktrees {
        trust(&project, worktree, cx);
        wait_for_scan(worktree, cx).await;
    }
    println!("Worktrees loaded");

    println!("Starting a project search");
    let timer = Instant::now();
    let mut first_match = None;
    let matches = project.update(cx, |this, cx| this.search(query, cx));
    let mut matched_files = 0;
    let mut matched_chunks = 0;
    while let Ok(match_result) = matches.rx.recv().await {
        match match_result {
            SearchResult::Buffer { ranges, .. } => {
                if first_match.is_none() {
                    let time = timer.elapsed();
                    first_match = Some(time);
                    println!("First match found after {time:?}");
                }
                matched_files += 1;
                matched_chunks += ranges.len();
            }
            SearchResult::LimitReached => break,
            SearchResult::WaitingForScan | SearchResult::Searching => continue,
        }
    }
    let elapsed = timer.elapsed();
    println!(
        "Finished project search after {elapsed:?}. Matched {matched_files} files and {matched_chunks} excerpts"
    );
    shut_down(&session, cx).await;
    Ok(())
}
