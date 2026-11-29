use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, Once};
use std::task::{Poll, Waker};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};

use gpui_kit::assets::IconName;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::tree::{TreeEvent, TreeItem, TreeState, tree};
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::project::{Host, Location};
use crate::worktree;

actions!(files, [OpenSelected]);

pub fn init(cx: &mut App) {
    // The tree's own Enter only toggles folders; this opens the selected file.
    cx.bind_keys([
        KeyBinding::new("enter", OpenSelected, Some("Tree")),
        KeyBinding::new("enter", OpenSelected, Some("FileChange")),
    ]);
}

/// Asks the workspace to open a file of the current worktree, by absolute path.
pub struct OpenFile(pub Location);

/// Sent after each batch of filesystem events (or fallback poll), and when the window is
/// activated, whichever worktree is selected: open files check themselves against the disk.
pub struct Tick;

#[derive(Debug, PartialEq)]
struct Change {
    /// M modified, A added, D deleted, R renamed, ? untracked, U unmerged.
    status: char,
    path: String,
}

struct Snapshot {
    branch: Option<String>,
    files: Vec<String>,
    changes: Vec<Change>,
    /// Repo-relative directories whose events the watcher drops: ignored ones and nested repos.
    skip: Vec<String>,
}

enum Load {
    Loading,
    Loaded,
    Failed(String),
}

/// Events are batched this long before the panel rereads git.
const DEBOUNCE: Duration = Duration::from_millis(300);

/// How often the panel rereads git while the window is active, when it can't watch the disk.
const FALLBACK_POLL: Duration = Duration::from_secs(30);

/// Whether filesystem events arrived since the watch task last looked; shared with notify's thread.
#[derive(Default)]
struct Inbox {
    pending: bool,
    waker: Option<Waker>,
}

fn poke(inbox: &Mutex<Inbox>) {
    let mut inbox = inbox.lock().unwrap();
    inbox.pending = true;
    if let Some(waker) = inbox.waker.take() {
        waker.wake();
    }
}

