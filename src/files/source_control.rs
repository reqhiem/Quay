use std::cell::Cell;

use gpui_kit::component::input::Textarea;
use gpui_kit::component::link::Link;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{Disableable as _, WindowExt as _};

use super::*;

pub(super) fn stat_label((added, removed): (u32, u32)) -> String {
    let mut parts = Vec::new();
    if added > 0 {
        parts.push(format!("+{added}"));
    }
    if removed > 0 {
        parts.push(format!("\u{2212}{removed}"));
    }
    parts.join(" ")
}

impl FilesPanel {
    fn read_only(&self) -> bool {
        self.worktree.host != Host::Local
    }

    fn rows(&self) -> Vec<(bool, &Change)> {
        let staged = self.changes.iter().filter(|c| c.staged());
        let unstaged = self.changes.iter().filter(|c| c.unstaged());
        staged
            .filter(|_| self.staged_open)
            .map(|c| (true, c))
            .chain(unstaged.filter(|_| self.changes_open).map(|c| (false, c)))
            .collect()
    }

    pub(super) fn change(&self, path: &str) -> Option<&Change> {
        self.changes.iter().find(|c| c.path == path)
    }

    fn selected_ix(&self) -> Option<usize> {
        let (staged, path) = self.selected.as_ref()?;
        self.rows()
            .iter()
            .position(|(s, c)| s == staged && c.path == *path)
    }

    pub(super) fn clamp_selection(&mut self) {
        if self.selected.is_none() || self.selected_ix().is_some() {
            return;
        }
        let rows = self.rows();
        self.selected = rows
            .get(self.last_row.min(rows.len().saturating_sub(1)))
            .map(|(staged, c)| (*staged, c.path.clone()));
    }

    fn select(&mut self, staged: bool, path: String, cx: &mut Context<Self>) {
        self.selected = Some((staged, path));
        self.last_row = self.selected_ix().unwrap_or(0);
        cx.notify();
    }

    fn move_selection(&mut self, down: bool, cx: &mut Context<Self>) {
        let rows = self.rows();
        if rows.is_empty() {
            return;
        }
        let ix = match self.selected_ix() {
            Some(ix) if down => (ix + 1).min(rows.len() - 1),
            Some(ix) => ix.saturating_sub(1),
            None => 0,
        };
        let (staged, change) = rows[ix];
        let path = change.path.clone();
        self.select(staged, path, cx);
    }

    fn open_diff(&mut self, staged: bool, path: String, cx: &mut Context<Self>) {
        self.select(staged, path.clone(), cx);
        cx.emit(OpenDiff { path, staged });
    }

