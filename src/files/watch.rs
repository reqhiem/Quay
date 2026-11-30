use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use notify::event::{CreateKind, ModifyKind};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

use super::git::{HEAVY_DIRS, skip_dirs};
use crate::project::{Host, Location};
use crate::worktree;

/// What filesystem events left for the watch task to do; shared with notify's thread.
#[derive(Default)]
pub(super) struct Inbox {
    /// Events arrived since the watch task last looked.
    pub(super) pending: bool,
    /// Directories created or moved in: inotify watches are per directory, so each needs one.
    pub(super) new_dirs: Vec<PathBuf>,
    /// Events were lost (queue overflow); the whole tree may have changed.
    pub(super) rescan: bool,
    /// Watches left in a folder that isn't a checkout, which also leaves heavy dirs unwatched;
    /// `None` for a checkout.
    pub(super) budget: Option<usize>,
    waker: Option<Waker>,
}

impl Inbox {
    fn wake(&mut self) {
        self.pending = true;
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

pub(super) fn poke(inbox: &Mutex<Inbox>) {
    inbox.lock().unwrap().wake();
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

/// Notify's handler: records what the watch task has to do, and wakes it.
pub(super) fn on_event(
    event: notify::Result<notify::Event>,
    root: &Path,
    skip: &Mutex<Vec<PathBuf>>,
    inbox: &Mutex<Inbox>,
) {
    let event = match event {
        // Our own git commands open and read everything: access events are never changes.
        Ok(e) if e.kind.is_access() => return,
        Ok(e) => e,
        Err(_) => {
            let mut inbox = inbox.lock().unwrap();
            inbox.rescan = true;
            inbox.wake();
            return;
        }
    };
    let rescan = event.need_rescan();
    let paths: Vec<_> = {
        let skip = skip.lock().unwrap();
        event
            .paths
            .iter()
            .filter(|p| relevant(p, root, &skip))
            .collect()
    };
    if !rescan && paths.is_empty() {
        return;
    }
    let mut inbox = inbox.lock().unwrap();
    inbox.rescan |= rescan;
    let arrived = matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder | CreateKind::Any)
            | EventKind::Modify(ModifyKind::Name(_))
    );
    if arrived {
        inbox
            .new_dirs
            .extend(paths.into_iter().filter(|p| p.is_dir()).cloned());
    }
    inbox.wake();
}

/// Whether `dir` is worth a watch: not an ignored dir or nested repo, not git's object store.
fn watchable(dir: &Path, skip: &[PathBuf], plain: bool) -> bool {
    let in_git = dir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == ".git");
    let noise = in_git
        && dir
            .file_name()
            .is_some_and(|n| n == "objects" || n == "logs");
    let heavy = plain
        && dir
            .file_name()
            .is_some_and(|n| HEAVY_DIRS.iter().any(|h| n == *h));
    !noise && !heavy && !skip.iter().any(|s| dir.starts_with(s))
}

fn limit_hit(e: &notify::Error) -> bool {
    matches!(e.kind, notify::ErrorKind::MaxFilesWatch)
}

/// Gives `dir` and its watchable subdirectories one watch each. Only hitting the system's
/// watch limit is an error for a subdirectory; one that vanished or can't be read is skipped.
pub(super) fn watch_tree(
    dir: &Path,
    skip: &[PathBuf],
    plain: bool,
    watch: &mut impl FnMut(&Path) -> notify::Result<()>,
) -> notify::Result<()> {
    watch(dir)?;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir())
            && watchable(&path, skip, plain)
            && let Err(e) = watch_tree(&path, skip, plain, watch)
            && limit_hit(&e)
        {
            return Err(e);
        }
    }
    Ok(())
}

/// Most directories watched in a folder that isn't a checkout.
const PLAIN_DIRS: usize = 1_000;

