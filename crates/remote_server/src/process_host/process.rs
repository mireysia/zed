//! A program running on a pseudo-terminal, with the output it wrote and the input waiting for
//! it. Three threads serve each program: one reads its output, one writes its input, one waits
//! for it to exit. None of them ever waits for the network.

use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read as _, Write as _},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd as _, OwnedFd},
        unix::process::ExitStatusExt as _,
    },
    path::Path,
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use nix::{sys::signal::Signal, unistd::Pid};
use parking_lot::{Condvar, Mutex};
use remote::command::RemoteCommand;
use rpc::proto;
use terminal::mirror::{ForegroundProcess, ForegroundProcessInfo, MirrorSize, TerminalMirror};
use uuid::Uuid;

use super::{
    attachment::{Attachment, MAX_CWD_LEN, MAX_TITLE_LEN, sanitize},
    control::{OpenedTerminal, TerminalInfo},
    lifecycle::Lifecycle,
    pty::{self, PtySize},
};

/// Output kept for attachments that resume from an offset.
const OUTPUT_LOG_CAPACITY: usize = 1024 * 1024;
const READ_BUFFER_SIZE: usize = 64 * 1024;
/// Input waiting for a program that does not read it. Beyond it, the oldest input is dropped:
/// the last keystrokes are the ones that matter.
const MAX_QUEUED_INPUT: usize = 256 * 1024;
/// Clients whose last input sequence number a terminal remembers, for one that takes it back
/// after another client held it.
const REMEMBERED_INPUT_CLIENTS: usize = 8;
/// How long the exit of a program waits for its last output, so that it comes after it.
const FINAL_OUTPUT_GRACE: Duration = Duration::from_millis(200);

pub(crate) struct Process {
    pub(crate) id: Uuid,
    pub(crate) pid: u32,
    pub(crate) program: String,
    master: OwnedFd,
    foreground: ForegroundProcessInfo,
    pub(super) state: Mutex<ProcessState>,
    output_ended: Condvar,
    input: InputQueue,
    /// The `input_seq` of the last input written to the terminal.
    pub(super) input_ack: AtomicU64,
}

pub(super) struct ProcessState {
    pub(super) log: OutputLog,
    /// Follows the output, to describe the screen to clients that missed some of it.
    pub(super) mirror: TerminalMirror,
    size: PtySize,
    output_ended: bool,
    /// Set once the program has exited, before its process is reaped: from then on, no signal
    /// is sent, since its PID may soon belong to another process.
    exiting: bool,
    pub(super) exit: Option<proto::TerminalExit>,
    pub(super) attachment: Option<Arc<Attachment>>,
    pub(super) lifecycle: Lifecycle,
    /// The client that opened or attached the terminal last.
    owner: String,
}

impl Process {
    pub(crate) fn start(
        id: Uuid,
        command: &RemoteCommand,
        arg0: Option<&str>,
        cwd: &Path,
        size: PtySize,
        history_limit: usize,
    ) -> Result<Arc<Self>> {
        let pty::SpawnedPty { master, mut child } = pty::spawn(command, arg0, cwd, size)?;
        let pid = child.id();
        let process = Arc::new(Self {
            id,
            pid,
            program: command.program.clone(),
            foreground: ForegroundProcessInfo::new(master.as_raw_fd(), pid),
            state: Mutex::new(ProcessState {
                log: OutputLog::new(OUTPUT_LOG_CAPACITY),
                mirror: TerminalMirror::new(mirror_size(size), history_limit),
                size,
                output_ended: false,
                exiting: false,
                exit: None,
                attachment: None,
                lifecycle: Lifecycle::new(Instant::now()),
                owner: String::new(),
            }),
            output_ended: Condvar::new(),
            input: InputQueue::default(),
            input_ack: AtomicU64::new(0),
            master,
        });

        let started = (|| {
            let reader = File::from(process.master.try_clone()?);
            let writer = File::from(process.master.try_clone()?);
            std::thread::Builder::new()
                .name(format!("terminal-read-{pid}"))
                .spawn({
                    let process = process.clone();
                    move || process.read_output(reader)
                })?;
            std::thread::Builder::new()
                .name(format!("terminal-write-{pid}"))
                .spawn({
                    let process = process.clone();
                    move || process.forward_input(writer)
                })?;
            io::Result::Ok(())
        })();
        if let Err(error) = started {
            child.kill().ok();
            child.wait().ok();
            return Err(error).context("starting the threads of a terminal");
        }
        std::thread::Builder::new()
            .name(format!("terminal-wait-{pid}"))
            .spawn({
                let process = process.clone();
                move || process.wait_for_exit(child)
            })
            .context("starting the threads of a terminal")?;
        Ok(process)
    }

