//! Terminals of the process server of a web IDE server: opened by a request on the control
//! stream, then attached through a process stream of their own, whose frames are translated
//! here to and from what a terminal understands.

use std::sync::atomic::{AtomicU64, Ordering};

use futures::{StreamExt as _, future, stream};
use remote::process_stream::{MAX_INPUT_LEN, ProcessStream};
use rpc::proto::{
    self, terminal_client_frame, terminal_closed::Reason as CloseReason, terminal_server_frame,
    terminal_signal, terminal_snapshot,
};
use terminal::remote_process::{
    RemoteExitStatus, RemoteForegroundProcess, RemoteProcess, RemoteProcessEvent,
    RemoteProcessMetadata, RemoteProcessRequest, RemoteProcessSender, RemoteSignal,
    RemoteSignalTarget, SNAPSHOT_FORMAT_VERSION,
};

/// The size the server bounds its terminals to, so that a snapshot claiming more is not
/// allocated as such.
const MAX_SNAPSHOT_COLUMNS: u32 = 1024;
const MAX_SNAPSHOT_LINES: u32 = 512;
const DISCONNECTED: &str = "Disconnected from the server";

/// Attaches to the terminal `terminal_id`, opened by the process server with `response`, from
/// the start of its output.
pub fn attach_process_server_terminal(
    stream: ProcessStream,
    terminal_id: String,
    response: &proto::TerminalOpenResponse,
) -> RemoteProcess {
    let ProcessStream { incoming, outgoing } = stream;
    outgoing
        .unbounded_send(client_frame(terminal_client_frame::Frame::Attach(
            proto::TerminalAttach {
                terminal_id,
                resume_offset: Some(0),
                history_lines: None,
                size: None,
                client_id: String::new(),
            },
        )))
        .ok();
    let input_seq = AtomicU64::new(0);
    let sender = RemoteProcessSender::new(move |request| {
        for frame in client_frames(request, &input_seq) {
            outgoing.unbounded_send(frame).ok();
        }
    });
    let events = incoming
        .filter_map(|frame| future::ready(server_event(frame)))
        // A stream that ends before telling why was cut, as by the end of the session.
        .chain(stream::once(future::ready(RemoteProcessEvent::Detached(
            DISCONNECTED.to_string(),
        ))))
        .boxed();
    RemoteProcess {
        pid: response.pid,
        program: response.program.clone(),
        events,
        sender,
    }
}

fn client_frame(frame: terminal_client_frame::Frame) -> proto::TerminalClientFrame {
    proto::TerminalClientFrame { frame: Some(frame) }
}

fn client_frames(
    request: RemoteProcessRequest,
    input_seq: &AtomicU64,
) -> Vec<proto::TerminalClientFrame> {
    let frames = match request {
        RemoteProcessRequest::Input(data) => data
            .chunks(MAX_INPUT_LEN)
            .map(|chunk| {
                terminal_client_frame::Frame::Input(proto::TerminalInput {
                    data: chunk.to_vec(),
                    input_seq: input_seq.fetch_add(1, Ordering::Relaxed) + 1,
                })
            })
            .collect(),
        RemoteProcessRequest::Resize(size) => {
            vec![terminal_client_frame::Frame::Resize(proto::TerminalSize {
                cols: size.columns.into(),
                rows: size.lines.into(),
                cell_width: size.cell_width.into(),
                cell_height: size.cell_height.into(),
            })]
        }
        RemoteProcessRequest::Clear => {
            vec![terminal_client_frame::Frame::Clear(proto::TerminalClear {})]
        }
        RemoteProcessRequest::Signal { signal, target } => {
            vec![terminal_client_frame::Frame::Signal(
                proto::TerminalSignal {
                    signal: match signal {
                        RemoteSignal::Hangup => terminal_signal::Signal::Hangup,
                        RemoteSignal::Kill => terminal_signal::Signal::Kill,
                    }
                    .into(),
                    target: match target {
                        RemoteSignalTarget::Foreground => terminal_signal::Target::Foreground,
                        RemoteSignalTarget::Process => terminal_signal::Target::Shell,
                    }
                    .into(),
                },
            )]
        }
        RemoteProcessRequest::Ack { parsed_offset } => {
            vec![terminal_client_frame::Frame::Ack(proto::TerminalAck {
                parsed_offset,
            })]
        }
    };
    frames.into_iter().map(client_frame).collect()
}

