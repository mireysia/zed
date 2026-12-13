//! A project server of `zed-web-server serve --prewarm` starts the language servers of the
//! workspace before any client asks for them, so that the first client finds them indexed. It
//! writes its status for the readiness route of `serve` in any case.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::Result;
use collections::{HashMap, HashSet, hash_map};
use gpui::{App, AsyncApp, Context, TaskExt as _, WeakEntity};
use language::{BufferId, LanguageName, LanguageRegistry};
use lsp::LanguageServerId;
use project::{
    ProjectPath,
    trusted_worktrees::{PathTrust, TrustedWorktrees},
};
use util::rel_path::RelPath;
use worktree::Worktree;

use super::HeadlessProject;
use crate::project_server_status::{
    LanguageServerStatus, PrewarmState, PrewarmStatus, PrewarmedLanguage, ProjectServerStatus,
    unix_time_ms,
};

const STATUS_INTERVAL: Duration = Duration::from_millis(250);

/// The languages that `--prewarm` names: `all`, or names such as `rust,python`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrewarmLanguages {
    All,
    Only(Vec<String>),
}

impl PrewarmLanguages {
    pub fn parse(spec: &str) -> Self {
        let names = spec
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>();
        if names.is_empty() || names.iter().any(|name| name.eq_ignore_ascii_case("all")) {
            Self::All
        } else {
            Self::Only(names)
        }
    }

    fn includes(&self, language: &LanguageName) -> bool {
        match self {
            Self::All => true,
            Self::Only(names) => names
                .iter()
                .any(|name| name.eq_ignore_ascii_case(language.as_ref())),
        }
    }
}

pub(crate) struct Prewarm {
    state: PrewarmState,
    /// The languages, and the buffer that a language server of each must open.
    languages: Vec<(LanguageName, BufferId)>,
}

impl HeadlessProject {
    /// Opens the workspace and, for each language among `languages` that has files in it and a
    /// language server, one of its files, which stays open in its language servers.
    pub fn prewarm(&mut self, languages: PrewarmLanguages, cx: &mut Context<Self>) {
        let Some(workspace) = self.served_workspace() else {
            return;
        };
        self.prewarm = Some(Prewarm {
            state: PrewarmState::Running,
            languages: Vec::new(),
        });
        cx.spawn(async move |this, cx| {
            let state = match Self::run_prewarm(&this, workspace, &languages, cx).await {
                Ok(()) => PrewarmState::Done,
                Err(error) => {
                    log::error!("prewarming the workspace failed: {error:#}");
                    PrewarmState::Failed
                }
            };
            this.update(cx, |this, _| {
                if let Some(prewarm) = &mut this.prewarm {
                    prewarm.state = state;
                }
            })
        })
        .detach_and_log_err(cx);
    }

