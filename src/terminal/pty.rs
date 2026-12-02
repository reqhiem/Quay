use std::{
    collections::HashMap,
    fs::File,
    future::{Future, poll_fn},
    io::{self, Read, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    pin::Pin,
    sync::{Arc, mpsc},
    task::{Poll, Waker},
    time::{Duration, Instant},
};

use alacritty_terminal::{
    event::WindowSize,
    sync::FairMutex,
    tty::{self, Options, Pty, Shell},
};
use gpui_kit::*;

use super::{TerminalEvent, TerminalView};

pub(super) fn window_size(cols: usize, rows: usize, cell: Size<Pixels>) -> WindowSize {
    let clamp = |n: usize| n.min(usize::from(u16::MAX)) as u16;
    WindowSize {
        num_lines: clamp(rows),
        num_cols: clamp(cols),
        cell_width: f32::from(cell.width) as u16,
        cell_height: f32::from(cell.height) as u16,
    }
}

pub fn shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
}

/// Quay may run inside tmux, Claude Code or a git hook: a stray tmux command in a child must not
/// reach that session, an agent started here must not think it is nested in another one, and
/// git must not act on the repository Quay was launched from. Only Claude's and a Teams lead's
/// session markers go; users set CLAUDE_CODE_* config variables globally. The git variables are
/// the output of `git rev-parse --local-env-vars`.
pub(crate) const INHERITED: [&str; 21] = [
    "TMUX",
    "TMUX_PANE",
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "QUAY_TEAM_LEAD",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Removes [`INHERITED`] from the environment `cmd` will start with.
pub(crate) fn without_inherited_env(cmd: &mut std::process::Command) -> &mut std::process::Command {
    for var in INHERITED {
        cmd.env_remove(var);
    }
    cmd
}

pub(super) fn spawn(
    program: &str,
    args: &[&str],
    cwd: &Path,
    size: WindowSize,
) -> io::Result<(Pty, File)> {
    // tty::Options can only add variables, so `env -u` removes them in the child.
    let argv = INHERITED
        .iter()
        .flat_map(|var| ["-u", var])
        .chain([program])
        .chain(args.iter().copied())
        .map(String::from)
        .collect();
    let options = Options {
        shell: Some(Shell::new("/usr/bin/env".into(), argv)),
        working_directory: Some(cwd.to_owned()),
        env: HashMap::from([
            ("TERM".into(), "xterm-256color".into()),
            ("COLORTERM".into(), "truecolor".into()),
        ]),
        ..Options::default()
    };
    let pty = tty::new(&options, size, 0)?;
    // tty::new leaves the master non-blocking for alacritty's poll loop. Without libc,
    // UnixStream::set_nonblocking (an fd-generic FIONBIO ioctl) is the std way to undo it.
    // The flag is shared by every clone, so writes block too: they go through `writer`.
    let reader = UnixStream::from(OwnedFd::from(pty.file().try_clone()?));
    reader.set_nonblocking(false)?;
    Ok((pty, File::from(OwnedFd::from(reader))))
}

/// Writes to the PTY on its own thread: a child that stops reading fills the kernel buffer,
/// and the blocking write that follows must not stall the UI.
pub(super) fn writer(mut pty: File) -> mpsc::Sender<Vec<u8>> {
    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        for bytes in receiver {
            // Fails only once the child is gone; there is no one left to tell.
            if pty.write_all(&bytes).is_err() {
                break;
            }
        }
    });
    sender
}

/// How much output a view may fall behind before its source holds back.
pub(crate) const INBOX_LIMIT: usize = 1 << 20;
pub(super) const BATCH_GAP: Duration = Duration::from_millis(4);

/// Output waiting for a view, filled by a reader thread.
#[derive(Default)]
pub(crate) struct Inbox {
    pub(crate) bytes: Vec<u8>,
    waker: Option<Waker>,
    pub(crate) closed: bool,
    /// Runs once the view has taken and fed everything queued so far.
    pub(crate) drained: Option<Box<dyn FnOnce() + Send>>,
}

impl Inbox {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
        self.wake();
    }

    /// The source is gone: the view feeds what is left and reports the exit.
    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.wake();
    }

    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

/// Reads the PTY on its own thread into an inbox for `pump`.
pub(super) fn read(mut reader: File) -> Arc<FairMutex<Inbox>> {
    let inbox = Arc::new(FairMutex::new(Inbox::default()));
    let sink = Arc::clone(&inbox);
    std::thread::spawn(move || {
        let mut buf = vec![0; 1 << 16];
        loop {
            // Backpressure: leave output in the kernel buffer so a flooding child (`yes`) stalls
            // instead of growing the inbox without bound.
            // ponytail: sleep-polls while full; a condvar if this ever shows up in a profile.
            while sink.lock().bytes.len() > INBOX_LIMIT {
                std::thread::sleep(Duration::from_millis(1));
            }
            let read = reader.read(&mut buf);
            let mut inbox = sink.lock();
            match read {
                Ok(n) if n > 0 => inbox.push(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                // EIO (or EOF) once the child and everything it spawned closed the PTY.
                _ => {
                    inbox.close();
                    break;
                }
            }
        }
    });
    inbox
}

/// Feeds the view from `inbox`. Output piles up there until the view takes it, so each
/// wake feeds and repaints once per batch, not once per read.
pub(super) fn pump(inbox: Arc<FairMutex<Inbox>>, cx: &mut Context<TerminalView>) -> Task<()> {
    cx.spawn(async move |view, cx| {
        loop {
            let Ok(deadline) = view.read_with(cx, |view, _| view.emulator.sync_deadline()) else {
                break;
            };
            // Wake at an open synchronized update's deadline even if no more output comes.
            let mut expiry = deadline.map(|deadline| {
                cx.background_executor()
                    .timer(deadline.saturating_duration_since(Instant::now()))
            });
            let (bytes, closed, drained) = poll_fn(|task| {
                let expired = expiry
                    .as_mut()
                    .is_some_and(|timer| Pin::new(timer).poll(task).is_ready());
                let mut inbox = inbox.lock();
                if inbox.bytes.is_empty() && !inbox.closed && !expired {
                    inbox.waker = Some(task.waker().clone());
                    Poll::Pending
                } else {
                    let bytes = std::mem::take(&mut inbox.bytes);
                    Poll::Ready((bytes, inbox.closed, inbox.drained.take()))
                }
            })
            .await;
            let fed = view.update(cx, |view, cx| {
                view.feed(&bytes);
                cx.notify();
            });
            if fed.is_err() {
                break;
            }
            if let Some(drained) = drained {
                drained();
            }
            if closed {
                // A program that died mid-update never ends it; show what it last drew.
                let _ = view.update(cx, |view, cx| {
                    view.emulator.parser.stop_sync(&mut view.emulator.term);
                    cx.notify();
                });
                // The PTY can close a moment before the SIGCHLD that carries the exit status.
                let mut code = None;
                for _ in 0..20 {
                    match view.update(cx, |view, _| view.exit_status()) {
                        Ok(Some(status)) => {
                            code = status;
                            break;
                        }
                        Ok(None) => {
                            cx.background_executor()
                                .timer(Duration::from_millis(10))
                                .await
                        }
                        Err(_) => return,
                    }
                }
                let _ = view.update(cx, |_, cx| cx.emit(TerminalEvent::Exited(code)));
                break;
            }
            // The poll above never pends under sustained output; yield so frames and keys get through.
            cx.background_executor().timer(BATCH_GAP).await;
        }
    })
}