    pub(super) fn opened(&self, created: bool) -> OpenedTerminal {
        OpenedTerminal {
            created,
            pid: self.pid,
            program: self.program.clone(),
            exit: self.state.lock().exit.map(Into::into),
        }
    }

    pub(crate) fn has_exited(&self) -> bool {
        self.state.lock().exit.is_some()
    }

    /// The memory the process can take for its clients, its mirror being full.
    pub(super) fn memory_capacity(&self) -> usize {
        let state = self.state.lock();
        OUTPUT_LOG_CAPACITY
            + TerminalMirror::memory_capacity(state.mirror.size(), state.mirror.history_limit())
    }

    pub(super) fn memory_capacity_for(size: PtySize, history_limit: usize) -> usize {
        OUTPUT_LOG_CAPACITY + TerminalMirror::memory_capacity(mirror_size(size), history_limit)
    }

    pub(super) fn history_limit(&self) -> usize {
        self.state.lock().mirror.history_limit()
    }

    pub(super) fn set_history_limit(&self, history_limit: usize) {
        self.state.lock().mirror.set_history_limit(history_limit);
    }

    pub(super) fn is_detached(&self) -> bool {
        self.state.lock().attachment.is_none()
    }

    pub(super) fn foreground(&self) -> Option<ForegroundProcess> {
        if self.state.lock().exiting {
            return None;
        }
        self.foreground.load()
    }

    /// Makes `client_id` the owner of the terminal, unless it is empty, as for clients that do
    /// not tell. The input of the previous owner that the program did not read yet is dropped:
    /// it lost the terminal.
    pub(super) fn set_owner(&self, client_id: &str, persistent: bool) {
        if client_id.is_empty() {
            return;
        }
        let mut state = self.state.lock();
        state.lifecycle.persistent = persistent;
        if state.owner != client_id {
            state.owner = client_id.to_string();
            self.input.restart();
            self.input_ack.store(0, Ordering::Release);
        }
    }

    pub(super) fn is_owned_by(&self, client_id: &str) -> bool {
        self.state.lock().owner == client_id
    }

    /// Makes `attachment` the attachment of the terminal, closing the previous one.
    pub(super) fn attach(&self, attachment: Arc<Attachment>, client_id: &str) {
        let persistent = self.state.lock().lifecycle.persistent;
        self.set_owner(client_id, persistent);
        let mut state = self.state.lock();
        if let Some(previous) = state.attachment.replace(attachment) {
            previous.close(proto::terminal_closed::Reason::TakenOver);
        }
        state.lifecycle.attach();
    }

    pub(super) fn detach(&self, attachment: &Attachment) {
        let mut state = self.state.lock();
        if state
            .attachment
            .as_ref()
            .is_some_and(|current| current.id == attachment.id)
        {
            state.attachment = None;
            state.lifecycle.detach(Instant::now());
        }
    }

    /// Ends the terminal for its client, which no longer wants it: hangs it up now, and the
    /// host kills it if it survives.
    pub(super) fn close(&self) {
        let mut state = self.state.lock();
        if state.lifecycle.closed {
            return;
        }
        state.lifecycle.close(Instant::now());
        drop(state);
        if let Err(error) = self.signal(Signal::SIGHUP, proto::terminal_signal::Target::Shell) {
            log::info!("terminal {} not hung up: {error:#}", self.id);
        }
    }

