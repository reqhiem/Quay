use gpui_kit::component::Disableable as _;
use gpui_kit::component::diff::{Diff, DiffFile, DiffState};

use super::*;
use crate::workspace::HEADER_HEIGHT;

/// Parsing and laying out a bigger patch stalls the UI, like opening a big file.
const MAX_PATCH: usize = 1024 * 1024;

enum Body {
    Loading,
    Diff(Entity<DiffState>),
    Notice(SharedString),
}

/// One file's staged or unstaged changes, inline, in a center tab.
pub struct DiffView {
    worktree: Location,
    path: String,
    staged: bool,
    files: Entity<FilesPanel>,
    body: Body,
    /// The patch shown, so a reread that finds the same one keeps the scroll.
    patch: Option<String>,
    stat: (usize, usize),
    /// The file's porcelain sides when last loaded; a change there rereads the diff.
    seen: Option<(char, char)>,
    focus: FocusHandle,
    _load: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl DiffView {
    pub fn new(
        worktree: Location,
        path: String,
        staged: bool,
        files: Entity<FilesPanel>,
        cx: &mut Context<Self>,
    ) -> Self {
        let tick = cx.subscribe(&files, |this, _, _: &Tick, cx| this.load(cx));
        let changed = cx.observe(&files, |this, files, cx| {
            let panel = files.read(cx);
            if panel.worktree == this.worktree {
                let now = panel.change(&this.path).map(|c| (c.index, c.worktree));
                if now != this.seen {
                    this.load(cx);
                }
            }
        });
        let mut this = Self {
            worktree,
            path,
            staged,
            files,
            body: Body::Loading,
            patch: None,
            stat: (0, 0),
            seen: None,
            focus: cx.focus_handle(),
            _load: Task::ready(()),
            _subscriptions: vec![tick, changed],
        };
        this.load(cx);
        this
    }

    /// Whether this shows `path` (relative) of `worktree`, on the `staged` side.
    pub fn shows(&self, worktree: &Location, path: &str, staged: bool) -> bool {
        self.worktree == *worktree && self.path == path && self.staged == staged
    }

    /// The file, as an absolute path.
    pub fn file(&self) -> Location {
        Location {
            host: self.worktree.host.clone(),
            path: self.worktree.path.join(&self.path),
        }
    }

    pub fn label(&self) -> String {
        let name = self.path.rsplit('/').next().unwrap_or(&self.path);
        let side = if self.staged { "staged" } else { "changes" };
        format!("{name} ({side})")
    }

    /// Rereads the diff, while the panel shows this worktree; it knows what changed.
    fn load(&mut self, cx: &mut Context<Self>) {
        let panel = self.files.read(cx);
        if panel.worktree != self.worktree {
            return;
        }
        let change = panel.change(&self.path).cloned();
        self.seen = change.as_ref().map(|c| (c.index, c.worktree));
        let Some(change) = change else {
            return self.show(Ok(String::new()), cx);
        };
        let (worktree, staged) = (self.worktree.clone(), self.staged);
        let task = cx.background_spawn(async move { git::diff(&worktree, &change, staged) });
        self._load = cx.spawn(async move |this, cx| {
            let patch = task.await;
            this.update(cx, |this, cx| this.show(patch, cx)).ok();
        });
    }

    fn show(&mut self, patch: Result<String, String>, cx: &mut Context<Self>) {
        let patch = match patch {
            Ok(patch) if self.patch.as_ref() == Some(&patch) => return,
            Ok(patch) if patch.len() > MAX_PATCH => {
                self.patch = Some(patch);
                self.body = Body::Notice("This diff is larger than 1 MB.".into());
                return cx.notify();
            }
            Ok(patch) => patch,
            Err(e) => {
                self.patch = None;
                self.body = Body::Notice(format!("Can't show this diff: {e}").into());
                return cx.notify();
            }
        };
        self.body = match DiffFile::parse(&patch) {
            Ok(files) if files.is_empty() => {
                self.stat = (0, 0);
                Body::Notice(if self.staged {
                    "No staged changes".into()
                } else {
                    "No unstaged changes".into()
                })
            }
            Ok(files) => {
                self.stat = (files[0].additions(), files[0].deletions());
                Body::Diff(cx.new(|cx| DiffState::new(files, cx)))
            }
            Err(_) => Body::Notice("Can't show this diff.".into()),
        };
        self.patch = Some(patch);
        cx.notify();
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let change = self.files.read(cx).change(&self.path);
        let local = self.worktree.host == Host::Local;
        let deleted = change.is_some_and(|c| {
            if self.staged {
                c.index == 'D'
            } else {
                c.worktree == 'D'
            }
        });
        let discard = change
            .filter(|c| !self.staged && local && c.worktree != ' ' && c.kind != Kind::Conflict)
            .map(|c| c.kind == Kind::Untracked);
        let (files, path) = (self.files.clone(), self.path.clone());
        let stat = source_control::stat_label((self.stat.0 as u32, self.stat.1 as u32));
        h_flex()
            .h(HEADER_HEIGHT)
            .flex_shrink_0()
            .pl_3()
            .pr_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .child(div().min_w_0().truncate().child(self.path.clone()))
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(muted)
                    .child(if self.staged { "Staged" } else { "Changes" }),
            )
            .child(div().flex_shrink_0().text_color(muted).child(stat))
            .child(div().flex_1())
            .child(
                Button::new("open-file")
                    .ghost()
                    .small()
                    .label("Open file")
                    .disabled(deleted)
                    .on_click({
                        let (files, path) = (files.clone(), path.clone());
                        move |_, _, cx| files.update(cx, |panel, cx| panel.open(&path, cx))
                    }),
            )
            .children(discard.map(|untracked| {
                let (files, path) = (files.clone(), path.clone());
                Button::new("discard")
                    .ghost()
                    .small()
                    .icon(if untracked {
                        IconName::Trash
                    } else {
                        IconName::Undo
                    })
                    .label(if untracked { "Delete…" } else { "Discard…" })
                    .on_click(move |_, _, cx| {
                        files.update(cx, |panel, cx| panel.discard(&path, cx))
                    })
            }))
            .when(
                local
                    && change.is_some_and(|c| {
                        if self.staged {
                            c.staged()
                        } else {
                            c.unstaged()
                        }
                    }),
                |row| {
                    let staged = self.staged;
                    row.child(
                        Button::new("stage")
                            .outline()
                            .small()
                            .icon(if staged {
                                IconName::Minus
                            } else {
                                IconName::Plus
                            })
                            .label(if staged { "Unstage" } else { "Stage" })
                            .on_click(move |_, window, cx| {
                                files.update(cx, |panel, cx| {
                                    if staged {
                                        panel.unstage(vec![path.clone()], window, cx)
                                    } else {
                                        panel.stage(vec![path.clone()], window, cx)
                                    }
                                })
                            }),
                    )
                },
            )
    }
}

impl Focusable for DiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.body {
            Body::Diff(state) => state.focus_handle(cx),
            _ => self.focus.clone(),
        }
    }
}

impl Render for DiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let body = match &self.body {
            Body::Loading => div().into_any_element(),
            Body::Notice(notice) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(muted)
                .child(notice.clone())
                .into_any_element(),
            Body::Diff(state) => Diff::new(state)
                .header_visible(false)
                .size_full()
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .child(self.toolbar(cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}