fn server_event(frame: anyhow::Result<proto::TerminalServerFrame>) -> Option<RemoteProcessEvent> {
    let frame = match frame {
        Ok(frame) => frame,
        Err(error) => {
            log::info!("terminal stream broken: {error:#}");
            return Some(RemoteProcessEvent::Detached(DISCONNECTED.to_string()));
        }
    };
    let Some(frame) = frame.frame else {
        log::debug!("ignored a terminal frame of an unknown kind");
        return None;
    };
    Some(match frame {
        terminal_server_frame::Frame::Output(output) => RemoteProcessEvent::Output {
            offset: output.offset,
            data: output.data,
        },
        terminal_server_frame::Frame::Snapshot(snapshot) => {
            if snapshot.format_version != SNAPSHOT_FORMAT_VERSION {
                log::warn!(
                    "terminal snapshot of format {} from server {:?}, this client knows format \
                     {SNAPSHOT_FORMAT_VERSION}",
                    snapshot.format_version,
                    snapshot.build
                );
            }
            match snapshot.kind() {
                terminal_snapshot::Kind::Full => {
                    let size = snapshot.size.unwrap_or_default();
                    RemoteProcessEvent::FullSnapshot {
                        offset: snapshot.offset,
                        columns: size.cols.clamp(1, MAX_SNAPSHOT_COLUMNS) as usize,
                        lines: size.rows.clamp(1, MAX_SNAPSHOT_LINES) as usize,
                        vt: snapshot.vt,
                    }
                }
                terminal_snapshot::Kind::Refresh => RemoteProcessEvent::RefreshSnapshot {
                    offset: snapshot.offset,
                    vt: snapshot.vt,
                },
            }
        }
        terminal_server_frame::Frame::Metadata(metadata) => {
            RemoteProcessEvent::Metadata(RemoteProcessMetadata {
                pid: metadata.pid,
                foreground: metadata
                    .foreground
                    .map(|foreground| RemoteForegroundProcess {
                        name: foreground.name,
                        argv: foreground.argv,
                    }),
                cwd: metadata.cwd,
            })
        }
        terminal_server_frame::Frame::Exit(exit) => RemoteProcessEvent::Exit(RemoteExitStatus {
            code: exit.code,
            signal: exit.signal,
        }),
        terminal_server_frame::Frame::Closed(closed) => RemoteProcessEvent::Detached(
            match closed.reason() {
                CloseReason::UnknownTerminal => "The server no longer has this terminal",
                CloseReason::TakenOver => "This terminal was attached somewhere else",
                CloseReason::ProtocolError => "The server closed this terminal on an error",
                CloseReason::Shutdown => "The server shut down",
            }
            .to_string(),
        ),
    })
}

#[cfg(test)]
mod tests {
    use futures::channel::mpsc::unbounded;
    use terminal::remote_process::RemoteTerminalSize;

    use super::*;

    fn server_frame(frame: terminal_server_frame::Frame) -> proto::TerminalServerFrame {
        proto::TerminalServerFrame { frame: Some(frame) }
    }

    fn attach() -> (
        RemoteProcess,
        futures::channel::mpsc::UnboundedSender<anyhow::Result<proto::TerminalServerFrame>>,
        futures::channel::mpsc::UnboundedReceiver<proto::TerminalClientFrame>,
    ) {
        let (incoming_tx, incoming_rx) = unbounded();
        let (outgoing_tx, outgoing_rx) = unbounded();
        let process = attach_process_server_terminal(
            ProcessStream {
                incoming: incoming_rx,
                outgoing: outgoing_tx,
            },
            "a6a4a0b2-5e44-4c1a-9a63-5d4f3d1b7a10".to_string(),
            &proto::TerminalOpenResponse {
                created: true,
                pid: 31,
                program: "/bin/bash".to_string(),
                exit: None,
            },
        );
        (process, incoming_tx, outgoing_rx)
    }

    fn sent_frames(
        outgoing: &mut futures::channel::mpsc::UnboundedReceiver<proto::TerminalClientFrame>,
    ) -> Vec<terminal_client_frame::Frame> {
        std::iter::from_fn(|| outgoing.try_recv().ok())
            .filter_map(|frame| frame.frame)
            .collect()
    }