    async fn run_prewarm(
        this: &WeakEntity<Self>,
        workspace: PathBuf,
        languages: &PrewarmLanguages,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let (worktree_store, buffer_store, lsp_store, registry) =
            this.read_with(cx, |this, _| {
                (
                    this.worktree_store.clone(),
                    this.buffer_store.clone(),
                    this.lsp_store.clone(),
                    this.languages.clone(),
                )
            })?;
        // Without a client, the worktree store allocates the id itself.
        let worktree = worktree_store
            .update(cx, |worktree_store, cx| {
                worktree_store.create_worktree(&workspace, true, cx)
            })
            .await?;
        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        // Language servers otherwise wait for a client to trust the workspace. Prewarming it is
        // the consent of the operator to run them, and so its build scripts and macros.
        cx.update(|cx| {
            if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
                trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                    trusted_worktrees.trust(
                        &worktree_store,
                        HashSet::from_iter([PathTrust::Worktree(worktree_id)]),
                        cx,
                    )
                });
            }
        });
        let scan_complete = worktree.read_with(cx, |worktree, _| {
            worktree.as_local().map(|worktree| worktree.scan_complete())
        });
        if let Some(scan_complete) = scan_complete {
            scan_complete.await;
        }

        let files = worktree.read_with(cx, |worktree, _| {
            choose_files(worktree, &registry, languages)
        });
        if files.is_empty() {
            log::info!("prewarming: no file has a language server in {workspace:?}");
        }
        for (language, path) in files {
            log::info!("prewarming {language} with {:?}", path.as_unix_str());
            let buffer = buffer_store
                .update(cx, |buffer_store, cx| {
                    buffer_store.open_buffer(ProjectPath { worktree_id, path }, cx)
                })
                .await?;
            let registration = lsp_store.update(cx, |lsp_store, cx| {
                lsp_store.register_buffer_with_language_servers(&buffer, HashSet::default(), cx)
            });
            this.update(cx, |this, cx| {
                let buffer_id = buffer.read(cx).remote_id();
                this.pin_buffer(buffer, registration, cx);
                if let Some(prewarm) = &mut this.prewarm {
                    prewarm.languages.push((language, buffer_id));
                }
            })?;
        }
        Ok(())
    }

    /// Writes the status of the project server to `path` whenever it changes.
    pub fn write_status_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.status_writer = Some(cx.spawn(async move |this, cx| {
            let mut idle_since = HashMap::default();
            let mut written = None;
            loop {
                let Ok(status) = this.update(cx, |this, cx| this.status(&mut idle_since, cx))
                else {
                    return;
                };
                if written.as_ref() != Some(&status) {
                    match write_atomically(&path, &status) {
                        Ok(()) => written = Some(status),
                        Err(error) => log::warn!("writing the status {path:?}: {error:#}"),
                    }
                }
                cx.background_executor().timer(STATUS_INTERVAL).await;
            }
        }));
    }

    /// The status of the project server. `idle_since` keeps, from one call to the next, since when
    /// each language server reports no work.
    fn status(
        &self,
        idle_since: &mut HashMap<LanguageServerId, u64>,
        cx: &App,
    ) -> ProjectServerStatus {
        let now = unix_time_ms(SystemTime::now());
        let lsp_store = self.lsp_store.read(cx);
        let mut language_servers = Vec::new();
        let mut running = HashSet::default();
        for (server_id, status) in lsp_store.language_server_statuses() {
            running.insert(server_id);
            let work = status
                .pending_work
                .values()
                .filter(|progress| !progress.is_disk_based_diagnostics_progress)
                .map(|progress| progress.title.clone().unwrap_or_else(|| "work".to_string()))
                .collect::<Vec<_>>();
            let idle_since_ms = if work.is_empty() {
                Some(*idle_since.entry(server_id).or_insert(now))
            } else {
                idle_since.remove(&server_id);
                None
            };
            language_servers.push(LanguageServerStatus {
                id: server_id.to_proto(),
                name: status.name.to_string(),
                work,
                idle_since_ms,
            });
        }
        idle_since.retain(|server_id, _| running.contains(server_id));
        let prewarm = self.prewarm.as_ref().map(|prewarm| PrewarmStatus {
            state: prewarm.state,
            languages: prewarm
                .languages
                .iter()
                .map(|(language, buffer_id)| PrewarmedLanguage {
                    name: language.to_string(),
                    started: lsp_store
                        .language_server_ids_for_opened_buffer(*buffer_id)
                        .is_some_and(|servers| !servers.is_empty()),
                })
                .collect(),
        });
        ProjectServerStatus {
            pid: std::process::id(),
            prewarm,
            language_servers,
        }
    }
}

/// One file of each language that has a language server, among `languages`: the least deep,
/// then the first in the order of paths. Zed starts rust-analyzer at the outermost `Cargo.toml`
/// above a file, so in a workspace with a `Cargo.toml` at its root any Rust file starts the
/// server that the files of the user will use; the least deep file is the most likely to do so
/// in a repository with several roots.
fn choose_files(
    worktree: &Worktree,
    registry: &Arc<LanguageRegistry>,
    languages: &PrewarmLanguages,
) -> Vec<(LanguageName, Arc<RelPath>)> {
    let mut chosen = HashMap::<LanguageName, Arc<RelPath>>::default();
    let mut skipped = HashSet::<LanguageName>::default();
    for entry in worktree.files(false, 0) {
        let Some(language) = entry
            .path
            .extension()
            .and_then(|extension| registry.language_name_for_extension(extension))
        else {
            continue;
        };
        if skipped.contains(&language) {
            continue;
        }
        if !chosen.contains_key(&language)
            && (!languages.includes(&language) || registry.lsp_adapters(&language).is_empty())
        {
            skipped.insert(language);
            continue;
        }
        let depth = entry.path.components().count();
        match chosen.entry(language) {
            hash_map::Entry::Vacant(vacant) => {
                vacant.insert(entry.path.clone());
            }
            hash_map::Entry::Occupied(mut occupied) => {
                if depth < occupied.get().components().count() {
                    occupied.insert(entry.path.clone());
                }
            }
        }
    }
    let mut chosen = chosen.into_iter().collect::<Vec<_>>();
    chosen.sort_by(|(left, _), (right, _)| left.as_ref().cmp(right.as_ref()));
    chosen
}

/// Writes then renames, so that a reader never sees half a file.
fn write_atomically(path: &std::path::Path, status: &ProjectServerStatus) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec(status)?)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prewarm_languages_are_parsed() {
        assert_eq!(PrewarmLanguages::parse("all"), PrewarmLanguages::All);
        assert_eq!(PrewarmLanguages::parse(""), PrewarmLanguages::All);
        assert_eq!(
            PrewarmLanguages::parse("rust, Python"),
            PrewarmLanguages::Only(vec!["rust".to_string(), "Python".to_string()])
        );
        assert!(PrewarmLanguages::parse("rust").includes(&LanguageName::new("Rust")));
        assert!(!PrewarmLanguages::parse("rust").includes(&LanguageName::new("Python")));
    }
}
