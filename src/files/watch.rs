use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};

use crate::project::{Host, Location};
use crate::worktree;

/// Whether filesystem events arrived since the watch task last looked; shared with notify's thread.
#[derive(Default)]
pub(super) struct Inbox {
    pub(super) pending: bool,
    waker: Option<Waker>,
}

pub(super) fn poke(inbox: &Mutex<Inbox>) {
    let mut inbox = inbox.lock().unwrap();
    inbox.pending = true;
    if let Some(waker) = inbox.waker.take() {
        waker.wake();
    }
}

pub(super) async fn pending(inbox: &Mutex<Inbox>) {
    poll_fn(|task| {
        let mut inbox = inbox.lock().unwrap();
        if inbox.pending {
            Poll::Ready(())
        } else {
            inbox.waker = Some(task.waker().clone());
            Poll::Pending
        }
    })
    .await
}

/// Whether a change at `path` can alter git status, the tree or an open file. A false
/// positive costs one refresh, a false negative a stale panel, so this only drops known noise.
pub(super) fn relevant(path: &Path, root: &Path, ignored: &[PathBuf]) -> bool {
    if ignored.iter().any(|dir| path.starts_with(dir)) {
        return false;
    }
    // The git dirs of a linked worktree live outside the root.
    let parts: Vec<_> = path
        .strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str())
        .collect();
    let Some(git) = parts.iter().position(|c| *c == ".git") else {
        return true;
    };
    let inside = &parts[git + 1..];
    !(inside.is_empty()
        || inside[0] == "objects"
        || inside[0] == "logs"
        || path.extension().is_some_and(|e| e == "lock")
        || path.file_name().is_some_and(|n| n == "FETCH_HEAD"))
}

/// Watches the worktree, plus the git dirs of a linked worktree that live outside it. A folder
/// that isn't a checkout (a home folder, say) only has its top level watched: a recursive watch
/// would be unbounded and every event rewalks it. Events under `skip` are dropped, not their
/// watches; every snapshot refreshes that list, so a `target/` created later is skipped after
/// the first refresh it causes.
pub(super) fn start_watching(
    root: &Path,
    inbox: Arc<Mutex<Inbox>>,
    skip: Arc<Mutex<Vec<PathBuf>>>,
) -> Result<RecommendedWatcher, String> {
    let location = Location {
        host: Host::Local,
        path: root.to_owned(),
    };
    let git = worktree::run(
        &location,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
        ],
    )
    .unwrap_or_default();
    let mut git = git.lines().map(PathBuf::from);
    let (git_dir, common_dir) = (git.next(), git.next());
    let own_root = root.to_owned();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let wanted = match &event {
            // Our own git commands open and read everything: access events are never changes.
            Ok(e) if e.kind.is_access() => false,
            Ok(e) => {
                let skip = skip.lock().unwrap();
                e.need_rescan() || e.paths.iter().any(|p| relevant(p, &own_root, &skip))
            }
            Err(_) => true,
        };
        if wanted {
            poke(&inbox);
        }
    })
    .map_err(|e| e.to_string())?;
    let watch = |watcher: &mut RecommendedWatcher, path: &Path, mode| {
        watcher
            .watch(path, mode)
            .map_err(|e| format!("{}: {e}", path.display()))
    };
    let mode = if git_dir.is_some() {
        RecursiveMode::Recursive
    } else {
        RecursiveMode::NonRecursive
    };
    watch(&mut watcher, root, mode)?;
    for (dir, mode) in [
        (git_dir, RecursiveMode::NonRecursive),
        (common_dir.map(|d| d.join("refs")), RecursiveMode::Recursive),
    ] {
        if let Some(dir) = dir.filter(|d| !d.starts_with(root)) {
            watch(&mut watcher, &dir, mode)?;
        }
    }
    Ok(watcher)
}