    fn run_git(
        &mut self,
        op: impl FnOnce(&Location) -> Result<(), String> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let location = self.worktree.clone();
        let task = cx.background_spawn(async move { op(&location) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                if let Err(e) = result {
                    window.push_notification(Notification::error(e), cx);
                }
                this.refresh(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(crate) fn stage(
        &mut self,
        paths: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.read_only() {
            self.run_git(move |at| git::stage(at, &paths), window, cx);
        }
    }

    /// Unstages `paths`; a rename takes its original path along.
    pub(crate) fn unstage(
        &mut self,
        paths: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only() {
            return;
        }
        let mut all = paths.clone();
        all.extend(paths.iter().filter_map(|p| self.change(p)?.from.clone()));
        self.run_git(move |at| git::unstage(at, &all), window, cx);
    }

    pub(crate) fn discard(&mut self, path: &str, cx: &mut Context<Self>) {
        let Some(change) = self.change(path).filter(|c| c.worktree != ' ') else {
            return;
        };
        if self.read_only() || change.kind == Kind::Conflict {
            return;
        }
        cx.emit(FileRequest {
            op: FileOp::Discard,
            path: self.worktree.path.join(path),
            is_dir: false,
        });
    }

    fn toggle_stage(
        &mut self,
        staged: bool,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if staged {
            self.unstage(vec![path], window, cx);
        } else {
            self.stage(vec![path], window, cx);
        }
    }

    fn can_commit(&self, cx: &App) -> bool {
        !self.committing
            && self.changes.iter().any(Change::staged)
            && !self.message.read(cx).value().trim().is_empty()
    }

    pub(super) fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only() || !self.can_commit(cx) {
            return;
        }
        let message = self.message.read(cx).value().to_string();
        let location = self.worktree.clone();
        self.committing = true;
        self.commit_error = None;
        self.message
            .update(cx, |message, cx| message.set_disabled(true, cx));
        cx.notify();
        let task = cx.background_spawn(async move { git::commit(&location, &message) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.committing = false;
                this.message.update(cx, |message, cx| {
                    message.set_disabled(false, cx);
                    if result.is_ok() {
                        message.set_value("", window, cx);
                    }
                });
                this.commit_error = result.err();
                this.refresh(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Looks up the open PR once per worktree and branch; local worktrees only.
    pub(super) fn lookup_pr(&mut self, cx: &mut Context<Self>) {
        let key = self
            .branch
            .clone()
            .filter(|_| !self.read_only())
            .map(|branch| (self.worktree.clone(), branch));
        if key == self.pr_for {
            return;
        }
        self.pr = None;
        self.pr_for = key.clone();
        let Some((location, _)) = key else {
            self._pr = Task::ready(());
            return;
        };
        let task = cx.background_spawn(async move { git::pull_request(&location.path) });
        self._pr = cx.spawn(async move |this, cx| {
            let pr = task.await;
            this.update(cx, |this, cx| {
                this.pr = pr;
                cx.notify();
            })
            .ok();
        });
    }

    pub(super) fn show_row_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((staged, change)) = self
            .selected
            .as_ref()
            .and_then(|(staged, path)| Some((*staged, self.change(path)?)))
        else {
            return;
        };
        let path = change.path.clone();
        let deleted = if staged {
            change.index == 'D'
        } else {
            change.worktree == 'D'
        };
        let discard = (!staged && !self.read_only() && change.kind != Kind::Conflict)
            .then_some(change.kind == Kind::Untracked);
        let (panel, read_only) = (cx.weak_entity(), self.read_only());
        let absolute = self.worktree.path.join(&path).display().to_string();
        self.open_menu(
            position,
            move |menu| {
                let act = |label: &'static str,
                           run: fn(
                    &mut FilesPanel,
                    bool,
                    String,
                    &mut Window,
                    &mut Context<FilesPanel>,
                )| {
                    let (panel, path) = (panel.clone(), path.clone());
                    PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        panel
                            .update(cx, |this, cx| run(this, staged, path.clone(), window, cx))
                            .ok();
                    })
                };
                let copy = absolute.clone();
                let menu = menu
                    .item(
                        act("Open diff", |this, staged, path, _, cx| {
                            this.open_diff(staged, path, cx)
                        })
                        .icon(IconName::FileDiff),
                    )
                    .item(
                        act("Open file", |this, _, path, _, cx| {
                            this.open(&path, false, cx)
                        })
                        .icon(IconName::File)
                        .disabled(deleted),
                    )
                    .when(!read_only, |menu| {
                        menu.item(if staged {
                            act("Unstage", |this, _, path, window, cx| {
                                this.unstage(vec![path], window, cx)
                            })
                            .icon(IconName::Minus)
                        } else {
                            act("Stage", |this, _, path, window, cx| {
                                this.stage(vec![path], window, cx)
                            })
                            .icon(IconName::Plus)
                        })
                    })
                    .item(
                        PopupMenuItem::new("Copy path")
                            .icon(IconName::Copy)
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                            }),
                    );
                match discard {
                    Some(untracked) => menu.separator().item(
                        act(
                            if untracked {
                                "Delete…"
                            } else {
                                "Discard changes…"
                            },
                            |this, _, path, _, cx| this.discard(&path, cx),
                        )
                        .icon(if untracked {
                            IconName::Trash
                        } else {
                            IconName::Undo
                        }),
                    ),
                    None => menu,
                }
            },
            window,
            cx,
        );
    }

    pub(super) fn switcher(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let count = self.changes.len();
        let segment = |label: &'static str, icon: IconName, selected: bool, show: bool| {
            h_flex()
                .id(label)
                .role(Role::Tab)
                .aria_label(label)
                .flex_1()
                .min_w_0()
                .justify_center()
                .gap_1p5()
                .px(rems(0.625))
                .py_1()
                .rounded(theme.radius * 0.66)
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .map(|s| {
                    if selected {
                        s.bg(theme.list_active).text_color(theme.foreground)
                    } else {
                        s.text_color(theme.muted_foreground)
                            .hover(|s| s.text_color(theme.foreground))
                    }
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.source_control = show;
                    cx.notify();
                }))
                .child(Icon::new(icon).size_3p5())
                .child(div().min_w_0().truncate().child(label))
        };
        let ring = theme.ring;
        h_flex()
            .id("files-switcher")
            .role(Role::TabList)
            .flex_shrink_0()
            .h_7()
            .p(px(2.))
            .gap(px(2.))
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .track_focus(&self.switcher_focus)
            .key_context("PanelSwitcher")
            .focus_visible(move |s| s.border_color(ring))
            .on_action(cx.listener(|this, _: &SwitchTab, _, cx| {
                this.source_control ^= true;
                cx.notify();
            }))
            .child(segment(
                "Files",
                IconName::Folder,
                !self.source_control,
                false,
            ))
            .child(
                segment("Changes", IconName::GitBranch, self.source_control, true).when(
                    count > 0,
                    |s| {
                        s.child(
                            div()
                                .flex_shrink_0()
                                .font_weight(FontWeight::NORMAL)
                                .text_color(gpui_kit::rgb(theme::palette().text_subtle))
                                .child(count.to_string()),
                        )
                    },
                ),
            )
    }

