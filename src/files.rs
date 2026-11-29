use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::tree::{TreeEvent, TreeState, tree};
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::path_drop::{DragLabel, DraggedPath};
use crate::project::{Host, Location};
use crate::theme;

actions!(files, [OpenSelected, ShowMenu]);

pub fn init(cx: &mut App) {
    // The tree's own Enter only toggles folders; this opens the selected file.
    cx.bind_keys([
        KeyBinding::new("enter", OpenSelected, Some("Tree")),
        KeyBinding::new("enter", OpenSelected, Some("FileChange")),
        KeyBinding::new("menu", ShowMenu, Some("Tree")),
        KeyBinding::new("shift-f10", ShowMenu, Some("Tree")),
    ]);
}

/// Asks the workspace to open a file of the current worktree, by absolute path.
pub struct OpenFile(pub Location);

pub enum FileOp {
    Rename,
    Duplicate,
    Delete,
    Download,
}

pub struct FileRequest {
    pub op: FileOp,
    pub path: PathBuf,
    pub is_dir: bool,
}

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
    menu: Option<menu::OpenMenu>,
    window: AnyWindowHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<FileRequest> for FilesPanel {}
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
            menu: None,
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
        IconName::FileCode => gpui_kit::rgb(theme::ICON_CODE).into(),
        IconName::FileImage => gpui_kit::rgb(theme::ICON_IMAGE).into(),
        IconName::FileSpreadsheet => gpui_kit::rgb(theme::ICON_SHEET).into(),
        _ => cx.theme().muted_foreground,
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
                let menu_panel = panel.clone();
                let worktree = self.worktree.clone();
                let row_worktree = worktree.clone();
                tree(&self.tree, move |_, entry, _, _, cx| {
                    let theme = cx.theme();
                    let item = entry.item();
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
                    ListItem::new(ElementId::from(item.id.clone()))
                        .h(rems(1.625))
                        .py_0()
                        .pl(rems(0.5 + 0.875 * entry.depth() as f32))
                        .pr_2()
                        .rounded_sm()
                        .text_size(rems(0.8125))
                        .text_color(theme.sidebar_foreground)
                        .on_drag(DraggedPath(dragged), {
                            let (label, folder) = (item.label.clone(), entry.is_folder());
                            move |_, _, _, cx| cx.new(|_| DragLabel(label.clone(), folder))
                        })
                        .when(!entry.is_folder(), |row| {
                            row.on_click(move |_, _, cx| {
                                panel.update(cx, |panel, cx| panel.open(&id, cx)).ok();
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
                                .child(Icon::new(icon).size_4().text_color(icon_color(icon, cx)))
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
            .children(self.menu.as_ref().map(menu::OpenMenu::element))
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

pub mod download;
mod git;
mod menu;
pub mod ops;
mod watch;
use git::{snapshot, tree_items};
use watch::{Inbox, pending, poke, start_watching};

#[cfg(test)]
mod tests;
