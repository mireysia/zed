//! Processes in a browser: there are none. `Command` has the API of the other platforms, so that
//! code which starts processes compiles for the web client, but `spawn` fails with
//! `ErrorKind::Unsupported`, and no `Child` is ever made. The web client runs processes on its
//! server.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::process::{ExitStatus, Output};
use std::task::{Context, Poll};

pub use std::process::Stdio;

#[derive(Debug)]
pub struct Command {
    program: OsString,
    args: Vec<OsString>,
}

impl Command {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_owned(),
            args: Vec::new(),
        }
    }

    pub fn arg(&mut self, arg: impl AsRef<OsStr>) -> &mut Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        self
    }

    pub fn get_args(&self) -> impl Iterator<Item = &OsStr> {
        self.args.iter().map(OsString::as_os_str)
    }

    pub fn env(&mut self, _key: impl AsRef<OsStr>, _val: impl AsRef<OsStr>) -> &mut Self {
        self
    }

    pub fn envs<I, K, V>(&mut self, _vars: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        self
    }

    pub fn env_remove(&mut self, _key: impl AsRef<OsStr>) -> &mut Self {
        self
    }

    pub fn env_clear(&mut self) -> &mut Self {
        self
    }

    pub fn current_dir(&mut self, _dir: impl AsRef<Path>) -> &mut Self {
        self
    }

    pub fn stdin(&mut self, _cfg: impl Into<Stdio>) -> &mut Self {
        self
    }

    pub fn stdout(&mut self, _cfg: impl Into<Stdio>) -> &mut Self {
        self
    }

    pub fn stderr(&mut self, _cfg: impl Into<Stdio>) -> &mut Self {
        self
    }

    pub fn kill_on_drop(&mut self, _kill_on_drop: bool) -> &mut Self {
        self
    }

    pub fn spawn(&mut self) -> io::Result<Child> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("cannot run {:?} in the browser", self.program),
        ))
    }

    pub async fn output(&mut self) -> io::Result<Output> {
        self.spawn()?.output().await
    }

    pub async fn status(&mut self) -> io::Result<ExitStatus> {
        self.spawn()?.status().await
    }

    pub fn get_program(&self) -> &OsStr {
        self.program.as_os_str()
    }
}

/// A process that was started: none can be, in a browser. Its methods fail like `spawn`.
#[derive(Debug)]
pub struct Child {
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildStdout>,
    pub stderr: Option<ChildStderr>,
}

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "a browser runs no process")
}

impl Child {
    pub fn id(&self) -> u32 {
        0
    }

    pub fn kill(&mut self) -> io::Result<()> {
        Err(unsupported())
    }

    pub fn try_status(&mut self) -> io::Result<Option<ExitStatus>> {
        Err(unsupported())
    }

    pub fn status(
        &mut self,
    ) -> impl std::future::Future<Output = io::Result<ExitStatus>> + Send + 'static {
        std::future::ready(Err(unsupported()))
    }

    pub async fn output(self) -> io::Result<Output> {
        Err(unsupported())
    }
}

#[derive(Debug)]
pub struct ChildStdin(());

// Callers drop a process's stdin to close it, which tells the process that its input ended, as
// smol's does: dropping this one is that signal, even if there is no process to receive it.
impl Drop for ChildStdin {
    fn drop(&mut self) {}
}

#[derive(Debug)]
pub struct ChildStdout(());

#[derive(Debug)]
pub struct ChildStderr(());

impl futures::AsyncWrite for ChildStdin {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(unsupported()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(unsupported()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(unsupported()))
    }
}

impl futures::AsyncRead for ChildStdout {
    fn poll_read(self: Pin<&mut Self>, _: &mut Context<'_>, _: &mut [u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(unsupported()))
    }
}

impl futures::AsyncRead for ChildStderr {
    fn poll_read(self: Pin<&mut Self>, _: &mut Context<'_>, _: &mut [u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(unsupported()))
    }
}
