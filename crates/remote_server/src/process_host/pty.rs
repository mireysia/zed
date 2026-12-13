//! Starting programs on a pseudo-terminal.
//!
//! alacritty's `tty` module is not used here: the program would inherit the environment of the
//! server, a failed resize would exit the server, and dropping a terminal would block until its
//! program exits. A server running many terminals can afford none of these.

use std::{
    io,
    os::{
        fd::{AsFd, AsRawFd as _, BorrowedFd, OwnedFd},
        unix::process::CommandExt as _,
    },
    path::Path,
    process::{Child, Stdio},
};

use anyhow::{Context as _, Result};
use nix::{
    fcntl::{FcntlArg, FdFlag, fcntl},
    pty::{Winsize, openpty},
    sys::{
        signal::{Signal, killpg},
        termios::{self, InputFlags, SetArg},
    },
    unistd::Pid,
};
use remote::command::RemoteCommand;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PtySize {
    pub cols: u16,
    pub rows: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl PtySize {
    fn to_winsize(self) -> Winsize {
        Winsize {
            ws_row: self.rows,
            ws_col: self.cols,
            ws_xpixel: self.cols.saturating_mul(self.cell_width),
            ws_ypixel: self.rows.saturating_mul(self.cell_height),
        }
    }
}

pub(crate) struct SpawnedPty {
    pub master: OwnedFd,
    pub child: Child,
}

/// Starts `command` on a new pseudo-terminal, in a new session of which it is the leader, with
/// exactly the environment of `command`. `arg0` replaces the name the program sees itself as,
/// `-bash` for a login shell.
///
/// Blocks until the program is started, so it runs on a background thread. The program is a
/// `std` child rather than a `smol` one so that no reaper but the thread waiting for it ever
/// reaps it.
#[allow(clippy::disallowed_methods)]
pub(crate) fn spawn(
    command: &RemoteCommand,
    arg0: Option<&str>,
    cwd: &Path,
    size: PtySize,
) -> Result<SpawnedPty> {
    let pty = openpty(&size.to_winsize(), None).context("opening a pseudo-terminal")?;
    // The server starts other programs, language servers among them, which must not inherit the
    // terminal.
    for fd in [&pty.master, &pty.slave] {
        fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))
            .context("configuring the pseudo-terminal")?;
    }
    // Lets the line discipline erase whole UTF-8 characters, as alacritty does.
    let mut attributes =
        termios::tcgetattr(&pty.slave).context("reading the pseudo-terminal attributes")?;
    attributes.input_flags.insert(InputFlags::IUTF8);
    termios::tcsetattr(&pty.slave, SetArg::TCSANOW, &attributes)
        .context("setting the pseudo-terminal attributes")?;

    let working_dir = cwd.to_string_lossy();
    let child = crate::run_with_script_fallback(command, Some(&working_dir), |mut process| {
        if let Some(arg0) = arg0
            && process.get_program() == command.program.as_str()
        {
            process.arg0(arg0);
        }
        process
            .env_clear()
            .envs(&command.env)
            .current_dir(cwd)
            .stdin(Stdio::from(pty.slave.try_clone()?))
            .stdout(Stdio::from(pty.slave.try_clone()?))
            .stderr(Stdio::from(pty.slave.try_clone()?));
        // SAFETY: only async-signal-safe functions run between fork and exec.
        unsafe {
            process.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                // Stdin is the terminal: make it the controlling terminal of the new session.
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                reset_signals()
            });
        }
        process.spawn()
    })
    .with_context(|| format!("starting {:?}", command.program))?;
    Ok(SpawnedPty {
        master: pty.master,
        child,
    })
}

/// Restores the default mask and dispositions of signals in a child, between fork and exec.
/// The threads of the servers block signals, and the standard library leaves the mask as is.
///
/// # Safety
///
/// Only async-signal-safe functions run here, so it may run between fork and exec.
pub(crate) unsafe fn reset_signals() -> io::Result<()> {
    // SAFETY: `sigemptyset`, `pthread_sigmask` and `signal` are async-signal-safe, and `mask`
    // is initialized by `sigemptyset` before it is read.
    unsafe {
        let mut mask = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        libc::sigemptyset(mask.as_mut_ptr());
        let result = libc::pthread_sigmask(libc::SIG_SETMASK, mask.as_ptr(), std::ptr::null_mut());
        if result != 0 {
            return Err(io::Error::from_raw_os_error(result));
        }
        for signal in [
            libc::SIGCHLD,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGALRM,
        ] {
            libc::signal(signal, libc::SIG_DFL);
        }
    }
    Ok(())
}

/// Unlike alacritty's resize, reports a failure instead of exiting the process.
pub(crate) fn resize(master: BorrowedFd<'_>, size: PtySize) -> io::Result<()> {
    let winsize = size.to_winsize();
    // SAFETY: `winsize` outlives the call, which only reads it.
    if unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &winsize) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The process group in the foreground of the terminal, if any.
pub(crate) fn foreground_process_group(master: impl AsFd) -> Option<Pid> {
    nix::unistd::tcgetpgrp(master)
        .ok()
        .filter(|group| group.as_raw() > 0)
}

pub(crate) fn signal_process_group(group: Pid, signal: Signal) -> Result<()> {
    killpg(group, signal).with_context(|| format!("sending {signal} to process group {group}"))
}
