//! The terminals that the process server of a remote project runs and that no tab shows, as
//! when Zed restarted without saving a terminal, or when another client opened it. Opening one
//! attaches to it, taking it over from the client attached to it; ending one closes it on the
//! server, whichever client owns it.

use std::{sync::Arc, time::Duration};

use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Task,
    WeakEntity, Window, actions,
};
use picker::{Picker, PickerDelegate};
use project::Project;
use rpc::proto;
use ui::{KeyBinding, ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

use crate::terminal_panel::TerminalPanel;

actions!(
    terminal_panel,
    [
        /// Lists the terminals of the remote server that no tab shows, to open or end them.
        OpenServerTerminal
    ]
);

pub(crate) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(ServerTerminals::toggle);
    })
    .detach();
}

pub struct ServerTerminals {
    picker: Entity<Picker<ServerTerminalsDelegate>>,
}

impl ServerTerminals {
    fn toggle(
        workspace: &mut Workspace,
        _: &OpenServerTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let project = workspace.project().clone();
        let weak_workspace = cx.entity().downgrade();
        workspace.toggle_modal(window, cx, move |window, cx| {
            let delegate = ServerTerminalsDelegate {
                workspace: weak_workspace,
                project,
                terminals: Vec::new(),
                matches: Vec::new(),
                selected_index: 0,
            };
            let picker = cx.new(|cx| {
                let mut picker = Picker::uniform_list(delegate, window, cx);
                picker.delegate.load(window, cx).detach();
                picker
            });
            Self { picker }
        });
    }
}

impl Render for ServerTerminals {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("ServerTerminals")
            .w(rems(34.))
            .child(self.picker.clone())
    }
}

impl Focusable for ServerTerminals {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for ServerTerminals {}
impl ModalView for ServerTerminals {}

pub struct ServerTerminalsDelegate {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    terminals: Vec<proto::TerminalInfo>,
    /// Indices in `terminals` that match the query.
    matches: Vec<usize>,
    selected_index: usize,
}

impl ServerTerminalsDelegate {
    /// Lists the terminals of the server that no tab of this project shows, and that still run.
    fn load(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) -> Task<()> {
        let listed = self.project.read(cx).list_server_terminals(cx);
        cx.spawn_in(window, async move |picker, cx| {
            let Some(terminals) = listed.await.log_err() else {
                return;
            };
            picker
                .update_in(cx, |picker, window, cx| {
                    let shown = picker.delegate.project.read(cx).server_terminal_ids(cx);
                    picker.delegate.terminals = terminals
                        .into_iter()
                        .filter(|terminal| {
                            terminal.exit.is_none() && !shown.contains(&terminal.terminal_id)
                        })
                        .collect();
                    picker.refresh(window, cx);
                })
                .ok();
        })
    }

    fn title(terminal: &proto::TerminalInfo) -> String {
        let name = terminal
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| {
                std::path::Path::new(&terminal.program)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| terminal.program.clone())
            });
        match &terminal.cwd {
            Some(cwd) => format!("{name} — {cwd}"),
            None => name,
        }
    }

    fn details(terminal: &proto::TerminalInfo) -> String {
        let state = match terminal.detached_secs {
            Some(seconds) if !terminal.attached => {
                format!(
                    "detached for {}",
                    format_duration(Duration::from_secs(seconds))
                )
            }
            _ => "attached to another client".to_string(),
        };
        format!("PID {} · {state}", terminal.pid)
    }
}

fn format_duration(duration: Duration) -> String {
    let minutes = duration.as_secs() / 60;
    match minutes {
        0 => "less than a minute".to_string(),
        1..60 => format!("{minutes} min"),
        _ => format!("{} h {} min", minutes / 60, minutes % 60),
    }
}

impl PickerDelegate for ServerTerminalsDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "server terminals"
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = ix;
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Find a terminal of the server…".into()
    }

    fn no_matches_text(&self, _: &mut Window, _: &mut App) -> Option<SharedString> {
        Some("Every terminal of the server is open".into())
    }

    fn update_matches(
        &mut self,
        query: String,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query = query.to_lowercase();
        self.matches = self
            .terminals
            .iter()
            .enumerate()
            .filter(|(_, terminal)| {
                query.is_empty() || Self::title(terminal).to_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect();
        self.selected_index = self
            .selected_index
            .min(self.matches.len().saturating_sub(1));
        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(&index) = self.matches.get(self.selected_index) else {
            return;
        };
        let terminal_id = self.terminals[index].terminal_id.clone();
        if secondary {
            self.project
                .read(cx)
                .end_server_terminal(terminal_id, cx)
                .detach_and_log_err(cx);
            self.terminals.remove(index);
            self.matches.retain(|&match_index| match_index != index);
            for match_index in &mut self.matches {
                if *match_index > index {
                    *match_index -= 1;
                }
            }
            self.selected_index = self
                .selected_index
                .min(self.matches.len().saturating_sub(1));
            cx.notify();
            return;
        }
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                TerminalPanel::add_center_terminal(workspace, window, cx, move |project, cx| {
                    project.reopen_terminal_shell(None, terminal_id, cx)
                })
                .detach_and_log_err(cx);
            });
        }
        cx.emit(DismissEvent);
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        cx.emit(DismissEvent);
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _: &mut Window,
        _: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let terminal = &self.terminals[*self.matches.get(ix)?];
        Some(
            ListItem::new(ix)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(IconName::Terminal).color(Color::Muted))
                .child(
                    v_flex()
                        .child(Label::new(Self::title(terminal)).truncate())
                        .child(
                            Label::new(Self::details(terminal))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                ),
        )
    }

    fn render_footer(&self, _: &mut Window, cx: &mut Context<Picker<Self>>) -> Option<AnyElement> {
        if self.matches.is_empty() {
            return None;
        }
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_1()
                .justify_end()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Button::new("end-server-terminal", "End")
                        .key_binding(KeyBinding::for_action(&menu::SecondaryConfirm, cx))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(menu::SecondaryConfirm), cx)
                        }),
                )
                .child(
                    Button::new("open-server-terminal", "Open")
                        .key_binding(KeyBinding::for_action(&menu::Confirm, cx))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(menu::Confirm), cx)
                        }),
                )
                .into_any(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminals_are_described() {
        let terminal = proto::TerminalInfo {
            terminal_id: "a6a4a0b2-5e44-4c1a-9a63-5d4f3d1b7a10".to_string(),
            pid: 513,
            program: "/bin/bash".to_string(),
            title: None,
            cwd: Some("/workspace/repo".to_string()),
            attached: false,
            detached_secs: Some(3 * 60 * 60 + 25 * 60),
            exit: None,
            persistent: true,
        };
        assert_eq!(
            ServerTerminalsDelegate::title(&terminal),
            "bash — /workspace/repo"
        );
        assert_eq!(
            ServerTerminalsDelegate::details(&terminal),
            "PID 513 · detached for 3 h 25 min"
        );

        let terminal = proto::TerminalInfo {
            title: Some("cargo build".to_string()),
            cwd: None,
            attached: true,
            detached_secs: None,
            ..terminal
        };
        assert_eq!(ServerTerminalsDelegate::title(&terminal), "cargo build");
        assert_eq!(
            ServerTerminalsDelegate::details(&terminal),
            "PID 513 · attached to another client"
        );
        assert_eq!(
            format_duration(Duration::from_secs(30)),
            "less than a minute"
        );
        assert_eq!(format_duration(Duration::from_secs(12 * 60)), "12 min");
    }
}
