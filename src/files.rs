use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::{Either, select};
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState, TextareaState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::tree::{TreeEvent, TreeState, tree};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::path_drop::{DragLabel, DraggedPath};
use crate::project::{Host, Location};
use crate::theme;

actions!(
    files,
    [
        OpenSelected,
        ShowMenu,
        SearchUp,
        SearchDown,
        SelectPrev,
        SelectNext,
        ToggleStage,
        DiscardSelected,
        SwitchTab
    ]
);

pub fn init(cx: &mut App) {
    // The tree's own Enter only toggles folders; this opens the selected file.
    cx.bind_keys([
        KeyBinding::new("enter", OpenSelected, Some("Tree")),
        KeyBinding::new("enter", OpenSelected, Some("SourceControl")),
        KeyBinding::new("space", ToggleStage, Some("SourceControl")),
        KeyBinding::new("delete", DiscardSelected, Some("SourceControl")),
        KeyBinding::new("up", SelectPrev, Some("SourceControl")),
        KeyBinding::new("down", SelectNext, Some("SourceControl")),
        KeyBinding::new("menu", ShowMenu, Some("SourceControl")),
        KeyBinding::new("shift-f10", ShowMenu, Some("SourceControl")),
        KeyBinding::new("left", SwitchTab, Some("PanelSwitcher")),
        KeyBinding::new("right", SwitchTab, Some("PanelSwitcher")),
        KeyBinding::new("menu", ShowMenu, Some("Tree")),
        KeyBinding::new("shift-f10", ShowMenu, Some("Tree")),
        // A single-line input swallows the arrows; these move through the results instead.
        KeyBinding::new("up", SearchUp, Some("FileSearch > Input")),
        KeyBinding::new("down", SearchDown, Some("FileSearch > Input")),
    ]);
}

/// Asks the workspace to open a file of the current worktree, by absolute path: in the preview
/// tab, or kept open when `keep`.
pub struct OpenFile {
    pub file: Location,
    pub keep: bool,
}

pub struct OpenDiff {
    pub path: String,
    pub staged: bool,
}

pub enum FileOp {
    Rename,
    Duplicate,
    Delete,
    Download,
    Discard,
}

pub struct FileRequest {
    pub op: FileOp,
    pub path: PathBuf,
    pub is_dir: bool,
}

/// Sent after each batch of filesystem events (or fallback poll), and when the window is
/// activated, whichever worktree is selected: open files check themselves against the disk.
pub struct Tick;

/// What a file's change looks like, weakest first: a folder shows the strongest below it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Untracked,
    Added,
    Renamed,
    /// A modification in the index only.
    Staged,
    Modified,
    Deleted,
    Conflict,
}

#[derive(Clone, Debug, PartialEq)]
struct Change {
    /// M modified, A added, D deleted, R renamed, ? untracked, U unmerged.
    status: char,
    kind: Kind,
    path: String,
    index: char,
    worktree: char,
    from: Option<String>,
    stat: [Option<(u32, u32)>; 2],
}

impl Change {
    fn staged(&self) -> bool {
        !matches!(self.index, ' ' | '?') && self.kind != Kind::Conflict
    }

    fn unstaged(&self) -> bool {
        self.worktree != ' ' || self.kind == Kind::Conflict
    }

    fn side(&self, staged: bool) -> (char, Kind) {
        match self.kind {
            Kind::Untracked | Kind::Conflict => (self.status, self.kind),
            _ if staged => git::side(self.index, true).unwrap_or((self.status, self.kind)),
            _ => git::side(self.worktree, false).unwrap_or((self.status, self.kind)),
        }
    }
}