    /// What a client listing the terminals sees of this one.
    pub(super) fn info(&self, now: Instant) -> TerminalInfo {
        let foreground = self.foreground();
        let state = self.state.lock();
        TerminalInfo {
            terminal_id: self.id.to_string(),
            pid: self.pid,
            program: self.program.clone(),
            title: state
                .mirror
                .title()
                .map(|title| sanitize(&title, MAX_TITLE_LEN)),
            cwd: foreground
                .map(|foreground| sanitize(&foreground.cwd.to_string_lossy(), MAX_CWD_LEN)),
            attached: state.attachment.is_some(),
            detached_secs: state
                .lifecycle
                .detached_since
                .map(|detached_since| now.saturating_duration_since(detached_since).as_secs()),
            exit: state.exit.map(Into::into),
            persistent: state.lifecycle.persistent,
        }
    }

    /// Queues input for the program, unless it was received already from `client_id`: a client
    /// sends again the input it was not sure the program got.
    pub(super) fn write_input(&self, data: Vec<u8>, input_seq: u64, client_id: &str) {
        self.input.push(data, input_seq, client_id);
    }

    pub(super) fn resize(&self, size: PtySize) -> Result<()> {
        let mut state = self.state.lock();
        if state.size == size || state.exiting {
            return Ok(());
        }
        pty::resize(std::os::fd::AsFd::as_fd(&self.master), size)
            .context("resizing the terminal")?;
        // The client resizes at its own time: the next snapshot makes up for the difference.
        state.mirror.resize(mirror_size(size));
        state.size = size;
        Ok(())
    }

    /// Forgets the output so far, as the client does when it clears the terminal: neither a
    /// snapshot nor resuming from an offset brings it back.
    pub(super) fn clear(&self) {
        let mut state = self.state.lock();
        state.mirror.clear();
        state.log.clear();
    }

    pub(crate) fn signal(
        &self,
        signal: Signal,
        target: proto::terminal_signal::Target,
    ) -> Result<()> {
        // Held while signaling, so that the process cannot be reaped meanwhile.
        let state = self.state.lock();
        anyhow::ensure!(!state.exiting, "the process has exited");
        let shell_group = Pid::from_raw(self.pid as i32);
        let group = match target {
            proto::terminal_signal::Target::Shell => shell_group,
            proto::terminal_signal::Target::Foreground => {
                pty::foreground_process_group(&self.master).unwrap_or(shell_group)
            }
        };
        pty::signal_process_group(group, signal)
    }

    /// Drops what the process holds for its attachments, once nothing can attach to it anymore.
    pub(crate) fn release(&self) {
        let mut state = self.state.lock();
        state.log = OutputLog::new(0);
        state.mirror = TerminalMirror::new(mirror_size(state.size), 0);
        drop(state);
        self.input.close();
    }

    fn read_output(self: Arc<Self>, mut master: File) {
        let mut buffer = vec![0; READ_BUFFER_SIZE];
        loop {
            match master.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let mut state = self.state.lock();
                    state.log.push(&buffer[..count]);
                    state.mirror.advance(&buffer[..count]);
                    if let Some(attachment) = &state.attachment {
                        attachment.wake();
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                // Linux reports that every copy of the slave side is closed as an error.
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => {
                    log::warn!("reading the output of process {}: {error}", self.pid);
                    break;
                }
            }
        }
        let mut state = self.state.lock();
        state.output_ended = true;
        self.output_ended.notify_all();
        if let Some(attachment) = &state.attachment {
            attachment.wake();
        }
    }

    fn forward_input(self: Arc<Self>, mut master: File) {
        while let Some((data, input_seq)) = self.input.pop() {
            if let Err(error) = master.write_all(&data) {
                if error.raw_os_error() != Some(libc::EIO) {
                    log::warn!("writing the input of process {}: {error}", self.pid);
                }
                break;
            }
            self.input_ack.store(input_seq, Ordering::Release);
        }
        self.input.close();
    }