    #[test]
    fn requests_become_frames_after_the_attachment() {
        let (process, _incoming, mut outgoing) = attach();
        assert_eq!(process.pid, 31);
        assert_eq!(process.program, "/bin/bash");
        let frames = sent_frames(&mut outgoing);
        assert_eq!(
            frames,
            [terminal_client_frame::Frame::Attach(
                proto::TerminalAttach {
                    terminal_id: "a6a4a0b2-5e44-4c1a-9a63-5d4f3d1b7a10".to_string(),
                    resume_offset: Some(0),
                    history_lines: None,
                    size: None,
                    client_id: String::new(),
                }
            )]
        );

        let paste = vec![b'p'; MAX_INPUT_LEN * 2 + 1];
        process.sender.send(RemoteProcessRequest::Input(paste));
        process
            .sender
            .send(RemoteProcessRequest::Input(b"\r".to_vec()));
        let inputs = sent_frames(&mut outgoing)
            .into_iter()
            .map(|frame| match frame {
                terminal_client_frame::Frame::Input(input) => (input.data.len(), input.input_seq),
                frame => panic!("unexpected frame {frame:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            inputs,
            [(MAX_INPUT_LEN, 1), (MAX_INPUT_LEN, 2), (1, 3), (1, 4)],
            "input is split within the frame limit, in order"
        );

        for request in [
            RemoteProcessRequest::Resize(RemoteTerminalSize {
                columns: 120,
                lines: 40,
                cell_width: 9,
                cell_height: 18,
            }),
            RemoteProcessRequest::Clear,
            RemoteProcessRequest::Signal {
                signal: RemoteSignal::Kill,
                target: RemoteSignalTarget::Foreground,
            },
            RemoteProcessRequest::Signal {
                signal: RemoteSignal::Hangup,
                target: RemoteSignalTarget::Process,
            },
            RemoteProcessRequest::Ack { parsed_offset: 77 },
        ] {
            process.sender.send(request);
        }
        assert_eq!(
            sent_frames(&mut outgoing),
            [
                terminal_client_frame::Frame::Resize(proto::TerminalSize {
                    cols: 120,
                    rows: 40,
                    cell_width: 9,
                    cell_height: 18,
                }),
                terminal_client_frame::Frame::Clear(proto::TerminalClear {}),
                terminal_client_frame::Frame::Signal(proto::TerminalSignal {
                    signal: terminal_signal::Signal::Kill.into(),
                    target: terminal_signal::Target::Foreground.into(),
                }),
                terminal_client_frame::Frame::Signal(proto::TerminalSignal {
                    signal: terminal_signal::Signal::Hangup.into(),
                    target: terminal_signal::Target::Shell.into(),
                }),
                terminal_client_frame::Frame::Ack(proto::TerminalAck { parsed_offset: 77 }),
            ]
        );
    }

    #[test]
    fn frames_become_events() {
        let (mut process, incoming, _outgoing) = attach();
        let frames = [
            terminal_server_frame::Frame::Metadata(proto::TerminalMetadata {
                pid: Some(31),
                title: Some("ignored".to_string()),
                foreground: Some(proto::TerminalForegroundProcess {
                    name: "bash".to_string(),
                    argv: vec!["-bash".to_string()],
                }),
                cwd: Some("/workspace/repo".to_string()),
            }),
            terminal_server_frame::Frame::Output(proto::TerminalOutput {
                offset: 0,
                data: b"$ ".to_vec(),
                input_ack: 0,
            }),
            terminal_server_frame::Frame::Snapshot(proto::TerminalSnapshot {
                format_version: SNAPSHOT_FORMAT_VERSION,
                build: "test".to_string(),
                offset: 2,
                size: Some(proto::TerminalSize {
                    cols: 100_000,
                    rows: 0,
                    cell_width: 0,
                    cell_height: 0,
                }),
                kind: terminal_snapshot::Kind::Full.into(),
                vt: b"full".to_vec(),
            }),
            terminal_server_frame::Frame::Snapshot(proto::TerminalSnapshot {
                format_version: SNAPSHOT_FORMAT_VERSION + 1,
                build: "newer".to_string(),
                offset: 9,
                size: None,
                kind: terminal_snapshot::Kind::Refresh.into(),
                vt: b"refresh".to_vec(),
            }),
            terminal_server_frame::Frame::Exit(proto::TerminalExit {
                code: None,
                signal: Some(9),
            }),
            terminal_server_frame::Frame::Closed(proto::TerminalClosed {
                reason: CloseReason::TakenOver.into(),
            }),
        ];
        for frame in frames {
            incoming
                .unbounded_send(Ok(server_frame(frame)))
                .expect("the process listens");
        }
        incoming
            .unbounded_send(Ok(proto::TerminalServerFrame { frame: None }))
            .expect("the process listens");
        incoming
            .unbounded_send(Err(anyhow::anyhow!("connection lost")))
            .expect("the process listens");
        drop(incoming);

        let events = smol::block_on(process.events.by_ref().collect::<Vec<_>>());
        assert_eq!(
            events,
            [
                RemoteProcessEvent::Metadata(RemoteProcessMetadata {
                    pid: Some(31),
                    foreground: Some(RemoteForegroundProcess {
                        name: "bash".to_string(),
                        argv: vec!["-bash".to_string()],
                    }),
                    cwd: Some("/workspace/repo".to_string()),
                }),
                RemoteProcessEvent::Output {
                    offset: 0,
                    data: b"$ ".to_vec(),
                },
                RemoteProcessEvent::FullSnapshot {
                    offset: 2,
                    columns: MAX_SNAPSHOT_COLUMNS as usize,
                    lines: 1,
                    vt: b"full".to_vec(),
                },
                RemoteProcessEvent::RefreshSnapshot {
                    offset: 9,
                    vt: b"refresh".to_vec(),
                },
                RemoteProcessEvent::Exit(RemoteExitStatus {
                    code: None,
                    signal: Some(9),
                }),
                RemoteProcessEvent::Detached(
                    "This terminal was attached somewhere else".to_string()
                ),
                RemoteProcessEvent::Detached(DISCONNECTED.to_string()),
                RemoteProcessEvent::Detached(DISCONNECTED.to_string()),
            ]
        );
    }
}