struct Snapshot {
    /// False for a folder that isn't a checkout: no branch, no changes.
    git: bool,
    branch: Option<String>,
    detached: Option<String>,
    files: Vec<String>,
    ignored_files: Vec<String>,
    ignored_dirs: Vec<String>,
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

/// How often the panel rereads git while the window is active, when watching failed.
const FALLBACK_POLL: Duration = Duration::from_secs(30);

/// The same for a remote worktree, which can't be watched.
const REMOTE_POLL: Duration = Duration::from_secs(5);

pub struct FilesPanel {
    worktree: Location,
    tree: Entity<TreeState>,
    state: Load,
    git: bool,
    branch: Option<String>,
    detached: Option<String>,
    files: Vec<String>,
    ignored_files: Vec<String>,
    ignored_dirs: Vec<String>,
    ignored_children: HashMap<String, DirEntries>,
    dimmed: Rc<HashSet<String>>,
    show_ignored: bool,
    changes: Vec<Change>,
    letters: Rc<HashMap<String, char>>,
    /// Tree id (file or folder) to the change shown on it.
    marks: Rc<HashMap<String, Kind>>,
    /// Open folders, kept across reloads since a reload rebuilds the tree.
    expanded: HashSet<SharedString>,
    changes_open: bool,
    staged_open: bool,
    source_control: bool,
    selected: Option<(bool, String)>,
    /// The change row under the pointer, whose actions render picks: GPUI lays out and prepaints
    /// without hover styles, so toggling `display` on hover panics ("must call prepaint before paint").
    hovered: Option<(bool, String)>,
    /// Where the selection was, so it stays put when its row moves to the other group.
    last_row: usize,
    selected_bounds: source_control::RowBounds,
    list_focus: FocusHandle,
    switcher_focus: FocusHandle,
    message: Entity<TextareaState>,
    committing: bool,
    commit_error: Option<String>,
    pr: Option<(u64, String)>,
    pr_for: Option<(Location, String)>,
    _pr: Task<()>,
    /// A file revealed before the tree loaded, selected once it has.
    revealed: Option<Location>,
    // Replacing the task cancels the previous load, so a stale result never lands.
    _load: Task<()>,
    dir_loads: HashMap<String, Task<()>>,
    /// Shared with the watcher's event handler, see [`start_watching`].
    skip: Arc<Mutex<Vec<PathBuf>>>,
    // Replacing the task drops its watcher.
    _watch: Task<()>,
    /// Why the disk isn't fully watched, as shown; the panel also polls.
    watch_error: Option<String>,
    menu: Option<menu::OpenMenu>,
    search: Entity<InputState>,
    hits: Vec<search::Hit>,
    hit: usize,
    hits_scroll: ScrollHandle,
    window: AnyWindowHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<FileRequest> for FilesPanel {}
impl EventEmitter<OpenFile> for FilesPanel {}
impl EventEmitter<OpenDiff> for FilesPanel {}
impl EventEmitter<Tick> for FilesPanel {}

impl FilesPanel {
    /// Idle, watching nothing, until [`set_worktree`](Self::set_worktree) points it at one.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        let expanded = cx.subscribe(&tree, |this, _, event: &TreeEvent, cx| match event {
            TreeEvent::Expanded(id) => {
                this.expanded.insert(id.clone());
                if this.show_ignored
                    && this.dimmed.contains(id.as_str())
                    && !this.ignored_children.contains_key(id.as_str())
                {
                    this.load_ignored_dir(id.clone(), cx);
                }
            }
            TreeEvent::Collapsed(id) => {
                this.expanded.remove(id);
            }
        });
        let activated = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                cx.emit(Tick);
                // An agent may have opened a PR meanwhile.
                this.pr_for = None;
                this.lookup_pr(cx);
                if this.polling() {
                    this.load(cx);
                } else {
                    this.reread_ignored(cx);
                }
            }
        });
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search files")
                .clean_on_escape()
        });
        let searched = cx.subscribe(&search, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => this.update_hits(true, cx),
            InputEvent::PressEnter { .. } => {
                if let Some(hit) = this.hits.get(this.hit) {
                    this.open(&hit.path.clone(), false, cx);
                }
            }
            _ => {}
        });
        let message = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Commit message")
                .auto_grow(3, 8)
        });
        let typed = cx.subscribe_in(
            &message,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter {
                    secondary: true, ..
                } => this.commit(window, cx),
                InputEvent::Change => {
                    this.commit_error = None;
                    cx.notify();
                }
                _ => {}
            },
        );
        Self {
            worktree: idle(),
            tree,
            state: Load::Loading,
            git: true,
            branch: None,
            detached: None,
            files: Vec::new(),
            ignored_files: Vec::new(),
            ignored_dirs: Vec::new(),
            ignored_children: HashMap::new(),
            dimmed: Rc::default(),
            show_ignored: false,
            changes: Vec::new(),
            letters: Rc::default(),
            marks: Rc::default(),
            expanded: HashSet::new(),
            changes_open: true,
            staged_open: true,
            source_control: false,
            selected: None,
            hovered: None,
            last_row: 0,
            selected_bounds: Rc::default(),
            list_focus: cx.focus_handle().tab_stop(true),
            switcher_focus: cx.focus_handle().tab_stop(true),
            message,
            committing: false,
            commit_error: None,
            pr: None,
            pr_for: None,
            _pr: Task::ready(()),
            revealed: None,
            _load: Task::ready(()),
            dir_loads: HashMap::new(),
            skip: Arc::default(),
            _watch: Task::ready(()),
            watch_error: None,
            menu: None,
            search,
            hits: Vec::new(),
            hit: 0,
            hits_scroll: ScrollHandle::new(),
            window: window.window_handle(),
            _subscriptions: vec![expanded, activated, searched, typed],
        }
    }

    /// Rereads git when the local worktree changes on disk. Where it can't watch (remote, the
    /// system refused, or a watch limit left some folders out) it also polls while the window is
    /// active, and the panel says so when watching fell short. Each poll also retries watching
    /// what was left out, and the warning goes once the whole tree is watched.
    fn watch(&mut self, cx: &mut Context<Self>) {
        let (location, window) = (self.worktree.clone(), self.window);
        let skip = Arc::new(Mutex::new(Vec::new()));
        self.skip = skip.clone();
        self.watch_error = None;
        self._watch = cx.spawn(async move |this, cx| {
            let local = location.host == Host::Local;
            let mut inbox = Arc::new(Mutex::new(Inbox::default()));
            let mut watcher = None;
            // Some folders went unwatched, so they're polled like a missing watcher.
            let mut partial = false;
            let mut retried = Instant::now();
            let mut shown = None;
            let warn = |this: &WeakEntity<Self>,
                        cx: &mut AsyncApp,
                        shown: &mut Option<String>,
                        note: Option<String>| {
                if *shown != note {
                    shown.clone_from(&note);
                    this.update(cx, |this, cx| {
                        this.watch_error = note;
                        cx.notify();
                    })
                    .ok();
                }
            };
            let later = |note: String| {
                format!("{note}. Changes in them show when Quay regains focus, and every 30 s while it's active.")
            };
            let cant = |e: String| {
                format!("Can't watch for changes ({e}). They show on focus, then every 30 s.")
            };
            loop {
                if local && watcher.is_none() {
                    let started = cx
                        .background_executor()
                        .spawn({
                            let (path, inbox, skip) =
                                (location.path.clone(), inbox.clone(), skip.clone());
                            async move { start_watching(&path, inbox, skip) }
                        })
                        .await;
                    match started {
                        Ok((w, note)) => {
                            watcher = Some(w);
                            partial = note.is_some();
                            retried = Instant::now();
                            warn(&this, cx, &mut shown, note.map(later));
                            // Changes may have landed between the last load and the watch starting.
                            poke(&inbox);
                        }
                        Err(e) => warn(&this, cx, &mut shown, Some(cant(e))),
                    }
                }
                if let Some(live) = watcher.clone() {
                    if partial {
                        // ponytail: each event restarts the timer, so steady events delay the
                        // poll; each of them rereads the whole tree anyway.
                        let events = pin!(pending(&inbox));
                        let tick = pin!(cx.background_executor().timer(FALLBACK_POLL));
                        if let Either::Right(_) = select(events, tick).await {
                            match window.update(cx, |_, window, _| window.is_window_active()) {
                                Ok(true) => poke(&inbox),
                                Ok(false) => continue,
                                Err(_) => break,
                            }
                        }
                    }
                    pending(&inbox).await;
                    cx.background_executor().timer(DEBOUNCE).await;
                    // Events within the debounce are covered by this refresh.
                    inbox.lock().unwrap().pending = false;
                    // Not only on the tick: steady events would keep it from ever firing.
                    let retry = partial && retried.elapsed() >= FALLBACK_POLL;
                    if retry {
                        retried = Instant::now();
                    }
                    let rewatched = cx
                        .background_executor()
                        .spawn({
                            let (root, inbox, skip) =
                                (location.path.clone(), inbox.clone(), skip.clone());
                            async move { rewatch(&live, &root, &inbox, &skip, retry) }
                        })
                        .await;
                    match rewatched {
                        Err(Unwatched::Root(e)) => {
                            // Dropping the watcher frees the rest; it's started again like one
                            // that failed, and a fresh inbox keeps its last events from the next.
                            watcher = None;
                            partial = false;
                            inbox = Arc::default();
                            warn(&this, cx, &mut shown, Some(cant(e)));
                        }
                        Err(Unwatched::Limit(note)) => {
                            if !partial {
                                partial = true;
                                retried = Instant::now();
                            }
                            warn(&this, cx, &mut shown, Some(later(note)));
                        }
                        Ok(true) => {
                            partial = false;
                            warn(&this, cx, &mut shown, None);
                        }
                        Ok(false) => {}
                    }
                } else {
                    let every = if local { FALLBACK_POLL } else { REMOTE_POLL };
                    // Until a tick while active, so a failed start isn't retried in the background.
                    loop {
                        cx.background_executor().timer(every).await;
                        match window.update(cx, |_, window, _| window.is_window_active()) {
                            Ok(true) => break,
                            Ok(false) => {}
                            Err(_) => return,
                        }
                    }
                }
                let Ok((read, show_ignored)) = this.update(cx, |this, cx| {
                    cx.emit(Tick);
                    (location.clone(), this.show_ignored)
                }) else {
                    break;
                };
                // Awaited, so a slow git can't pile up; events meanwhile wait for the next round.
                let result = cx
                    .background_executor()
                    .spawn({
                        let read = read.clone();
                        async move { snapshot(&read, show_ignored) }
                    })
                    .await;
                let applied = this.update(cx, |this, cx| {
                    if this.worktree == read && this.show_ignored == show_ignored {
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

    /// Without a live watcher the tree only changes when something rereads it.
    fn polling(&self) -> bool {
        self.watch_error.is_some() || self.worktree.host != Host::Local
    }

    /// Shows `worktree`, or goes idle with `None`.
    pub fn set_worktree(&mut self, worktree: Option<Location>, cx: &mut Context<Self>) {
        let worktree = worktree.unwrap_or_else(idle);
        if worktree == self.worktree {
            return;
        }
        self.worktree = worktree;
        self.expanded.clear();
        self.ignored_children.clear();
        self.dir_loads.clear();
        self.revealed = None;
        self.watch_error = None;
        self.selected = None;
        self.commit_error = None;
        self.apply(
            Ok(Snapshot {
                git: true,
                branch: None,
                detached: None,
                files: Vec::new(),
                ignored_files: Vec::new(),
                ignored_dirs: Vec::new(),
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

    fn open(&self, relative: &str, keep: bool, cx: &mut Context<Self>) {
        cx.emit(OpenFile {
            file: Location {
                host: self.worktree.host.clone(),
                path: self.worktree.path.join(relative),
            },
            keep,
        });
    }

    /// Rereads the tree and git changes now, e.g. after a save.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.show_ignored {
            let reload: Vec<SharedString> = self
                .expanded
                .iter()
                .filter(|id| self.ignored_children.contains_key(id.as_str()))
                .cloned()
                .collect();
            self.ignored_children.clear();
            self.dir_loads.clear();
            for id in reload {
                self.load_ignored_dir(id, cx);
            }
        }
        self.load(cx);
    }

    fn toggle_ignored(&mut self, cx: &mut Context<Self>) {
        self.show_ignored = !self.show_ignored;
        if !self.show_ignored {
            self.ignored_files.clear();
            self.ignored_dirs.clear();
            self.ignored_children.clear();
            self.dir_loads.clear();
            self.expanded
                .retain(|id| !self.dimmed.contains(id.as_str()));
            self.rebuild_tree(cx);
            cx.notify();
        }
        self.load(cx);
    }

    fn load_ignored_dir(&mut self, id: SharedString, cx: &mut Context<Self>) {
        if self.worktree == idle() || self.dir_loads.contains_key(id.as_str()) {
            return;
        }
        let worktree = self.worktree.clone();
        let rel = id.to_string();
        let key = rel.clone();
        let map_key = rel.clone();
        let task = cx.background_spawn(async move { list_dir(&worktree, &rel) });
        let worktree = self.worktree.clone();
        let handle = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.dir_loads.remove(&key);
                if this.worktree != worktree || !this.show_ignored {
                    return;
                }
                match result {
                    Ok(entries) if this.ignored_children.get(&key) == Some(&entries) => return,
                    Ok(entries) => {
                        this.ignored_children.insert(key, entries);
                    }
                    Err(_) => {
                        this.ignored_children.remove(&key);
                        this.expanded.remove(&id);
                    }
                }
                this.rebuild_tree(cx);
                cx.notify();
            })
            .ok();
        });
        self.dir_loads.insert(map_key, handle);
    }

    /// Rereads the ignored folders opened so far, in place: they have no watch.
    fn reread_ignored(&mut self, cx: &mut Context<Self>) {
        if self.worktree.host != Host::Local {
            return;
        }
        // ponytail: every folder opened so far, each round, and one tree rebuild per changed one;
        // only expanded ones, batched, if many open folders make rounds slow.
        let ids: Vec<SharedString> = self
            .ignored_children
            .keys()
            .cloned()
            .map(Into::into)
            .collect();
        for id in ids {
            self.load_ignored_dir(id, cx);
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        // A save can ask for a refresh while nothing is selected.
        if self.worktree == idle() {
            return;
        }
        let path = self.worktree.clone();
        let show_ignored = self.show_ignored;
        let task = cx.background_spawn(async move { snapshot(&path, show_ignored) });
        self._load = cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.show_ignored == show_ignored {
                    this.apply(result, cx);
                }
            })
            .ok();
        });
    }

    fn update_hits(&mut self, reset: bool, cx: &mut Context<Self>) {
        self.hits = search::search(&self.files, &self.search.read(cx).value());
        self.hit = if reset {
            0
        } else {
            self.hit.min(self.hits.len().saturating_sub(1))
        };
        self.hits_scroll.scroll_to_item(self.hit);
        cx.notify();
    }

    fn move_hit(&mut self, down: bool, cx: &mut Context<Self>) {
        if self.hits.is_empty() {
            return;
        }
        self.hit = if down {
            (self.hit + 1).min(self.hits.len() - 1)
        } else {
            self.hit.saturating_sub(1)
        };
        self.hits_scroll.scroll_to_item(self.hit);
        cx.notify();
    }

    fn rebuild_tree(&mut self, cx: &mut Context<Self>) {
        let (items, dimmed) = tree_items(
            &self.files,
            &self.ignored_files,
            &self.ignored_dirs,
            &self.ignored_children,
            &self.expanded,
        );
        self.dimmed = Rc::new(dimmed);
        // Rebuilding drops the selection and folds every folder; put both back.
        self.tree.update(cx, |tree, cx| {
            let selected = tree.selected_item().map(|item| item.id.clone());
            tree.set_items(items, cx);
            if let Some(id) = selected {
                let ix = tree.index_of(&id);
                tree.set_selected_index(ix, cx);
            }
        });
    }

    fn apply(&mut self, result: Result<Snapshot, String>, cx: &mut Context<Self>) {
        match result {
            Ok(s) => {
                // Even when git's lists didn't change: they say nothing about inside ignored dirs.
                self.reread_ignored(cx);
                // A plain folder's list comes from the watcher, which finds its nested repos.
                if s.git {
                    *self.skip.lock().unwrap() =
                        s.skip.iter().map(|d| self.worktree.path.join(d)).collect();
                }
                let loaded = matches!(self.state, Load::Loaded);
                if loaded
                    && s.files == self.files
                    && s.ignored_files == self.ignored_files
                    && s.ignored_dirs == self.ignored_dirs
                    && s.changes == self.changes
                    && s.branch == self.branch
                    && s.detached == self.detached
                    && s.git == self.git
                {
                    return;
                }
                if !loaded
                    || s.files != self.files
                    || s.ignored_files != self.ignored_files
                    || s.ignored_dirs != self.ignored_dirs
                {
                    self.files = s.files;
                    self.ignored_files = s.ignored_files;
                    self.ignored_dirs = s.ignored_dirs;
                    self.rebuild_tree(cx);
                    self.update_hits(false, cx);
                }
                self.marks = Rc::new(marks(&s.changes));
                self.letters = Rc::new(
                    s.changes
                        .iter()
                        .map(|c| (c.path.clone(), c.status))
                        .collect(),
                );
                self.git = s.git;
                self.source_control &= s.git;
                self.branch = s.branch;
                self.detached = s.detached;
                self.changes = s.changes;
                self.clamp_selection();
                self.lookup_pr(cx);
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

pub fn icon_for(name: &str, is_folder: bool, expanded: bool) -> IconName {
    if is_folder {
        return if expanded {
            IconName::FolderOpen
        } else {
            IconName::Folder
        };
    }
    let path = Path::new(name);
    let ext = path
        .extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase());
    match (name, ext.as_deref()) {
        ("Cargo.lock" | "package-lock.json", _) | (_, Some("lock")) => IconName::FileLock,
        (
            _,
            Some(
                "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "c" | "h" | "cpp" | "java"
                | "kt" | "swift" | "rb",
            ),
        ) => IconName::FileCode,
        (_, Some("sh" | "bash" | "zsh" | "fish")) => IconName::FileTerminal,
        (_, Some("json" | "yaml" | "yml" | "toml")) => IconName::FileBraces,
        (_, Some("md" | "txt" | "rst")) => IconName::FileText,
        (_, Some("png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "ico")) => IconName::FileImage,
        (_, Some("csv" | "tsv")) => IconName::FileSpreadsheet,
        (_, Some("zip" | "tar" | "gz")) => IconName::FileArchive,
        _ if name.starts_with('.') => IconName::FileCog,
        _ => IconName::File,
    }
}

pub fn icon_color(icon: IconName, cx: &App) -> Hsla {
    match icon {
        IconName::FileCode => gpui_kit::rgb(theme::palette().icon_code).into(),
        IconName::FileImage => gpui_kit::rgb(theme::palette().icon_image).into(),
        IconName::FileSpreadsheet => gpui_kit::rgb(theme::palette().icon_sheet).into(),
        _ => cx.theme().muted_foreground,
    }
}

/// Worktree-side changes are warm, index-side ones cool, so staged and unstaged `M` differ.
fn status_color(kind: Kind, cx: &App) -> Hsla {
    let theme = cx.theme();
    match kind {
        Kind::Untracked => theme.success,
        Kind::Added => gpui_kit::rgb(theme::palette().status_added()).into(),
        Kind::Renamed => theme.info,
        Kind::Staged => gpui_kit::rgb(theme::palette().status_staged()).into(),
        Kind::Modified => theme.warning,
        Kind::Deleted | Kind::Conflict => theme.danger,
    }
}

/// The letter (or folder dot) closing a row, in the change's colour; a conflict is bold.
fn status_mark(mark: char, kind: Kind, mono: SharedString, cx: &App) -> Div {
    div()
        .text_xs()
        .font_family(mono)
        .text_color(status_color(kind, cx))
        .when(kind == Kind::Conflict, |m| m.font_weight(FontWeight::BOLD))
        .child(mark.to_string())
}

impl FilesPanel {
    fn hits_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        if self.hits.is_empty() {
            let query = self.search.read(cx).value();
            return v_flex()
                .pt_6()
                .gap_1()
                .items_center()
                .text_xs()
                .child(format!("No files match \u{201C}{}\u{201D}", query.trim()))
                .child(div().text_color(muted).child("Esc clears the search"))
                .into_any_element();
        }
        let accent = HighlightStyle {
            color: Some(theme.link),
            ..Default::default()
        };
        let rows = self.hits.iter().enumerate().map(|(ix, hit)| {
            let icon = icon_for(hit.name(), false, false);
            let path = hit.path.clone();
            let selected = ix == self.hit;
            h_flex()
                .id(ElementId::from(SharedString::from(format!(
                    "hit:{}",
                    hit.path
                ))))
                .h(rems(1.625))
                .flex_shrink_0()
                .px_2()
                .gap_1p5()
                .rounded_sm()
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .text_xs()
                .when(selected, |row| {
                    row.bg(theme.list_active).border_color(theme.ring)
                })
                .when(!selected, |row| row.hover(|s| s.bg(theme.list_hover)))
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    this.open(&path, event.click_count() > 1, cx)
                }))
                .child(Icon::new(icon).size_4().text_color(icon_color(icon, cx)))
                .child(
                    div().flex_shrink_0().child(
                        StyledText::new(hit.name().to_owned())
                            .with_highlights([(hit.matched.clone(), accent)]),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(muted)
                        .child(hit.folder().to_owned()),
                )
        });
        // ponytail: a plain folder's listing stops at PLAIN_LIMIT, so search sees only that much.
        let partial = !self.git && self.files.len() >= git::PLAIN_LIMIT;
        v_flex()
            .id("search-results")
            .size_full()
            .gap_px()
            .overflow_y_scroll()
            .track_scroll(&self.hits_scroll)
            .children(rows)
            .when(partial, |list| {
                list.child(
                    div()
                        .px_2()
                        .pt_2()
                        .text_xs()
                        .text_color(muted)
                        .child("Search covers the files listed so far"),
                )
            })
            .into_any_element()
    }
}

impl Render for FilesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let source_control = (self.source_control && matches!(self.state, Load::Loaded))
            .then(|| self.source_control_view(window, cx));
        let switcher = self.git.then(|| self.switcher(cx));
        let searching = !self.search.read(cx).value().trim().is_empty();
        let hits = (searching && matches!(self.state, Load::Loaded)).then(|| self.hits_view(cx));
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let mono = theme.mono_font_family.clone();

        let name = self.worktree.folder_name();

        let body = match &self.state {
            _ if let Some(hits) = hits => hits,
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
                let marks = self.marks.clone();
                let dimmed = self.dimmed.clone();
                let mono = mono.clone();
                let panel = cx.weak_entity();
                let menu_panel = panel.clone();
                let worktree = self.worktree.clone();
                let row_worktree = worktree.clone();
                tree(&self.tree, move |_, entry, _, _, cx| {
                    let theme = cx.theme();
                    let item = entry.item();
                    let is_dimmed = dimmed.contains(&*item.id);
                    let is_placeholder = entry.is_disabled();
                    let letter = letters.get(&*item.id).copied();
                    let (panel, id) = (panel.clone(), item.id.clone());
                    let dragged = Location {
                        host: row_worktree.host.clone(),
                        path: row_worktree.path.join(&*id),
                    };
                    let chevron = if entry.is_expanded() {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    };
                    let icon = icon_for(&item.label, entry.is_folder(), entry.is_expanded());
                    let kind = marks
                        .get(&*item.id)
                        .copied()
                        .filter(|_| !is_dimmed && !is_placeholder);
                    let conflict = kind == Some(Kind::Conflict);
                    let text_color = if is_dimmed || is_placeholder {
                        theme.muted_foreground
                    } else {
                        kind.map_or(theme.sidebar_foreground, |k| status_color(k, cx))
                    };
                    // Files keep their letter; a folder's status is aggregated, so it gets a dot.
                    let mark = kind.zip(if entry.is_folder() {
                        Some('\u{25CF}')
                    } else {
                        letter
                    });
                    let icon_fg = if is_dimmed {
                        theme.muted_foreground
                    } else {
                        icon_color(icon, cx)
                    };
                    ListItem::new(ElementId::from(item.id.clone()))
                        .h(rems(1.625))
                        .py_0()
                        .pl(rems(0.5 + 0.875 * entry.depth() as f32))
                        .pr_2()
                        .rounded_sm()
                        .text_xs()
                        .text_color(text_color)
                        .when(!is_placeholder, |row| {
                            row.on_drag(DraggedPath(dragged), {
                                let (label, folder) = (item.label.clone(), entry.is_folder());
                                move |_, _, _, cx| cx.new(|_| DragLabel(label.clone(), folder))
                            })
                        })
                        .when(!entry.is_folder() && !is_placeholder, |row| {
                            row.on_click(move |event, _, cx| {
                                let keep = event.click_count() > 1;
                                panel.update(cx, |panel, cx| panel.open(&id, keep, cx)).ok();
                            })
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .gap_1p5()
                                .child(if entry.is_folder() {
                                    Icon::new(chevron)
                                        .size_4()
                                        .text_color(theme.muted_foreground)
                                        .into_any_element()
                                } else {
                                    div().size_4().flex_shrink_0().into_any_element()
                                })
                                .when(!is_placeholder, |row| {
                                    row.child(Icon::new(icon).size_4().text_color(icon_fg))
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .when(conflict, |name| {
                                            name.font_weight(FontWeight::SEMIBOLD)
                                        })
                                        .child(item.label.clone()),
                                )
                                .when_some(mark, |row, (kind, c)| {
                                    row.child(status_mark(c, kind, mono.clone(), cx))
                                }),
                        )
                })
                .context_menu(move |_, entry, menu, _, _| {
                    let item = entry.item();
                    menu::file_menu(
                        menu,
                        menu_panel.clone(),
                        &worktree,
                        &item.id,
                        entry.is_folder(),
                    )
                })
                .into_any_element()
            }
        };
        let body = div()
            .size_full()
            .on_action(cx.listener(Self::show_menu))
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| {
                let tree = this.tree.read(cx);
                if let Some(entry) = tree
                    .selected_entry()
                    .filter(|e| !e.is_folder() && !e.is_disabled())
                {
                    let id = entry.item().id.clone();
                    this.open(&id, false, cx);
                }
            }))
            .child(body);

        let files = v_flex()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .h_8()
                    .px_2()
                    .flex()
                    .items_center()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted)
                    .child(div().flex_1().min_w_0().truncate().child(name))
                    .children(self.watch_error.clone().map(|note| {
                        div()
                            .id("files-watch-warning")
                            .role(Role::Image)
                            .size_5()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .aria_label(note.clone())
                            .tooltip(move |window, cx| Tooltip::new(note.clone()).build(window, cx))
                            .child(
                                Icon::new(IconName::TriangleAlert)
                                    .size_3p5()
                                    .text_color(theme.warning),
                            )
                    }))
                    .child(
                        Button::new("files-options")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Ellipsis)
                            .tooltip("More actions")
                            .dropdown_menu_with_anchor(Anchor::TopRight, {
                                let panel = cx.entity().downgrade();
                                let show_ignored = self.show_ignored;
                                let label = if self.git {
                                    "Show ignored files"
                                } else {
                                    "Show hidden files"
                                };
                                move |menu, _, _| {
                                    let panel = panel.clone();
                                    menu.item(
                                        PopupMenuItem::new(label).checked(show_ignored).on_click(
                                            move |_, _, cx| {
                                                panel
                                                    .update(cx, |this, cx| this.toggle_ignored(cx))
                                                    .ok();
                                            },
                                        ),
                                    )
                                }
                            }),
                    ),
            )
            .child(
                div()
                    .key_context("FileSearch")
                    .on_action(cx.listener(|this, _: &SearchUp, _, cx| this.move_hit(false, cx)))
                    .on_action(cx.listener(|this, _: &SearchDown, _, cx| this.move_hit(true, cx)))
                    .child(
                        Input::new(&self.search)
                            .small()
                            .cleanable(true)
                            .prefix(Icon::new(IconName::Search).size_3p5().text_color(muted)),
                    ),
            )
            .child(v_flex().flex_1().min_h_0().pt_2().child(body));

        v_flex()
            .w_72()
            .h_full()
            .flex_shrink_0()
            .p_2()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_l_1()
            .border_color(theme.sidebar_border)
            .when_some(switcher, |panel, switcher| {
                panel.child(switcher).child(div().h_2().flex_shrink_0())
            })
            .map(|panel| match source_control {
                Some(view) => panel.child(view),
                None => panel.child(files),
            })
            .children(self.menu.as_ref().map(menu::OpenMenu::element))
    }
}

mod diff_view;
pub mod download;
pub use diff_view::DiffView;
mod git;
mod menu;
pub mod ops;
mod search;
mod source_control;
mod watch;
pub use git::discard;
use git::{DirEntries, list_dir, marks, snapshot, tree_items};
use watch::{Inbox, Unwatched, pending, poke, rewatch, start_watching};

#[cfg(test)]
mod tests;
