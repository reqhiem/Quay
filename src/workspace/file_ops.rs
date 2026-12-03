use std::path::{Path, PathBuf};

use gpui_kit::component::input::{Input, InputEvent, InputGroup, InputState};

use super::*;
use crate::files::{FileOp, FileRequest, download, ops};
use crate::new_tab::enter_hint;

struct RenameDialog {
    input: Entity<InputState>,
    path: PathBuf,
    workspace: WeakEntity<Workspace>,
    _input_events: Subscription,
}

impl RenameDialog {
    fn new(
        path: PathBuf,
        is_dir: bool,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = file_name(&path);
        let stem = ops::stem_len(&name, is_dir);
        let input = cx.new(|cx| InputState::new(window, cx).default_value(name));
        input.update(cx, |input, cx| input.set_selected_range(0..stem, cx));
        let _input_events = cx.subscribe_in(
            &input,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    cx.notify();
                    window.refresh();
                }
                InputEvent::PressEnter { .. } => this.rename(window, cx),
                _ => {}
            },
        );
        Self {
            input,
            path,
            workspace,
            _input_events,
        }
    }

    fn problem(&self, cx: &App) -> Result<(), String> {
        ops::check_rename(&self.path, &self.input.read(cx).value())
    }

    fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.problem(cx).is_err() {
            return;
        }
        let name = self.input.read(cx).value().to_string();
        match ops::rename(&self.path, &name) {
            Ok(to) => {
                // Close first: closing restores the focus saved at open, which the tab moves.
                window.close_dialog(cx);
                let from = self.path.clone();
                self.workspace
                    .update(cx, |this, cx| this.renamed(&from, &to, window, cx))
                    .ok();
            }
            Err(e) => {
                let message = format!("Couldn't rename {}: {e}", file_name(&self.path));
                window.push_notification(Notification::error(message), cx);
            }
        }
    }
}

impl Render for RenameDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let message = self.problem(cx).err().filter(|m| !m.is_empty());
        v_flex()
            .gap_1()
            .child(
                InputGroup::new("rename-name")
                    .input(Input::new(&self.input))
                    .invalid(message.is_some()),
            )
            .children(message.map(|m| div().text_xs().text_color(cx.theme().danger).child(m)))
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

impl Workspace {
    pub(super) fn file_request(
        &mut self,
        request: &FileRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = request.path.clone();
        match request.op {
            FileOp::Rename => self.rename_dialog(path, request.is_dir, window, cx),
            FileOp::Duplicate => self.run_file_op(
                "duplicate",
                path,
                window,
                cx,
                |p| ops::duplicate(p).map(drop),
                |_, _, _| {},
            ),
            FileOp::Delete => self.delete_dialog(path, request.is_dir, window, cx),
            FileOp::Download => self.download(path, request.is_dir, window, cx),
            FileOp::Discard => self.discard_dialog(path, window, cx),
        }
    }

    fn rename_dialog(
        &mut self,
        path: PathBuf,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The menu that asked is gone, so Cancel must not return focus there.
        self.focus_active(window, cx);
        Self::open_rename(path, is_dir, cx.weak_entity(), window, cx);
    }