async fn pending(inbox: &Mutex<Inbox>) {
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
fn relevant(path: &Path, root: &Path, ignored: &[PathBuf]) -> bool {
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

/// Watches the worktree, plus the git dirs of a linked worktree that live outside it. Events
/// under `skip` are dropped, not their watches; every snapshot refreshes that list, so a
/// `target/` created later is skipped after the first refresh it causes.
fn start_watching(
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
    // Outside a checkout (a home folder, say) every write would rerun a git that fails.
    if git_dir.is_none() {
        return Err(format!("{} is not a git worktree", root.display()));
    }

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
    watch(&mut watcher, root, RecursiveMode::Recursive)?;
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

pub struct FilesPanel {
    worktree: Location,
    tree: Entity<TreeState>,
    state: Load,
    branch: Option<String>,
    files: Vec<String>,
    changes: Vec<Change>,
    letters: Rc<HashMap<String, char>>,
    /// Open folders, kept across reloads since a reload rebuilds the tree.
    expanded: HashSet<SharedString>,
    changes_open: bool,
    /// A file revealed before the tree loaded, selected once it has.
    revealed: Option<Location>,
    // Replacing the task cancels the previous load, so a stale result never lands.
    _load: Task<()>,
    /// Shared with the watcher's event handler, see [`start_watching`].
    skip: Arc<Mutex<Vec<PathBuf>>>,
    // Replacing the task drops its watcher.
    _watch: Task<()>,
    window: AnyWindowHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OpenFile> for FilesPanel {}
impl EventEmitter<Tick> for FilesPanel {}

impl FilesPanel {
    /// Idle, watching nothing, until [`set_worktree`](Self::set_worktree) points it at one.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        let expanded = cx.subscribe(&tree, |this, _, event: &TreeEvent, _| match event {
            TreeEvent::Expanded(id) => {
                this.expanded.insert(id.clone());
            }
            TreeEvent::Collapsed(id) => {
                this.expanded.remove(id);
            }
        });
        let activated = cx.observe_window_activation(window, |_, window, cx| {
            if window.is_window_active() {
                cx.emit(Tick);
            }
        });
        Self {
            worktree: idle(),
            tree,
            state: Load::Loading,
            branch: None,
            files: Vec::new(),
            changes: Vec::new(),
            letters: Rc::default(),
            expanded: HashSet::new(),
            changes_open: true,
            revealed: None,
            _load: Task::ready(()),
            skip: Arc::default(),
            _watch: Task::ready(()),
            window: window.window_handle(),
            _subscriptions: vec![expanded, activated],
        }
    }

    /// Rereads git when the local worktree changes on disk. Without a watcher (remote, or the
    /// system refused one) it polls slowly while the window is active; remote worktrees only
    /// tick, they are loaded once per selection.
    fn watch(&mut self, cx: &mut Context<Self>) {
        let (location, window) = (self.worktree.clone(), self.window);
        let skip = Arc::new(Mutex::new(Vec::new()));
        self.skip = skip.clone();
        self._watch = cx.spawn(async move |this, cx| {
            let local = location.host == Host::Local;
            let inbox = Arc::new(Mutex::new(Inbox::default()));
            let watcher = if local {
                let (path, inbox) = (location.path.clone(), inbox.clone());
                cx.background_executor()
                    .spawn(async move { start_watching(&path, inbox, skip) })
                    .await
                    .inspect_err(|e| {
                        static LOGGED: Once = Once::new();
                        LOGGED.call_once(|| {
                            eprintln!("quay: can't watch files ({e}); polling git every 30 s")
                        });
                    })
                    .ok()
            } else {
                None
            };
            let watching = watcher.is_some();
            // Changes may have landed between the first load and the watch starting.
            poke(&inbox);
            loop {
                if watching {
                    pending(&inbox).await;
                    cx.background_executor().timer(DEBOUNCE).await;
                    // Events within the debounce are covered by this refresh.
                    inbox.lock().unwrap().pending = false;
                } else {
                    cx.background_executor().timer(FALLBACK_POLL).await;
                    match window.update(cx, |_, window, _| window.is_window_active()) {
                        Ok(true) => {}
                        Ok(false) => continue,
                        Err(_) => break,
                    }
                }
                let Ok(read) = this.update(cx, |_, cx| {
                    cx.emit(Tick);
                    local.then(|| location.clone())
                }) else {
                    break;
                };
                let Some(read) = read else { continue };
                // Awaited, so a slow git can't pile up; events meanwhile wait for the next round.
                let result = cx
                    .background_executor()
                    .spawn({
                        let read = read.clone();
                        async move { snapshot(&read) }
                    })
                    .await;
                let applied = this.update(cx, |this, cx| {
                    if this.worktree == read {
                        this.apply(result, cx);
                    }
                });
                if applied.is_err() {
                    break;
                }
            }
            drop(watcher);
        });
    }

    /// Shows `worktree`, or goes idle with `None`.
    pub fn set_worktree(&mut self, worktree: Option<Location>, cx: &mut Context<Self>) {
        let worktree = worktree.unwrap_or_else(idle);
        if worktree == self.worktree {
            return;
        }
        self.worktree = worktree;
        self.expanded.clear();
        self.revealed = None;
        self.apply(
            Ok(Snapshot {
                branch: None,
                files: Vec::new(),
                changes: Vec::new(),
                skip: Vec::new(),
            }),
            cx,
        );
        self.state = Load::Loading;
        if self.worktree == idle() {
            // Dropping the tasks stops the watcher and any load in flight.
            self._watch = Task::ready(());
            self._load = Task::ready(());
            return;
        }
        self.watch(cx);
        self.load(cx);
    }

    pub fn worktree(&self) -> &Location {
        &self.worktree
    }

    /// The git status letter of `file`, an absolute path in this worktree.
    pub fn status(&self, file: &Location) -> Option<char> {
        self.letters.get(self.relative(file)?).copied()
    }

    /// Selects `file` in the tree, opening its folders, when it is in this worktree.
    pub fn reveal(&mut self, file: &Location, cx: &mut Context<Self>) {
        if !matches!(self.state, Load::Loaded) {
            self.revealed = Some(file.clone());
            return;
        }
        let Some(id) = self.relative(file).map(SharedString::from) else {
            return;
        };
        self.tree.update(cx, |tree, cx| {
            tree.reveal_item(&id, ScrollStrategy::Nearest, cx);
            let ix = tree.index_of(&id);
            tree.set_selected_index(ix, cx);
        });
    }

    fn relative<'a>(&self, file: &'a Location) -> Option<&'a str> {
        if file.host != self.worktree.host {
            return None;
        }
        file.path.strip_prefix(&self.worktree.path).ok()?.to_str()
    }

    fn open(&self, relative: &str, cx: &mut Context<Self>) {
        cx.emit(OpenFile(Location {
            host: self.worktree.host.clone(),
            path: self.worktree.path.join(relative),
        }));
    }

    /// Rereads the tree and git changes now, e.g. after a save.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        // A save can ask for a refresh while nothing is selected.
        if self.worktree == idle() {
            return;
        }
        let path = self.worktree.clone();
        let task = cx.background_spawn(async move { snapshot(&path) });
        self._load = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| this.apply(result, cx)).ok();
        });
    }

    fn apply(&mut self, result: Result<Snapshot, String>, cx: &mut Context<Self>) {
        match result {
            Ok(s) => {
                *self.skip.lock().unwrap() =
                    s.skip.iter().map(|d| self.worktree.path.join(d)).collect();
                let loaded = matches!(self.state, Load::Loaded);
                if loaded
                    && s.files == self.files
                    && s.changes == self.changes
                    && s.branch == self.branch
                {
                    return;
                }
                if !loaded || s.files != self.files {
                    // Rebuilding drops the selection and folds every folder; put both back.
                    let items = tree_items(&s.files, &self.expanded);
                    self.tree.update(cx, |tree, cx| {
                        let selected = tree.selected_item().map(|item| item.id.clone());
                        tree.set_items(items, cx);
                        if let Some(id) = selected {
                            let ix = tree.index_of(&id);
                            tree.set_selected_index(ix, cx);
                        }
                    });
                    self.files = s.files;
                }
                self.letters = Rc::new(
                    s.changes
                        .iter()
                        .map(|c| (c.path.clone(), c.status))
                        .collect(),
                );
                self.branch = s.branch;
                self.changes = s.changes;
                self.state = Load::Loaded;
                if let Some(file) = self.revealed.take() {
                    self.reveal(&file, cx);
                }
            }
            Err(e) => self.state = Load::Failed(e),
        }
        cx.notify();
    }
}

