//! A project server that outlives its clients, as under `zed-web-server serve`, serves them one
//! after the other. Each new client finds the project as the previous one left it, language
//! servers running, and gets nothing that was meant for the previous one.
//!
//! When a new client connects, the project server forgets what it shared with the previous
//! client. It sends the new client the state of the project with the answer to its first
//! `AddWorktree`: by then the client handles the messages of a project.

use std::{mem, path::PathBuf};

use collections::{HashMap, HashSet};
use gpui::{Context, Entity};
use language::{Buffer, BufferId};
use project::{ProgressToken, lsp_store::OpenLspBufferHandle, trusted_worktrees::TrustedWorktrees};
use remote::ServerChannel;
use rpc::proto::{self, REMOTE_SERVER_PEER_ID, REMOTE_SERVER_PROJECT_ID};
use util::ResultExt as _;
use worktree::Worktree;

use super::HeadlessProject;

pub(crate) struct SuccessiveClients {
    channel: ServerChannel,
    /// The workspace that the project server serves. Its worktree stays open from one client to
    /// the next, whatever the clients ask.
    workspace: PathBuf,
    /// Whether the current client still waits for the state of the project.
    awaiting_state: bool,
    /// Buffers that the project server keeps open in language servers between clients.
    kept_buffers: HashMap<BufferId, KeptBuffer>,
}

struct KeptBuffer {
    buffer: Entity<Buffer>,
    _registration: OpenLspBufferHandle,
    /// Opened by the project server itself, rather than kept from a client.
    pinned: bool,
}

impl HeadlessProject {
    /// Makes this project server serve successive clients over `channel`, keeping the worktree
    /// of `workspace` open from one to the next.
    pub fn serve_successive_clients(
        &mut self,
        channel: ServerChannel,
        workspace: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        channel.on_new_client(move |cx| {
            this.update(cx, |this, cx| this.forget_client(cx)).log_err();
        });
        // No client yet.
        channel.detach();
        self.successive_clients = Some(SuccessiveClients {
            channel,
            workspace,
            awaiting_state: true,
            kept_buffers: HashMap::default(),
        });
        self.forget_client(cx);
    }

    pub(crate) fn served_workspace(&self) -> Option<PathBuf> {
        Some(self.successive_clients.as_ref()?.workspace.clone())
    }

    /// Whether `worktree` is the one of the served workspace, which no client removes.
    pub(crate) fn is_workspace_worktree(&self, worktree: &Worktree) -> bool {
        self.successive_clients
            .as_ref()
            .is_some_and(|successive_clients| {
                worktree.is_local()
                    && worktree.is_visible()
                    && *worktree.abs_path() == *successive_clients.workspace
            })
    }

    /// The client left for good. Returns whether another one may come.
    pub(crate) fn client_left(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(successive_clients) = &self.successive_clients else {
            return false;
        };
        successive_clients.channel.detach();
        self.forget_client(cx);
        true
    }

    /// Forgets what the project server shared with its client. Runs while nothing reaches any
    /// client, so that the stores can drop their state without telling anyone.
    fn forget_client(&mut self, cx: &mut Context<Self>) {
        let Some(successive_clients) = &mut self.successive_clients else {
            return;
        };
        successive_clients.awaiting_state = true;

        self.lsp_store
            .update(cx, |lsp_store, _| lsp_store.drop_downstream_lsp_requests());
        self.keep_buffers(cx);
        self.buffer_store.update(cx, |buffer_store, _| {
            buffer_store.forget_shared_buffers_for(&REMOTE_SERVER_PEER_ID)
        });
        self.git_store
            .update(cx, |git_store, cx| git_store.unshared(cx));
        self.settings_observer
            .update(cx, |settings_observer, cx| settings_observer.unshared(cx));

        // The next client gets the worktrees it asks for, and the workspace's. Unshared, the
        // store stops observing the worktrees, tells no client about the ones removed, and
        // allocates the ids of new worktrees itself until a client asks for one.
        let removed = self
            .worktree_store
            .read(cx)
            .worktrees()
            .filter(|worktree| !self.is_workspace_worktree(worktree.read(cx)))
            .map(|worktree| worktree.read(cx).id())
            .collect::<Vec<_>>();
        self.worktree_store.update(cx, |worktree_store, cx| {
            worktree_store.unshared(cx);
            for worktree_id in removed {
                worktree_store.remove_worktree(worktree_id, cx);
            }
        });
    }