    fn wait_for_exit(self: Arc<Self>, mut child: Child) {
        // Waits without reaping, so that the process is marked as exiting while its PID still
        // belongs to it.
        loop {
            let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
            // SAFETY: `info` is a valid buffer for the duration of the call.
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.pid as libc::id_t,
                    info.as_mut_ptr(),
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if result == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                log::error!("waiting for process {}: {error}", self.pid);
                break;
            }
        }
        {
            let mut state = self.state.lock();
            state.exiting = true;
            let deadline = Instant::now() + FINAL_OUTPUT_GRACE;
            while !state.output_ended {
                if self
                    .output_ended
                    .wait_until(&mut state, deadline)
                    .timed_out()
                {
                    break;
                }
            }
        }
        let exit = match child.wait() {
            Ok(status) => proto::TerminalExit {
                code: status.code(),
                signal: status.signal(),
            },
            Err(error) => {
                log::error!("reaping process {}: {error}", self.pid);
                proto::TerminalExit::default()
            }
        };
        log::info!("terminal {} exited: {exit:?}", self.id);
        self.input.close();
        let mut state = self.state.lock();
        state.exit = Some(exit);
        state.lifecycle.exited_at = Some(Instant::now());
        if let Some(attachment) = &state.attachment {
            attachment.wake();
        }
    }
}

fn mirror_size(size: PtySize) -> MirrorSize {
    MirrorSize {
        columns: size.cols.into(),
        lines: size.rows.into(),
    }
}

/// The last bytes a program wrote, addressed by their offset in all of its output.
pub(super) struct OutputLog {
    bytes: VecDeque<u8>,
    start: u64,
    capacity: usize,
}

impl OutputLog {
    fn new(capacity: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            start: 0,
            capacity,
        }
    }

    /// The offset of the first byte still in the log.
    pub(super) fn start(&self) -> u64 {
        self.start
    }

    /// The offset of the next byte the program writes.
    pub(super) fn head(&self) -> u64 {
        self.start + self.bytes.len() as u64
    }

    fn push(&mut self, data: &[u8]) {
        let kept = &data[data.len().saturating_sub(self.capacity)..];
        let overflow = (self.bytes.len() + kept.len()).saturating_sub(self.capacity);
        self.bytes.drain(..overflow);
        self.start += (overflow + data.len() - kept.len()) as u64;
        self.bytes.extend(kept);
    }

    /// At most `max_len` bytes from `offset`, or `None` when they are no longer in the log.
    pub(super) fn read(&self, offset: u64, max_len: usize) -> Option<Vec<u8>> {
        let index = usize::try_from(offset.checked_sub(self.start)?).ok()?;
        let end = self.bytes.len().min(index.saturating_add(max_len));
        Some(self.bytes.range(index.min(end)..end).copied().collect())
    }

    fn clear(&mut self) {
        self.start = self.head();
        self.bytes.clear();
    }
}

#[derive(Default)]
struct InputQueue {
    state: Mutex<InputQueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct InputQueueState {
    chunks: VecDeque<(Vec<u8>, u64)>,
    len: usize,
    dropped: u64,
    /// The last `input_seq` received from each of the last clients. A client numbers its input
    /// on its own, and may take the terminal back with input it already sent.
    last_input_seqs: VecDeque<(String, u64)>,
    closed: bool,
}

impl InputQueue {
    fn push(&self, data: Vec<u8>, input_seq: u64, client_id: &str) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        if input_seq != 0 {
            let index = match state
                .last_input_seqs
                .iter()
                .position(|(client, _)| client == client_id)
            {
                Some(index) => index,
                None => {
                    if state.last_input_seqs.len() == REMEMBERED_INPUT_CLIENTS {
                        state.last_input_seqs.pop_front();
                    }
                    state.last_input_seqs.push_back((client_id.to_string(), 0));
                    state.last_input_seqs.len() - 1
                }
            };
            let last_input_seq = &mut state.last_input_seqs[index].1;
            if input_seq <= *last_input_seq {
                log::trace!("skipped input {input_seq}, received already");
                return;
            }
            *last_input_seq = input_seq;
        }
        while state.len + data.len() > MAX_QUEUED_INPUT {
            let Some((dropped, _)) = state.chunks.pop_front() else {
                break;
            };
            state.len -= dropped.len();
            state.dropped += dropped.len() as u64;
            log::debug!(
                "dropped {} bytes of input that the program did not read",
                state.dropped
            );
        }
        state.len += data.len();
        state.chunks.push_back((data, input_seq));
        self.ready.notify_one();
    }