    fn branch_header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let mono = theme.mono_font_family.clone();
        let name = match (&self.branch, &self.detached) {
            (Some(branch), _) => div()
                .min_w_0()
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .child(branch.clone()),
            (None, Some(sha)) => h_flex()
                .min_w_0()
                .gap_1p5()
                .child(div().font_family(mono).child(sha.clone()))
                .child(div().text_color(theme.muted_foreground).child("detached")),
            (None, None) => div(),
        };
        h_flex()
            .h_7()
            .flex_shrink_0()
            .px_2()
            .gap_1p5()
            .text_xs()
            .child(
                Icon::new(IconName::GitBranch)
                    .size_3p5()
                    .text_color(theme.muted_foreground),
            )
            .child(name)
            .child(div().flex_1())
            .children(self.pr.clone().map(|(number, url)| {
                let tip = format!("Open pull request #{number} in browser");
                h_flex()
                    .id("pull-request")
                    .flex_shrink_0()
                    .gap_1()
                    .cursor_pointer()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(
                        Icon::new(IconName::GitPullRequest)
                            .size_3p5()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        Link::new("pull-request-link")
                            .href(url)
                            .child(format!("#{number}")),
                    )
            }))
    }

    fn group_header(
        &self,
        staged: bool,
        count: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let open = if staged {
            self.staged_open
        } else {
            self.changes_open
        };
        let (title, icon, tip) = if staged {
            ("Staged", IconName::Minus, "Unstage all")
        } else {
            ("Unstaged", IconName::Plus, "Stage all")
        };
        h_flex()
            .id(title)
            .role(Role::Button)
            .aria_label(title)
            .h_8()
            .flex_shrink_0()
            .px_2()
            .gap_1p5()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .on_click(cx.listener(move |this, _, _, cx| {
                if staged {
                    this.staged_open ^= true;
                } else {
                    this.changes_open ^= true;
                }
                this.clamp_selection();
                cx.notify();
            }))
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size_3p5(),
            )
            .child(div().flex_1().child(title))
            .child(
                div()
                    .font_weight(FontWeight::NORMAL)
                    .child(count.to_string()),
            )
            .when(!self.read_only(), |row| {
                row.child(
                    Button::new(("group-action", staged as usize))
                        .ghost()
                        .xsmall()
                        .icon(icon)
                        .tooltip(tip)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            if staged {
                                this.unstage(Vec::new(), window, cx);
                            } else {
                                this.stage(Vec::new(), window, cx);
                            }
                        })),
                )
            })
    }

    fn change_row(
        &self,
        staged: bool,
        change: &Change,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let mono = theme.mono_font_family.clone();
        let path = change.path.clone();
        let selected = self.selected.as_ref() == Some(&(staged, path.clone()));
        let (letter, kind) = change.side(staged);
        let stat = change.stat[usize::from(!staged)].map(stat_label);
        let read_only = self.read_only();
        let row = (staged, path.clone());
        let show_actions = !read_only && (selected || self.hovered.as_ref() == Some(&row));
        let can_discard = !staged && change.kind != Kind::Conflict;
        let untracked = change.kind == Kind::Untracked;
        let action = |id: &'static str, icon: IconName, tip: &'static str| {
            Button::new(SharedString::from(format!("{id}:{path}")))
                .ghost()
                .xsmall()
                .size_5()
                .icon(icon)
                .tooltip(tip)
        };
        let actions = h_flex()
            .flex_shrink_0()
            .gap(px(2.))
            .when(can_discard, |lane| {
                let path = path.clone();
                lane.child(
                    action(
                        "discard",
                        if untracked {
                            IconName::Trash
                        } else {
                            IconName::Undo
                        },
                        if untracked {
                            "Delete… · Delete"
                        } else {
                            "Discard changes… · Delete"
                        },
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.discard(&path, cx);
                    })),
                )
            })
            .child({
                let path = path.clone();
                let (icon, tip) = if staged {
                    (IconName::Minus, "Unstage · Space")
                } else {
                    (IconName::Plus, "Stage · Space")
                };
                action("stage", icon, tip).on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.toggle_stage(staged, path.clone(), window, cx);
                }))
            });
        let bounds = self.selected_bounds.clone();
        let (hover, active, ring) = (theme.list_hover, theme.list_active, theme.ring);
        let (open, menu_path) = (path.clone(), path.clone());
        h_flex()
            .id(SharedString::from(format!(
                "{}:{path}",
                if staged { "staged" } else { "change" }
            )))
            .role(Role::ListItem)
            .aria_label(change.path.clone())
            .aria_selected(selected)
            .relative()
            .h(rems(1.625))
            .flex_shrink_0()
            .px_2()
            .gap_1p5()
            .rounded_sm()
            .border_1()
            .border_color(gpui_kit::transparent_black())
            .text_xs()
            .map(|row| {
                if selected {
                    row.bg(active).when(focused, |row| row.border_color(ring))
                } else {
                    row.hover(move |s| s.bg(hover))
                }
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.hovered = Some(row.clone());
                } else if this.hovered.as_ref() == Some(&row) {
                    this.hovered = None;
                }
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.list_focus, cx);
                this.open_diff(staged, open.clone(), cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.select(staged, menu_path.clone(), cx);
                    this.show_row_menu(event.position, window, cx);
                }),
            )
            .when(selected, |row| {
                row.child(
                    canvas(move |b, _, _| bounds.set(Some(b)), |_, _, _, _| {})
                        .absolute()
                        .size_full(),
                )
            })
            .child(status_mark(letter, kind, mono.clone(), cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(change.path.clone()),
            )
            .when(!show_actions, |row| {
                row.children(stat.map(|stat| {
                    div()
                        .flex_shrink_0()
                        .font_family(mono)
                        .text_color(theme.muted_foreground)
                        .child(stat)
                }))
            })
            .when(show_actions, |row| row.child(actions))
    }

    fn commit_box(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let mono = theme.mono_font_family.clone();
        let danger = theme.danger;
        let enabled = self.can_commit(cx);
        v_flex()
            .flex_shrink_0()
            .pt_2()
            .gap_2()
            .child(
                div()
                    .font_family(mono.clone())
                    .text_xs()
                    .child(Textarea::new(&self.message).h(px(72.))),
            )
            .children(self.commit_error.clone().map(|error| {
                h_flex()
                    .id("commit-error")
                    .items_start()
                    .max_h(rems(9.))
                    .overflow_y_scroll()
                    .p(rems(0.625))
                    .gap_2()
                    .rounded(theme.radius)
                    .bg(danger.opacity(0.18))
                    .text_xs()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .size_4()
                            .text_color(danger),
                    )
                    .child(div().flex_1().min_w_0().child(error))
            }))
            .child(
                Button::new("commit")
                    .primary()
                    .icon(IconName::GitCommitHorizontal)
                    .loading(self.committing)
                    .w_full()
                    .disabled(!enabled)
                    .child(if self.committing {
                        "Committing…"
                    } else {
                        "Commit"
                    })
                    .child(
                        div()
                            .font_family(mono)
                            .text_size(rems(0.6875))
                            .opacity(0.7)
                            .child("Ctrl Enter"),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.commit(window, cx))),
            )
    }

    pub(super) fn source_control_view(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focused = self.list_focus.is_focused(window);
        let staged: Vec<&Change> = self.changes.iter().filter(|c| c.staged()).collect();
        let unstaged: Vec<&Change> = self.changes.iter().filter(|c| c.unstaged()).collect();
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex()
            .id("source-control")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap_px()
            .track_focus(&self.list_focus)
            .key_context("SourceControl")
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.move_selection(false, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.move_selection(true, cx)))
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| {
                if let Some((staged, path)) = this.selected.clone() {
                    this.open_diff(staged, path, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleStage, window, cx| {
                if let Some((staged, path)) = this.selected.clone() {
                    this.toggle_stage(staged, path, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &DiscardSelected, _, cx| {
                if let Some((false, path)) = this.selected.clone() {
                    this.discard(&path, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ShowMenu, window, cx| {
                if let Some(bounds) = this.selected_bounds.get() {
                    this.show_row_menu(bounds.bottom_left() + point(px(24.), px(0.)), window, cx);
                }
            }));
        if self.changes.is_empty() {
            list = list.child(
                v_flex()
                    .pt_6()
                    .gap_1()
                    .items_center()
                    .text_xs()
                    .text_color(muted)
                    .child("No changes")
                    .child(
                        div()
                            .text_color(gpui_kit::rgb(theme::palette().text_subtle))
                            .child("The working tree matches HEAD"),
                    ),
            );
        } else {
            if !staged.is_empty() {
                list = list.child(self.group_header(true, staged.len(), cx));
                if self.staged_open {
                    for change in &staged {
                        list = list.child(self.change_row(true, change, focused, cx));
                    }
                }
            }
            list = list.child(self.group_header(false, unstaged.len(), cx));
            if self.changes_open {
                for change in &unstaged {
                    list = list.child(self.change_row(false, change, focused, cx));
                }
            }
        }
        v_flex()
            .flex_1()
            .min_h_0()
            .child(self.branch_header(cx))
            .child(div().h_1().flex_shrink_0())
            .child(list)
            .when(!self.read_only(), |view| view.child(self.commit_box(cx)))
            .into_any_element()
    }
}

/// Where the row menu opens for the keyboard: under the selected row, measured as it paints.
pub(super) type RowBounds = Rc<Cell<Option<Bounds<Pixels>>>>;

#[cfg(test)]
mod tests {
    use super::stat_label;

    #[test]
    fn stat_label_should_leave_out_empty_sides() {
        assert_eq!(stat_label((24, 3)), "+24 \u{2212}3");
        assert_eq!(stat_label((88, 0)), "+88");
        assert_eq!(stat_label((0, 2)), "\u{2212}2");
        assert_eq!(stat_label((0, 0)), "");
    }
}
