use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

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

/// Sent every poll while the window is active, whichever worktree is selected: open files
/// check themselves against the disk.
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
}

enum Load {
    Loading,
    Loaded,
    Failed(String),
}

/// How often the panel rereads git while the window is active.
const POLL: Duration = Duration::from_secs(2);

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
    // Replacing the task cancels the previous load, so a stale result never lands.
    _load: Task<()>,
    _poll: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OpenFile> for FilesPanel {}
impl EventEmitter<Tick> for FilesPanel {}

impl FilesPanel {
    pub fn new(worktree: Location, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let tree = cx.new(|cx| TreeState::new(cx));
        let expanded = cx.subscribe(&tree, |this, _, event: &TreeEvent, _| match event {
            TreeEvent::Expanded(id) => {
                this.expanded.insert(id.clone());
            }
            TreeEvent::Collapsed(id) => {
                this.expanded.remove(id);
            }
        });
        // ponytail: polls git; a file watcher would react faster and idle cheaper.
        let poll = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                // ponytail: remote worktrees load once per selection; ssh every 2 s is too costly.
                let Ok(path) = this.update_in(cx, |this, window, cx| {
                    let active = window.is_window_active();
                    if active {
                        cx.emit(Tick);
                    }
                    let local = this.worktree.host == Host::Local;
                    (local && active).then(|| this.worktree.clone())
                }) else {
                    break;
                };
                let Some(path) = path else { continue };
                let read = path.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { snapshot(&read) })
                    .await;
                let applied = this.update(cx, |this, cx| {
                    if this.worktree == path {
                        this.apply(result, cx);
                    }
                });
                if applied.is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            worktree,
            tree,
            state: Load::Loading,
            branch: None,
            files: Vec::new(),
            changes: Vec::new(),
            letters: Rc::default(),
            expanded: HashSet::new(),
            changes_open: true,
            _load: Task::ready(()),
            _poll: poll,
            _subscriptions: vec![expanded],
        };
        this.load(cx);
        this
    }

    pub fn set_worktree(&mut self, path: Location, cx: &mut Context<Self>) {
        if path == self.worktree {
            return;
        }
        self.worktree = path;
        self.expanded.clear();
        self.apply(
            Ok(Snapshot {
                branch: None,
                files: Vec::new(),
                changes: Vec::new(),
            }),
            cx,
        );
        self.state = Load::Loading;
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
            }
            Err(e) => self.state = Load::Failed(e),
        }
        cx.notify();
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
    Ok(Snapshot {
        branch,
        files,
        changes,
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
    use super::{parse_branch, parse_status};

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