    /// Keeps open in language servers the buffers that must survive the client: those with
    /// changes not saved yet, and one buffer for each running language server.
    ///
    /// Without the latter, the next change of settings, such as the next client's own settings,
    /// would stop each language server that no buffer is open in, and the next client would
    /// wait for it to start again.
    fn keep_buffers(&mut self, cx: &mut Context<Self>) {
        let Some(successive_clients) = &mut self.successive_clients else {
            return;
        };
        let mut candidates = mem::take(&mut successive_clients.kept_buffers)
            .into_values()
            .map(|kept_buffer| (kept_buffer.buffer.clone(), Some(kept_buffer)))
            .collect::<Vec<_>>();
        // The project server's own come first, then those kept already, whose language servers
        // stay covered by the same buffers.
        candidates.sort_by_key(|(_, kept_buffer)| {
            !kept_buffer
                .as_ref()
                .is_some_and(|kept_buffer| kept_buffer.pinned)
        });
        let buffer_store = self.buffer_store.read(cx);
        for buffer in buffer_store.buffers() {
            let buffer_id = buffer.read(cx).remote_id();
            if buffer_store.is_shared(buffer_id, cx)
                && !candidates.iter().any(|(candidate, _)| *candidate == buffer)
            {
                candidates.push((buffer, None));
            }
        }

        let mut covered_servers = HashSet::default();
        let mut kept_buffers = HashMap::default();
        for (buffer, kept_buffer) in candidates {
            let buffer_id = buffer.read(cx).remote_id();
            let servers = self
                .lsp_store
                .read(cx)
                .language_server_ids_for_opened_buffer(buffer_id)
                .cloned()
                .unwrap_or_default();
            let pinned = kept_buffer
                .as_ref()
                .is_some_and(|kept_buffer| kept_buffer.pinned);
            let needed = pinned
                || buffer.read(cx).is_dirty()
                || servers
                    .iter()
                    .any(|server_id| !covered_servers.contains(server_id));
            if !needed {
                continue;
            }
            covered_servers.extend(servers);
            let kept_buffer = match kept_buffer {
                Some(kept_buffer) => kept_buffer,
                None => KeptBuffer {
                    _registration: self.lsp_store.update(cx, |lsp_store, cx| {
                        lsp_store.register_buffer_with_language_servers(
                            &buffer,
                            HashSet::default(),
                            cx,
                        )
                    }),
                    buffer,
                    pinned: false,
                },
            };
            kept_buffers.insert(buffer_id, kept_buffer);
        }
        if let Some(successive_clients) = &mut self.successive_clients {
            successive_clients.kept_buffers = kept_buffers;
        }
    }

    /// Keeps `buffer` open in its language servers for as long as the project server runs.
    pub(crate) fn pin_buffer(
        &mut self,
        buffer: Entity<Buffer>,
        registration: OpenLspBufferHandle,
        cx: &Context<Self>,
    ) {
        let buffer_id = buffer.read(cx).remote_id();
        if let Some(successive_clients) = &mut self.successive_clients {
            successive_clients.kept_buffers.insert(
                buffer_id,
                KeptBuffer {
                    buffer,
                    _registration: registration,
                    pinned: true,
                },
            );
        }
    }

    /// Called as an `AddWorktree` starts. For the first one of a client, shares the worktrees
    /// with it again, and returns true: the state of the project is to be sent after the answer.
    pub(crate) fn start_adding_worktree(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(successive_clients) = &mut self.successive_clients else {
            return false;
        };
        if !mem::replace(&mut successive_clients.awaiting_state, false) {
            return false;
        }
        let session = self.session.clone();
        self.worktree_store.update(cx, |worktree_store, cx| {
            worktree_store.shared(REMOTE_SERVER_PROJECT_ID, session, cx)
        });
        true
    }

    /// The first `AddWorktree` of a client failed: the next one sends the state of the project.
    pub(crate) fn adding_worktree_failed(&mut self) {
        if let Some(successive_clients) = &mut self.successive_clients {
            successive_clients.awaiting_state = true;
        }
    }

    /// Sends a new client the state of the project that the stores do not send by themselves.
    /// Runs after `UpdateProject`, without which the client would ignore the settings of
    /// worktrees that it does not know yet.
    pub(crate) fn send_state_to_new_client(&mut self, cx: &mut Context<Self>) {
        let session = self.session.clone();
        self.lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx)
        });
        // So that the client shows the indexing in progress.
        for (server_id, status) in self.lsp_store.read(cx).language_server_statuses() {
            for (token, progress) in &status.pending_work {
                session
                    .send(proto::UpdateLanguageServer {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        server_name: Some(status.name.to_string()),
                        language_server_id: server_id.to_proto(),
                        variant: Some(proto::update_language_server::Variant::WorkStart(
                            proto::LspWorkStart {
                                token: Some(progress_token_to_proto(token)),
                                title: progress.title.clone(),
                                message: progress.message.clone(),
                                percentage: progress.percentage.map(|percentage| percentage as u32),
                                is_cancellable: Some(progress.is_cancellable),
                            },
                        )),
                    })
                    .log_err();
            }
        }
        self.settings_observer.update(cx, |settings_observer, cx| {
            settings_observer.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx)
        });
        self.git_store.update(cx, |git_store, cx| {
            git_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx)
        });
        self.agent_server_store
            .update(cx, |agent_server_store, cx| {
                agent_server_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx)
            });
        // Told once, when a language server first waited for trust: the new client must hear it
        // again.
        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            let restricted = trusted_worktrees
                .read(cx)
                .restricted_worktrees(&self.worktree_store, cx);
            if !restricted.is_empty() {
                session
                    .send(proto::RestrictWorktrees {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        worktree_ids: restricted
                            .into_iter()
                            .map(|(worktree_id, _)| worktree_id.to_proto())
                            .collect(),
                    })
                    .log_err();
            }
        }
    }
}

fn progress_token_to_proto(token: &ProgressToken) -> proto::ProgressToken {
    proto::ProgressToken {
        value: Some(match token {
            ProgressToken::Number(number) => proto::progress_token::Value::Number(*number),
            ProgressToken::String(string) => {
                proto::progress_token::Value::String(string.to_string())
            }
        }),
    }
}