/// No worktree: what the panel holds while nothing is selected.
fn idle() -> Location {
    Location {
        host: Host::Local,
        path: PathBuf::new(),
    }
}

fn status_color(status: char, cx: &App) -> Hsla {
    let theme = cx.theme();
    match status {
        'A' | '?' => theme.success,
        'D' | 'U' => theme.danger,
        _ => theme.warning,
    }
}

fn snapshot(location: &Location) -> Result<Snapshot, String> {
    let git = |args: &[&str]| worktree::run(location, args).map_err(|e| e.to_string());
    let status = git(&[
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "-z",
        "-b",
        "--untracked-files=all",
    ])?;
    let (branch, changes) = parse_status(&status);
    let listed = git(&[
        "--no-optional-locks",
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
    ])?;
    // Nested repos are listed as `dir/`; skip them.
    let mut files: Vec<String> = listed
        .split('\0')
        .filter(|p| !p.is_empty() && !p.ends_with('/'))
        .map(str::to_owned)
        .collect();
    files.sort();
    files.dedup();
    // Directories whose churn (a build in `target/`, a nested repo) the watcher drops.
    let mut skip: Vec<String> = listed
        .split('\0')
        .filter(|p| p.ends_with('/'))
        .map(str::to_owned)
        .collect();
    if location.host == Host::Local {
        let ignored = git(&[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ])?;
        skip.extend(
            ignored
                .split('\0')
                .filter(|p| !p.is_empty())
                .map(str::to_owned),
        );
    }
    Ok(Snapshot {
        branch,
        files,
        changes,
        skip,
    })
}

fn parse_branch(line: &str) -> Option<String> {
    if line.starts_with("HEAD (no branch)") {
        return None;
    }
    let line = line
        .strip_prefix("No commits yet on ")
        .or_else(|| line.strip_prefix("Initial commit on "))
        .unwrap_or(line);
    line.split("...")
        .next()?
        .split(' ')
        .next()
        .map(str::to_owned)
}