/// Takes one watch from a plain folder's budget. A home folder would otherwise take the
/// user's whole inotify limit; hitting the cap makes the panel poll instead.
fn spend(left: &mut Option<usize>) -> notify::Result<()> {
    match left {
        Some(0) => Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch)),
        Some(n) => {
            *n -= 1;
            Ok(())
        }
        None => Ok(()),
    }
}

/// Watches the worktree directory by directory, so ignored ones (`target/`, `node_modules/`)
/// cost no inotify watches, plus the git dirs of a linked worktree that live outside it. A
/// folder that isn't a checkout has no git dirs, skips [`HEAVY_DIRS`] and is capped at
/// [`PLAIN_DIRS`] watches (past that the panel polls). Events under `skip` are dropped; this fills
/// it from git, and every snapshot refreshes it. Directories created later are watched by
/// [`rewatch`].
pub(super) fn start_watching(
    root: &Path,
    inbox: Arc<Mutex<Inbox>>,
    skip: Arc<Mutex<Vec<PathBuf>>>,
) -> Result<Arc<Mutex<RecommendedWatcher>>, String> {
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
    let skipped: Vec<PathBuf> = skip_dirs(&location).iter().map(|d| root.join(d)).collect();
    skip.lock().unwrap().clone_from(&skipped);
    let mut left = git_dir.is_none().then_some(PLAIN_DIRS);

    let own_root = root.to_owned();
    let handler = inbox.clone();
    let mut watcher =
        notify::recommended_watcher(move |event| on_event(event, &own_root, &skip, &handler))
            .map_err(|e| e.to_string())?;
    let at = |path: &Path, e: notify::Error| format!("{}: {e}", path.display());
    watch_tree(root, &skipped, left.is_some(), &mut |dir| {
        spend(&mut left)?;
        watcher.watch(dir, RecursiveMode::NonRecursive)
    })
    .map_err(|e| at(root, e))?;
    inbox.lock().unwrap().budget = left;
    for (dir, mode) in [
        (git_dir, RecursiveMode::NonRecursive),
        (common_dir.map(|d| d.join("refs")), RecursiveMode::Recursive),
    ] {
        if let Some(dir) = dir.filter(|d| !d.starts_with(root)) {
            watcher.watch(&dir, mode).map_err(|e| at(&dir, e))?;
        }
    }
    Ok(Arc::new(Mutex::new(watcher)))
}

/// Watches the directories events reported since the last call, or the whole tree again after
/// lost events. Run it before rereading the disk, so nothing created in between is missed.
pub(super) fn rewatch(
    watcher: &Mutex<RecommendedWatcher>,
    root: &Path,
    inbox: &Mutex<Inbox>,
    skip: &Mutex<Vec<PathBuf>>,
) -> Result<(), String> {
    let (mut dirs, rescan, mut left) = {
        let mut inbox = inbox.lock().unwrap();
        (
            std::mem::take(&mut inbox.new_dirs),
            std::mem::take(&mut inbox.rescan),
            inbox.budget,
        )
    };
    if rescan {
        dirs = vec![root.to_owned()];
        // The whole tree is watched again, so none of the old watches count.
        left = left.map(|_| PLAIN_DIRS);
    }
    let plain = left.is_some();
    if dirs.is_empty() {
        return Ok(());
    }
    // A `node_modules/` or `target/` created since the last snapshot isn't in the list yet.
    let fresh = skip_dirs(&Location {
        host: Host::Local,
        path: root.to_owned(),
    });
    let skip = {
        let mut skip = skip.lock().unwrap();
        skip.extend(fresh.iter().map(|d| root.join(d)));
        skip.clone()
    };
    let mut watcher = watcher.lock().unwrap();
    for dir in dirs.iter().filter(|d| watchable(d, &skip, plain)) {
        let watched = watch_tree(dir, &skip, plain, &mut |d| {
            spend(&mut left)?;
            watcher.watch(d, RecursiveMode::NonRecursive)
        });
        if let Err(e) = watched
            && limit_hit(&e)
        {
            return Err(format!("{}: {e}", dir.display()));
        }
    }
    inbox.lock().unwrap().budget = left;
    Ok(())
}
