use std::collections::{HashSet, VecDeque};
use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

use super::git::{HEAVY_DIRS, ignored_dirs, skip_dirs};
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
    /// Paths deleted or moved away; notify dropped their watches and those below them.
    pub(super) gone: Vec<PathBuf>,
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
    // ponytail: a linear scan of the skip list per event; a sorted prefix lookup if lists grow.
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
    // A skipped entry coming or going changes the tree; writes to it and churn inside it don't.
    let own = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
    );
    let paths: Vec<_> = {
        let skip = skip.lock().unwrap();
        event
            .paths
            .iter()
            .filter(|p| relevant(p, root, &skip) || (own && skip.iter().any(|s| s == *p)))
            .collect()
    };
    if !rescan && paths.is_empty() {
        return;
    }
    let mut inbox = inbox.lock().unwrap();
    inbox.rescan |= rescan;
    if matches!(
        event.kind,
        EventKind::Remove(RemoveKind::Folder | RemoveKind::Any)
            | EventKind::Modify(ModifyKind::Name(RenameMode::From))
    ) {
        inbox.gone.extend(paths.iter().map(|p| p.to_path_buf()));
    }
    let arrived = matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder | CreateKind::Any)
            | EventKind::Modify(ModifyKind::Name(_))
    );
    if arrived {
        inbox.new_dirs.extend(
            paths
                .into_iter()
                // Not through symlinks: one to `/` would watch the whole disk.
                .filter(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
                .cloned(),
        );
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

/// Directories under `repo` the watcher skips: those git ignores, plus nested repos when `repo`
/// is the worktree. Absolute; empty outside a checkout.
fn skipped_in(repo: &Path, worktree: bool) -> Vec<PathBuf> {
    let location = Location {
        host: Host::Local,
        path: repo.to_owned(),
    };
    let dirs = if worktree {
        skip_dirs(&location)
    } else {
        ignored_dirs(&location)
    };
    dirs.iter().map(|d| repo.join(d)).collect()
}

/// Gives `dir` and its watchable subdirectories one watch each, breadth first so a watch limit
/// leaves the deepest dirs unwatched, not a shallow sibling. Only hitting a limit is an error for
/// a subdirectory; one that vanished or can't be read is skipped. In a folder that isn't a
/// checkout, a nested repo's ignored dirs join `skip` as the walk finds it.
pub(super) fn watch_tree(
    dir: &Path,
    skip: &mut Vec<PathBuf>,
    plain: bool,
    watch: &mut impl FnMut(&Path) -> notify::Result<()>,
) -> notify::Result<()> {
    let mut queue = VecDeque::from([dir.to_owned()]);
    while let Some(next) = queue.pop_front() {
        let root = next == dir;
        if let Err(e) = watch(&next) {
            if root || limit_hit(&e) {
                return Err(e);
            }
            continue;
        }
        // ponytail: one `git ls-files` per nested repo on each full walk, so every 30 s while the
        // system limit holds; cache it per repo if that shows.
        if plain && next.join(".git").exists() {
            skip.extend(skipped_in(&next, false));
        }
        let entries = match std::fs::read_dir(&next) {
            Ok(entries) => entries,
            Err(e) if root => return Err(notify::Error::io(e)),
            Err(_) => continue,
        };
        queue.extend(entries.flatten().filter_map(|entry| {
            let path = entry.path();
            (entry.file_type().is_ok_and(|t| t.is_dir()) && watchable(&path, skip, plain))
                .then_some(path)
        }));
    }
    Ok(())
}

/// Most directories watched in a folder that isn't a checkout: an eighth of the user's inotify
/// limit, which other apps (an editor, say) share. A home folder would otherwise take it all.
fn plain_dirs() -> usize {
    std::fs::read_to_string("/proc/sys/fs/inotify/max_user_watches")
        .ok()
        .and_then(|n| n.trim().parse::<usize>().ok())
        .map_or(8_192, |n| n / 8)
}

/// Why some directories went unwatched: our own cap of `ours` folders, else the system's limit.
pub(super) fn limit_note(ours: Option<usize>) -> String {
    match ours {
        Some(cap) => format!("Over {cap} folders, so some aren't watched"),
        None => "System watch limit reached (fs.inotify.max_user_watches), so some folders aren't watched"
            .to_owned(),
    }
}

/// Why [`rewatch`] left some of the worktree unwatched.
#[derive(Debug, PartialEq)]
pub(super) enum Unwatched {
    /// A watch limit, as [`limit_note`] tells.
    Limit(String),
    /// The root itself is gone or unreadable, so nothing is watched.
    Root(String),
}

/// The watcher and the worktree directories it watches, one inotify watch each.
pub(super) struct Watches {
    watcher: RecommendedWatcher,
    pub(super) dirs: HashSet<PathBuf>,
    /// Most `dirs` in a folder that isn't a checkout, which also leaves heavy dirs unwatched;
    /// `None` for a checkout.
    pub(super) cap: Option<usize>,
    /// The git dirs of a linked worktree, outside it, that a watch limit left out.
    pub(super) git_dirs: Vec<(PathBuf, RecursiveMode)>,
}

impl Watches {
    fn spent(&self) -> bool {
        self.cap.is_some_and(|cap| self.dirs.len() >= cap)
    }

    fn note(&self) -> String {
        limit_note(self.cap.filter(|_| self.spent()))
    }

    /// Watches `dir` unless it already is. Only a watch actually made counts against the cap,
    /// so a spent cap is always ours and any other limit error is the system's.
    fn watch(&mut self, dir: &Path) -> notify::Result<()> {
        if self.dirs.contains(dir) {
            return Ok(());
        }
        if self.spent() {
            return Err(notify::Error::new(notify::ErrorKind::MaxFilesWatch));
        }
        self.watcher.watch(dir, RecursiveMode::NonRecursive)?;
        self.dirs.insert(dir.to_owned());
        Ok(())
    }

    /// Unwatches each of `gone` it watches, and all below it. notify does that itself when the
    /// parent's watch sees the move, which the root's never does; for a deleted dir it's a no-op.
    fn forget(&mut self, gone: Vec<PathBuf>) {
        let gone: HashSet<_> = gone.into_iter().filter(|p| self.dirs.contains(p)).collect();
        if gone.is_empty() {
            return;
        }
        let watcher = &mut self.watcher;
        self.dirs.retain(|d| {
            let keep = !d.ancestors().any(|a| gone.contains(a));
            if !keep {
                let _ = watcher.unwatch(d);
            }
            keep
        });
    }
}

/// Watches the worktree directory by directory, so ignored ones (`target/`, `node_modules/`)
/// cost no inotify watches, plus the git dirs of a linked worktree that live outside it. A
/// folder that isn't a checkout has no git dirs, skips [`HEAVY_DIRS`] and what its nested repos
/// ignore, and is capped at [`plain_dirs`] watches. Events under `skip` are dropped; this fills
/// it, and every snapshot of a checkout refreshes it. Directories created later are watched by
/// [`rewatch`].
///
/// Hitting a watch limit keeps the watches made so far and returns why the rest are missing.
pub(super) fn start_watching(
    root: &Path,
    inbox: Arc<Mutex<Inbox>>,
    skip: Arc<Mutex<Vec<PathBuf>>>,
) -> Result<(Arc<Mutex<Watches>>, Option<String>), String> {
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
    let plain = git_dir.is_none();
    let mut skipped = if plain {
        Vec::new()
    } else {
        skipped_in(root, true)
    };
    skip.lock().unwrap().clone_from(&skipped);

    let (own_root, handler, events_skip) = (root.to_owned(), inbox.clone(), skip.clone());
    let watcher = notify::recommended_watcher(move |event| {
        on_event(event, &own_root, &events_skip, &handler)
    })
    .map_err(|e| e.to_string())?;
    let mut watches = Watches {
        watcher,
        dirs: HashSet::new(),
        cap: plain.then(plain_dirs),
        git_dirs: Vec::new(),
    };
    let at = |path: &Path, e: notify::Error| format!("{}: {e}", path.display());
    let mut partial = None;
    // Git's dirs first: missing them would hide commits and branch switches.
    for (dir, mode) in [
        (git_dir, RecursiveMode::NonRecursive),
        (common_dir.map(|d| d.join("refs")), RecursiveMode::Recursive),
    ] {
        if let Some(dir) = dir.filter(|d| !d.starts_with(root)) {
            match watches.watcher.watch(&dir, mode) {
                Err(e) if limit_hit(&e) => {
                    partial = Some(watches.note());
                    watches.git_dirs.push((dir, mode));
                }
                Err(e) => return Err(at(&dir, e)),
                Ok(()) => {}
            }
        }
    }
    let watched = watch_tree(root, &mut skipped, plain, &mut |dir| watches.watch(dir));
    match watched {
        // Not even the root: nothing is watched, so it's a failure, not a partial watch.
        Err(e) if watches.dirs.is_empty() => return Err(at(root, e)),
        Err(e) if limit_hit(&e) => partial = Some(watches.note()),
        Err(e) => return Err(at(root, e)),
        Ok(()) => {}
    }
    *skip.lock().unwrap() = skipped;
    Ok((Arc::new(Mutex::new(watches)), partial))
}

/// Watches the directories events reported since the last call, or the whole tree again after
/// lost events, or on `retry` while there's room for the dirs a limit left out. Run it before
/// rereading the disk, so nothing created in between is missed.
///
/// Returns whether the whole tree is now watched, which only a full walk can tell. Hitting a
/// watch limit keeps the watches made and returns why the rest are missing.
pub(super) fn rewatch(
    watches: &Mutex<Watches>,
    root: &Path,
    inbox: &Mutex<Inbox>,
    skip: &Mutex<Vec<PathBuf>>,
    retry: bool,
) -> Result<bool, Unwatched> {
    let (mut dirs, rescan, gone) = {
        let mut inbox = inbox.lock().unwrap();
        (
            std::mem::take(&mut inbox.new_dirs),
            std::mem::take(&mut inbox.rescan),
            std::mem::take(&mut inbox.gone),
        )
    };
    let mut watches = watches.lock().unwrap();
    // Before the new dirs, so one deleted and made again ends up watched.
    watches.forget(gone);
    if !watches.dirs.contains(root) {
        let note = format!("{}: moved or deleted", root.display());
        return Err(Unwatched::Root(note));
    }
    // ponytail: no retry once the cap is spent, so if the dirs it left out are all deleted the
    // warning stays until a rescan; walking up to the cap every 30 s costs too much.
    let full = rescan || (retry && !watches.spent());
    if full {
        dirs = vec![root.to_owned()];
    }
    if dirs.is_empty() {
        return Ok(false);
    }
    let plain = watches.cap.is_some();
    // Walked on a copy: notify's thread reads `skip`, and each watch waits on that thread. A
    // checkout's comes whole from git, with any `target/` made since the last snapshot.
    let mut found = if !plain {
        skipped_in(root, true)
    } else if full {
        Vec::new()
    } else {
        // A `dist/` made in a nested repo since its list was read isn't in it yet.
        // ponytail: only the repos holding new dirs, so an edited `.gitignore` applies, and a
        // watched dir it now ignores is refunded, at the next rescan; watch `.gitignore` files
        // if that bites.
        let repos: HashSet<_> = dirs
            .iter()
            .filter_map(|d| {
                d.ancestors()
                    .skip(1)
                    .take_while(|a| a.starts_with(root))
                    .find(|a| a.join(".git").exists())
            })
            .collect();
        let mut found = skip.lock().unwrap().clone();
        found.extend(repos.into_iter().flat_map(|repo| skipped_in(repo, false)));
        found
    };
    // Lost events may hide deletes and moves, so every watch goes and is made again. All go
    // first: a dir renamed since keeps its inode, so its new watch shares the old path's.
    if rescan {
        let watches = &mut *watches;
        for dir in std::mem::take(&mut watches.dirs) {
            let _ = watches.watcher.unwatch(&dir);
        }
    }
    if full {
        let Watches {
            watcher, git_dirs, ..
        } = &mut *watches;
        // Any failure keeps one pending: dropped, the tree would pass for fully watched.
        git_dirs.retain(|(dir, mode)| watcher.watch(dir, *mode).is_err());
    }
    let mut hit = false;
    for dir in &dirs {
        // A full walk's dir is the worktree itself, watched whatever its name.
        if !full && !watchable(dir, &found, plain) {
            continue;
        }
        let walked = watch_tree(dir, &mut found, plain, &mut |d| watches.watch(d));
        match walked {
            // Only the root's own watch or listing fails a full walk, and then nothing is.
            Err(e) if full && (!limit_hit(&e) || !watches.dirs.contains(root)) => {
                return Err(Unwatched::Root(format!("{}: {e}", root.display())));
            }
            Err(e) if limit_hit(&e) => {
                hit = true;
                break;
            }
            _ => {}
        }
    }
    let mut skip = skip.lock().unwrap();
    // A plain folder's walk cut short missed some nested repos, so it only adds to the list.
    if plain && hit {
        found.append(&mut skip);
    }
    found.sort();
    found.dedup();
    *skip = found;
    if hit || !watches.git_dirs.is_empty() {
        Err(Unwatched::Limit(watches.note()))
    } else {
        Ok(full)
    }
}