/// Parses `git status --porcelain=v1 -z -b`.
fn parse_status(out: &str) -> (Option<String>, Vec<Change>) {
    let mut branch = None;
    let mut changes = Vec::new();
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    while let Some(f) = fields.next() {
        if let Some(b) = f.strip_prefix("## ") {
            branch = parse_branch(b);
            continue;
        }
        let (Some(xy), Some(path)) = (f.get(..2), f.get(3..)) else {
            continue;
        };
        let (x, y) = (xy.as_bytes()[0] as char, xy.as_bytes()[1] as char);
        let status = if xy == "??" {
            '?'
        } else if xy.contains('U') || matches!(xy, "AA" | "DD") {
            'U'
        } else if y != ' ' {
            y
        } else {
            x
        };
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            fields.next(); // the original path of a rename or copy
        }
        changes.push(Change {
            status,
            path: path.to_owned(),
        });
    }
    (branch, changes)
}

#[derive(Default)]
struct Dir {
    dirs: BTreeMap<String, Dir>,
    files: Vec<String>,
}

/// Folders first, then files; ids are repo-relative paths.
fn tree_items(files: &[String], expanded: &HashSet<SharedString>) -> Vec<TreeItem> {
    fn items(dir: &Dir, prefix: &str, expanded: &HashSet<SharedString>) -> Vec<TreeItem> {
        let dirs = dir.dirs.iter().map(|(name, d)| {
            let id = format!("{prefix}{name}");
            TreeItem::new(id.clone(), name.clone())
                .expanded(expanded.contains(id.as_str()))
                .children(items(d, &format!("{id}/"), expanded))
        });
        let files = dir
            .files
            .iter()
            .map(|f| TreeItem::new(f.clone(), f.rsplit('/').next().unwrap_or(f).to_owned()));
        dirs.chain(files).collect()
    }

    let mut root = Dir::default();
    for file in files {
        let mut dir = &mut root;
        let mut parts: Vec<&str> = file.split('/').collect();
        parts.pop();
        for part in parts {
            dir = dir.dirs.entry(part.to_owned()).or_default();
        }
        dir.files.push(file.clone());
    }
    items(&root, "", expanded)
}