    fn open_rename(
        path: PathBuf,
        is_dir: bool,
        workspace: WeakEntity<Self>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let title: SharedString = format!("Rename \"{}\"", file_name(&path)).into();
        let dialog = cx.new(|cx| RenameDialog::new(path, is_dir, workspace, window, cx));
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                let input = dialog.read(cx).input.clone();
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            let rename = dialog.clone();
            let disabled = rename.read(cx).problem(cx).is_err();
            modal
                .title(title.clone())
                .close_button(false)
                .on_ok(|_, _, _| false)
                .w(rems(26.).to_pixels(window.rem_size()))
                .child(dialog.clone())
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("rename")
                                .primary()
                                .label("Rename")
                                .child(enter_hint(cx).when(disabled, |hint| hint.opacity(0.5)))
                                .tooltip("Enter")
                                .disabled(disabled)
                                .on_click(move |_, window, cx| {
                                    rename.update(cx, |dialog, cx| dialog.rename(window, cx))
                                }),
                        ),
                )
        });
    }

    fn delete_dialog(
        &mut self,
        path: PathBuf,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = file_name(&path);
        let root = self.files.read(cx).worktree().path.clone();
        let relative = path.strip_prefix(&root).unwrap_or(&path).display();
        let body = if is_dir {
            format!("Deletes {relative} and everything in it from disk. This can't be undone.")
        } else {
            format!("Deletes {relative} from disk. This can't be undone.")
        };
        self.focus_active(window, cx);
        let workspace = cx.weak_entity();
        let delete = Rc::new(move |window: &mut Window, cx: &mut App| {
            workspace
                .update(cx, |this, cx| {
                    let gone = path.clone();
                    this.run_file_op(
                        "delete",
                        path.clone(),
                        window,
                        cx,
                        ops::delete,
                        move |this, window, cx| this.close_tabs_under(&gone, window, cx),
                    );
                })
                .ok();
        });
        let choices: Vec<Choice> = vec![("Delete", true, delete)];
        confirm(
            window,
            cx,
            format!("Delete \"{name}\"?").into(),
            vec![body.into()],
            choices,
        );
    }

    fn discard_dialog(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let files = self.files.read(cx);
        let worktree = files.worktree().clone();
        let untracked = files.status(&Location {
            host: worktree.host.clone(),
            path: path.clone(),
        }) == Some('?');
        let Ok(relative) = path
            .strip_prefix(&worktree.path)
            .map(|p| p.display().to_string())
        else {
            return;
        };
        let name = file_name(&path);
        let (title, body, verb) = if untracked {
            (
                format!("Delete \u{201C}{name}\u{201D}?"),
                "The file isn't tracked by git, so it can't be restored.",
                "Delete",
            )
        } else {
            (
                format!("Discard changes to \u{201C}{name}\u{201D}?"),
                "Your edits since the last commit are lost. This can't be undone.",
                "Discard changes",
            )
        };
        self.focus_active(window, cx);
        let workspace = cx.weak_entity();
        let discard = Rc::new(move |window: &mut Window, cx: &mut App| {
            let (worktree, relative, gone) = (worktree.clone(), relative.clone(), path.clone());
            workspace
                .update(cx, |this, cx| {
                    this.run_file_op(
                        "discard",
                        path.clone(),
                        window,
                        cx,
                        move |_| files::discard(&worktree, &relative, untracked),
                        move |this, window, cx| {
                            if untracked {
                                this.close_tabs_under(&gone, window, cx)
                            }
                        },
                    );
                })
                .ok();
        });
        confirm(
            window,
            cx,
            title.into(),
            vec![body.into()],
            vec![(verb, true, discard)],
        );
    }

    fn run_file_op(
        &mut self,
        verb: &'static str,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
        op: impl FnOnce(&Path) -> Result<(), String> + Send + 'static,
        done: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let name = file_name(&path);
        let task = cx.background_spawn(async move { op(&path) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(()) => done(this, window, cx),
                    Err(e) => {
                        let message = format!("Couldn't {verb} {name}: {e}");
                        window.push_notification(Notification::error(message), cx);
                    }
                }
                this.files.update(cx, |files, cx| files.refresh(cx));
            })
            .ok();
        })
        .detach();
    }

    fn download(
        &mut self,
        path: PathBuf,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Host::Ssh(dest) = self.files.read(cx).worktree().host.clone() else {
            return;
        };
        let name = file_name(&path);
        let folder = std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join("Downloads"))
            .unwrap_or_default();
        let chosen = cx.prompt_for_new_path(&folder, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(local))) = chosen.await else {
                return;
            };
            let remote = path.to_string_lossy().into_owned();
            let target = local.clone();
            let task =
                cx.background_spawn(
                    async move { download::download(&dest, &remote, is_dir, &target) },
                );
            let result = task.await;
            this.update_in(cx, |_, window, cx| {
                let notification = match result {
                    Ok(()) => {
                        Notification::success(format!("Downloaded {name} to {}", local.display()))
                    }
                    Err(e) => Notification::error(format!("Couldn't download {name}: {e}")),
                };
                window.push_notification(notification, cx);
            })
            .ok();
        })
        .detach();
    }

    fn renamed(&mut self, from: &Path, to: &Path, window: &mut Window, cx: &mut Context<Self>) {
        for tab in self.all_tabs() {
            let Tab::File(tab) = tab else { continue };
            let file = tab.view.read(cx).file().clone();
            if file.host != Host::Local {
                continue;
            }
            if let Ok(rest) = file.path.strip_prefix(from) {
                let moved = to.join(rest);
                tab.view
                    .update(cx, |view, cx| view.set_path(moved, window, cx));
            }
        }
        self.files.update(cx, |files, cx| files.refresh(cx));
        self.save_tabs(cx);
    }

    fn close_tabs_under(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let gone: Vec<usize> = self
            .all_tabs()
            .filter_map(|tab| match tab {
                Tab::File(file) => {
                    let file_ref = file.view.read(cx).file();
                    (file_ref.host == Host::Local && file_ref.path.starts_with(path))
                        .then_some(file.id)
                }
                Tab::Diff(diff) => {
                    let file = diff.view.read(cx).file();
                    (file.host == Host::Local && file.path.starts_with(path)).then_some(diff.id)
                }
                Tab::Panes(_) => None,
            })
            .collect();
        for id in gone {
            self.close_tab_now(id, window, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, EmptyView, TestAppContext, VisualTestContext, WeakEntity};

    use super::Workspace;

    #[gpui_kit::test]
    fn rename_should_show_its_enter_hint_inside_the_button(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(Default::default(), cx, |_, cx| cx.new(|_| EmptyView)).unwrap()
        });
        cx.update_window(window, |_, window, cx| {
            Workspace::open_rename(
                "/w/a.txt".into(),
                false,
                WeakEntity::new_invalid(),
                window,
                cx,
            );
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        let button = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let button = window.find("rename");
                assert_eq!(button.label(), Some("Rename"));
                button.bounds()
            })
            .unwrap();
        let hint = VisualTestContext::from_window(window, cx).debug_bounds("kbd:enter");
        assert!(hint.is_some_and(|hint| button.contains(&hint.center())));
    }
}