    fn pop(&self) -> Option<(Vec<u8>, u64)> {
        let mut state = self.state.lock();
        loop {
            if let Some((data, input_seq)) = state.chunks.pop_front() {
                state.len -= data.len();
                return Some((data, input_seq));
            }
            if state.closed {
                return None;
            }
            self.ready.wait(&mut state);
        }
    }

    /// Forgets the input that the program did not read yet, which a previous owner sent.
    fn restart(&self) {
        let mut state = self.state.lock();
        state.chunks.clear();
        state.len = 0;
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.chunks.clear();
        state.len = 0;
        self.ready.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_logs_keep_the_last_bytes() {
        let mut log = OutputLog::new(8);
        log.push(b"hello");
        assert_eq!((log.start(), log.head()), (0, 5));
        assert_eq!(log.read(1, 3).as_deref(), Some(&b"ell"[..]));
        assert_eq!(log.read(5, 3).as_deref(), Some(&b""[..]));

        log.push(b" world");
        assert_eq!((log.start(), log.head()), (3, 11));
        assert_eq!(log.read(0, 8), None, "dropped from the log");
        assert_eq!(log.read(3, 100).as_deref(), Some(&b"lo world"[..]));

        log.push(b"0123456789");
        assert_eq!((log.start(), log.head()), (13, 21));
        assert_eq!(log.read(13, 100).as_deref(), Some(&b"23456789"[..]));

        log.clear();
        assert_eq!((log.start(), log.head()), (21, 21));
        assert_eq!(log.read(13, 100), None, "cleared output never comes back");
        log.push(b"!");
        assert_eq!(log.read(21, 100).as_deref(), Some(&b"!"[..]));
    }

    #[test]
    fn input_queues_drop_the_oldest_input() {
        let queue = InputQueue::default();
        let chunk = vec![b'a'; MAX_QUEUED_INPUT / 4];
        for input_seq in 1..=6 {
            queue.push(chunk.clone(), input_seq, "client");
        }
        let state = queue.state.lock();
        assert_eq!(state.len, MAX_QUEUED_INPUT);
        assert_eq!(state.dropped, 2 * chunk.len() as u64);
        assert_eq!(
            state
                .chunks
                .iter()
                .map(|(_, input_seq)| *input_seq)
                .collect::<Vec<_>>(),
            [3, 4, 5, 6]
        );
        drop(state);

        queue.close();
        assert_eq!(queue.pop(), None);
        queue.push(b"late".to_vec(), 7, "client");
        assert_eq!(queue.pop(), None, "a closed queue takes no more input");
    }

    #[test]
    fn input_received_already_is_skipped() {
        let queue = InputQueue::default();
        queue.push(b"a".to_vec(), 1, "first");
        queue.push(b"b".to_vec(), 2, "first");
        queue.push(b"a".to_vec(), 1, "first");
        queue.push(b"b".to_vec(), 2, "first");
        queue.push(b"c".to_vec(), 3, "first");
        queue.push(b"unnumbered".to_vec(), 0, "first");
        queue.push(b"unnumbered".to_vec(), 0, "first");
        let received = std::iter::from_fn(|| {
            let state = queue.state.lock();
            let empty = state.chunks.is_empty();
            drop(state);
            (!empty).then(|| queue.pop()).flatten()
        })
        .collect::<Vec<_>>();
        assert_eq!(
            received,
            [
                (b"a".to_vec(), 1),
                (b"b".to_vec(), 2),
                (b"c".to_vec(), 3),
                (b"unnumbered".to_vec(), 0),
                (b"unnumbered".to_vec(), 0),
            ]
        );

        queue.push(b"queued".to_vec(), 4, "first");
        queue.restart();
        queue.push(b"second".to_vec(), 1, "second");
        assert_eq!(
            queue.pop(),
            Some((b"second".to_vec(), 1)),
            "the input of the previous owner is dropped, and each client numbers its own"
        );
        queue.restart();
        queue.push(b"c".to_vec(), 3, "first");
        queue.push(b"d".to_vec(), 5, "first");
        assert_eq!(
            queue.pop(),
            Some((b"d".to_vec(), 5)),
            "a client that takes the terminal back does not repeat its input"
        );
    }
}