impl Render for FilesPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let mono = theme.mono_font_family.clone();
        let hover = theme.list_hover;

        let name = self.branch.clone().unwrap_or_else(|| {
            self.worktree
                .path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
        });

        let body = match &self.state {
            Load::Loading => div()
                .px_2()
                .text_xs()
                .text_color(muted)
                .child("Loading…")
                .into_any_element(),
            Load::Failed(e) => div()
                .px_2()
                .text_xs()
                .text_color(theme.danger)
                .child(e.clone())
                .into_any_element(),
            Load::Loaded => {
                let letters = self.letters.clone();
                let mono = mono.clone();
                let panel = cx.weak_entity();
                tree(&self.tree, move |_, entry, _, _, cx| {
                    let theme = cx.theme();
                    let item = entry.item();
                    let letter = letters.get(&*item.id).copied();
                    let (panel, id) = (panel.clone(), item.id.clone());
                    let icon = if !entry.is_folder() {
                        IconName::File
                    } else if entry.is_expanded() {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    };
                    ListItem::new(ElementId::from(item.id.clone()))
                        .h(rems(1.625))
                        .py_0()
                        .pl(rems(0.5 + 0.875 * entry.depth() as f32))
                        .pr_2()
                        .rounded_sm()
                        .text_size(rems(0.8125))
                        .text_color(theme.sidebar_foreground)
                        .when(!entry.is_folder(), |row| {
                            row.on_click(move |_, _, cx| {
                                panel.update(cx, |panel, cx| panel.open(&id, cx)).ok();
                            })
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .gap_1p5()
                                .child(Icon::new(icon).size_4().text_color(theme.muted_foreground))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .child(item.label.clone()),
                                )
                                .when_some(letter, |row, c| {
                                    row.child(
                                        div()
                                            .text_xs()
                                            .font_family(mono.clone())
                                            .text_color(status_color(c, cx))
                                            .child(c.to_string()),
                                    )
                                }),
                        )
                })
                .into_any_element()
            }
        };
        let body = div()
            .size_full()
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| {
                let tree = this.tree.read(cx);
                if let Some(entry) = tree.selected_entry().filter(|e| !e.is_folder()) {
                    let id = entry.item().id.clone();
                    this.open(&id, cx);
                }
            }))
            .child(body);

        let rows = self.changes.iter().map(|c| {
            let path = c.path.clone();
            h_flex()
                .id(ElementId::from(format!("change:{}", c.path)))
                .role(Role::Button)
                .aria_label(c.path.clone())
                .h(rems(1.625))
                .px_2()
                .gap_1p5()
                .flex_shrink_0()
                .rounded_sm()
                // A deleted file has nothing to open.
                .when(c.status != 'D', |row| {
                    let enter = path.clone();
                    row.focusable()
                        .tab_stop(true)
                        .key_context("FileChange")
                        .hover(move |s| s.bg(hover))
                        .focus_visible(move |s| s.bg(hover))
                        .on_action(
                            cx.listener(move |this, _: &OpenSelected, _, cx| this.open(&enter, cx)),
                        )
                        // Enter opens through the action; a keyboard click fires on key up and
                        // the key then lands in the opened file.
                        .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                            if !event.is_keyboard() {
                                this.open(&path, cx)
                            }
                        }))
                })
                .text_size(rems(0.8125))
                .child(
                    div()
                        .text_xs()
                        .font_family(mono.clone())
                        .text_color(status_color(c.status, cx))
                        .child(c.status.to_string()),
                )
                .child(div().flex_1().min_w_0().truncate().child(c.path.clone()))
        });

        v_flex()
            .w_72()
            .h_full()
            .flex_shrink_0()
            .p_2()
            .gap_px()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_l_1()
            .border_color(theme.sidebar_border)
            .child(
                div()
                    .h_8()
                    .px_2()
                    .flex()
                    .items_center()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(format!("Files · {name}")),
                    )
                    .child(Icon::new(IconName::Ellipsis).size_4()),
            )
            .child(v_flex().flex_1().min_h_0().child(body))
            .child(
                v_flex()
                    .flex_shrink_0()
                    .pt_2()
                    .gap_px()
                    .border_t_1()
                    .border_color(theme.sidebar_border)
                    .child(
                        h_flex()
                            .id("changes-toggle")
                            .role(Role::Button)
                            .aria_label("Changes")
                            .h_8()
                            .px_2()
                            .gap_1p5()
                            .focusable()
                            .tab_stop(true)
                            .focus_visible(move |s| s.bg(hover))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(muted)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.changes_open ^= true;
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if self.changes_open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size_3p5(),
                            )
                            .child(div().flex_1().child("Changes"))
                            .child(self.changes.len().to_string()),
                    )
                    .when(self.changes_open, |s| {
                        s.child(
                            v_flex()
                                .id("changes")
                                .max_h(rems(12.))
                                .overflow_y_scroll()
                                .children(rows),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{parse_branch, parse_status, relevant};

    #[test]
    fn drops_git_and_ignored_noise_only() {
        let root = Path::new("/w/app");
        let ignored = [PathBuf::from("/w/app/target")];
        let keep = |p: &str| relevant(Path::new(p), root, &ignored);
        assert!(keep("/w/app/src/main.rs"));
        assert!(keep("/w/app/.gitignore"));
        assert!(keep("/w/app/.git/index"));
        assert!(keep("/w/app/.git/HEAD"));
        assert!(keep("/w/app/.git/refs/heads/feat/x"));
        assert!(keep("/main/.git/worktrees/w/index"));
        assert!(!keep("/w/app/.git"));
        assert!(!keep("/w/app/.git/objects/ab/cdef"));
        assert!(!keep("/w/app/.git/logs/HEAD"));
        assert!(!keep("/w/app/.git/index.lock"));
        assert!(!keep("/w/app/.git/FETCH_HEAD"));
        assert!(!keep("/w/app/target/debug/quay"));
        assert!(keep("/w/app/targets/a"));
    }

    #[test]
    fn parses_status_branch_and_changes() {
        let out = "## main...origin/main [ahead 1]\0 M src/a.rs\0A  b.rs\0R  new.rs\0old.rs\0?? c.rs\0 D d.rs\0";
        let (branch, changes) = parse_status(out);
        assert_eq!(branch.as_deref(), Some("main"));
        let got: Vec<_> = changes
            .iter()
            .map(|c| (c.status, c.path.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ('M', "src/a.rs"),
                ('A', "b.rs"),
                ('R', "new.rs"),
                ('?', "c.rs"),
                ('D', "d.rs")
            ]
        );
        assert_eq!(
            parse_branch("No commits yet on main").as_deref(),
            Some("main")
        );
        assert_eq!(parse_branch("HEAD (no branch)"), None);
    }
}
