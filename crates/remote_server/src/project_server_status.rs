//! What the project server of `serve` tells about itself, for the readiness route of `serve`: it
//! writes a status file in its directory, which `serve` reads on request.
//!
//! Ready means what the performance bench calls ready: no language server reports progress,
//! besides the check that produces the disk-based diagnostics (`cargo check`), and none has for
//! a short while, since rust-analyzer moves from one phase to the next through short gaps.
//! rust-analyzer's `experimental/serverStatus` says `quiescent` too, but Zed only keeps its health,
//! and it says nothing of the cache priming that follows the loading of the workspace.

use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

/// How long language servers must report no work before the project server is ready.
pub(crate) const QUIET_PERIOD: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProjectServerStatus {
    pub pid: u32,
    pub prewarm: Option<PrewarmStatus>,
    pub language_servers: Vec<LanguageServerStatus>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PrewarmStatus {
    pub state: PrewarmState,
    pub languages: Vec<PrewarmedLanguage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PrewarmState {
    /// Scanning the workspace and opening its files.
    Running,
    /// Each file is open, waiting for its language servers.
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PrewarmedLanguage {
    pub name: String,
    /// Whether a language server opened the file of the language.
    pub started: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LanguageServerStatus {
    pub id: u64,
    pub name: String,
    /// Titles of the work in progress, besides the disk-based diagnostics.
    pub work: Vec<String>,
    /// Since when, in milliseconds since the Unix epoch, the server reports no such work.
    pub idle_since_ms: Option<u64>,
}

pub(crate) fn status_file_path(identifier: &str) -> PathBuf {
    paths::remote_server_state_dir()
        .join(identifier)
        .join("status.json")
}

pub(crate) fn unix_time_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

/// The readiness of the project server `pid` of `serve`, from its status file, as the
/// readiness route answers it.
pub(crate) fn readiness(
    pid: Option<u32>,
    generation: u64,
    prewarm_requested: bool,
    status: Option<&ProjectServerStatus>,
    now_ms: u64,
) -> (bool, serde_json::Value) {
    // A status file left by an earlier project server says nothing of this one.
    let status = status.filter(|status| Some(status.pid) == pid);
    let quiet_ms = QUIET_PERIOD.as_millis() as u64;
    let language_servers = status
        .map(|status| {
            status
                .language_servers
                .iter()
                .map(|server| {
                    let idle_ms = server
                        .idle_since_ms
                        .map(|idle_since| now_ms.saturating_sub(idle_since));
                    let state = match idle_ms {
                        None => "busy",
                        Some(idle_ms) if idle_ms < quiet_ms => "quiet",
                        Some(_) => "ready",
                    };
                    (
                        state == "ready",
                        serde_json::json!({
                            "name": server.name,
                            "state": state,
                            "work": server.work,
                            "idle_ms": idle_ms,
                        }),
                    )
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let prewarm = status.and_then(|status| status.prewarm.as_ref());
    let prewarmed = match prewarm {
        Some(prewarm) => {
            prewarm.state == PrewarmState::Done
                && prewarm.languages.iter().all(|language| language.started)
        }
        None => !prewarm_requested,
    };
    let ready = status.is_some() && prewarmed && language_servers.iter().all(|(ready, _)| *ready);
    (
        ready,
        serde_json::json!({
            "ready": ready,
            "project_server": {
                "running": pid.is_some(),
                "pid": pid,
                "generation": generation,
            },
            "prewarm": prewarm,
            "language_servers": language_servers
                .into_iter()
                .map(|(_, server)| server)
                .collect::<Vec<_>>(),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(idle_since_ms: Option<u64>, prewarm: Option<PrewarmStatus>) -> ProjectServerStatus {
        ProjectServerStatus {
            pid: 42,
            prewarm,
            language_servers: vec![LanguageServerStatus {
                id: 0,
                name: "rust-analyzer".to_string(),
                work: if idle_since_ms.is_some() {
                    Vec::new()
                } else {
                    vec!["Indexing".to_string()]
                },
                idle_since_ms,
            }],
        }
    }

    #[test]
    fn ready_once_language_servers_stay_quiet() {
        let now = 100_000;
        let busy = status(None, None);
        assert!(!readiness(Some(42), 1, false, Some(&busy), now).0);
        let just_quiet = status(Some(now - 500), None);
        assert!(!readiness(Some(42), 1, false, Some(&just_quiet), now).0);
        let quiet = status(Some(now - 2_500), None);
        let (ready, body) = readiness(Some(42), 1, false, Some(&quiet), now);
        assert!(ready);
        assert_eq!(body["language_servers"][0]["state"], "ready");
        assert_eq!(body["project_server"]["pid"], 42);

        // Another project server wrote it, or none runs.
        assert!(!readiness(Some(43), 2, false, Some(&quiet), now).0);
        assert!(!readiness(None, 1, false, Some(&quiet), now).0);
        assert!(!readiness(Some(42), 1, false, None, now).0);
    }

    #[test]
    fn a_prewarm_must_start_its_language_servers() {
        let now = 100_000;
        let prewarm = |state, started| {
            Some(PrewarmStatus {
                state,
                languages: vec![PrewarmedLanguage {
                    name: "Rust".to_string(),
                    started,
                }],
            })
        };
        let quiet = |prewarm| status(Some(now - 5_000), prewarm);
        assert!(!readiness(Some(42), 1, true, Some(&quiet(None)), now).0);
        assert!(
            !readiness(
                Some(42),
                1,
                true,
                Some(&quiet(prewarm(PrewarmState::Running, false))),
                now
            )
            .0
        );
        assert!(
            !readiness(
                Some(42),
                1,
                true,
                Some(&quiet(prewarm(PrewarmState::Done, false))),
                now
            )
            .0
        );
        assert!(
            readiness(
                Some(42),
                1,
                true,
                Some(&quiet(prewarm(PrewarmState::Done, true))),
                now
            )
            .0
        );
    }
}
