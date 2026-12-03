use super::*;
use crate::project::set_alias;

pub(super) struct Removed;

/// Body of the remove confirmation: what is deleted, what is lost, and the branch option.
pub(super) struct RemoveDialog {
    pub(super) focus: FocusHandle,
    /// Open tabs in the worktree; any blocks the removal.
    pub(super) tabs: usize,
    pub(super) host: String,
    pub(super) location: Location,
    pub(super) path: PathBuf,
    pub(super) branch: Option<String>,
    pub(super) changes: usize,
    /// Set once the user has seen that uncommitted changes would be discarded.
    pub(super) force: bool,
    pub(super) delete_branch: bool,
    pub(super) error: Option<String>,
    pub(super) busy: bool,
}

impl EventEmitter<Removed> for RemoveDialog {}

impl RemoveDialog {
    pub(super) fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Ctrl+Enter reaches here past the disabled button.
        if self.busy || self.tabs > 0 {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let (location, path, force) = (self.location.clone(), self.path.clone(), self.force);
        let branch = self.branch.clone().filter(|_| self.delete_branch);
        let task = cx.background_spawn(async move {
            worktree::remove(&location, &path, force).map_err(|e| e.to_string())?;
            // The worktree is gone by now, so a branch failure is reported separately.
            Ok::<_, String>(branch.and_then(|b| worktree::delete_branch(&location, &b).err()))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(branch_error) => {
                        // Close first: closing restores the focus saved at open, which would
                        // undo the focus a switch to another worktree gives its tab.
                        window.close_dialog(cx);
                        cx.emit(Removed);
                        if let Some(e) = branch_error {
                            let message = format!(
                                "Removed the worktree, but couldn't delete its branch: {e}"
                            );
                            window.push_notification(Notification::error(message), cx);
                        }
                    }
                    Err(e) if !this.force && e.contains("--force") => {
                        this.force = true;
                        this.error = Some(format!("{e}. Remove again to discard them."));
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for RemoveDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let n = self.changes;
        v_flex()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &ConfirmRemove, window, cx| this.remove(window, cx)))
            .gap_3()
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(match self.location.host {
                        Host::Local => format!(
                            "Deletes the checkout at {}. Commits on the branch stay in the repository.",
                            self.path.display()
                        ),
                        Host::Ssh(_) => format!(
                            "Runs git worktree remove on {} over SSH and deletes {}. Commits on the branch stay in the repository.",
                            self.host,
                            self.path.display()
                        ),
                    }),
            )
            .when(self.tabs > 0, |this| {
                this.child(Alert::info(
                    "close-tabs",
                    format!("Close the {} in this worktree first.", tabs_phrase(self.tabs)),
                ))
            })
            .when(self.tabs == 0 && n > 0, |this| {
                this.child(Alert::warning(
                    "uncommitted",
                    format!(
                        "{n} uncommitted {} on {} will be lost.",
                        if n == 1 { "change" } else { "changes" },
                        self.host
                    ),
                ))
            })
            .children(self.error.clone().map(|e| Alert::error("remove-error", e)))
            .children(self.branch.clone().filter(|_| self.tabs == 0).map(|branch| {
                Checkbox::new("delete-branch")
                    .checked(self.delete_branch)
                    .label(format!("Also delete branch {branch} on {}", self.host))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.delete_branch = *checked;
                        cx.notify();
                    }))
            }))
    }
}

pub(super) struct Confirmed;

/// Body of the location remove confirmation.
pub(super) struct LocationDialog {
    pub(super) focus: FocusHandle,
    pub(super) body: SharedString,
    /// Open tabs in the location's worktrees; any blocks the removal.
    pub(super) tabs: usize,
}

impl EventEmitter<Confirmed> for LocationDialog {}

impl LocationDialog {
    pub(super) fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Ctrl+Enter reaches here past the disabled button.
        if self.tabs > 0 {
            return;
        }
        // Close first, as in RemoveDialog::remove.
        window.close_dialog(cx);
        cx.emit(Confirmed);
    }
}

impl Render for LocationDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &ConfirmRemove, window, cx| this.confirm(window, cx)))
            .gap_3()
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(self.body.clone()),
            )
            .when(self.tabs > 0, |this| {
                this.child(Alert::info(
                    "close-tabs",
                    format!(
                        "Close the {} in this location first.",
                        tabs_phrase(self.tabs)
                    ),
                ))
            })
    }
}

impl ProjectsSidebar {
    /// Asks before taking a location out of its project; the project's last one takes the project too.
    pub(super) fn remove_location(
        &mut self,
        p: usize,
        l: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let project = &self.projects[p];
        let location = &project.locations[l].location;
        let (host, path, name) = (
            location.host.label(),
            location.path.display(),
            &project.name,
        );
        let last = project.locations.len() == 1;
        let tabs = self.location_tabs(p, l);
        let (title, action, body): (SharedString, _, _) = if last {
            (
                format!("Remove project {name}?").into(),
                "Remove project",
                format!(
                    "{path} on {host} is the project's last location, so the project goes too. Nothing on {host} is deleted."
                ),
            )
        } else {
            (
                format!("Remove location {host} from {name}?").into(),
                "Remove location",
                format!("{path} on {host} leaves the project. Nothing on {host} is deleted."),
            )
        };
        let removed = location.clone();
        let dialog = cx.new(|cx| LocationDialog {
            focus: cx.focus_handle(),
            body: body.into(),
            tabs,
        });
        cx.subscribe(&dialog, move |this, _, _: &Confirmed, cx| {
            this.drop_location(&removed, cx)
        })
        .detach();
        // The dialog hands focus back to whatever held it when it opened; the menu that opened
        // it is gone by then, so hold it on the sidebar or shortcuts go dead after Cancel.
        self.focus.focus(window, cx);
        // Enter must never remove: it cancels, and only the button or Ctrl+Enter removes.
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                let focus = dialog.read(cx).focus.clone();
                focus.focus(window, cx);
            }
            let confirm = dialog.clone();
            modal
                .title(title.clone())
                .close_button(false)
                .w(rems(30.).to_pixels(window.rem_size()))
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
                            Button::new("remove")
                                .danger()
                                .label(action)
                                .disabled(tabs > 0)
                                .on_click(move |_, window, cx| {
                                    confirm.update(cx, |dialog, cx| dialog.confirm(window, cx))
                                }),
                        ),
                )
        });
    }

    pub(super) fn drop_location(&mut self, location: &Location, cx: &mut Context<Self>) {
        let Some((p, l)) = self.find_location(location) else {
            return;
        };
        if self.creating.as_ref().is_some_and(|c| c.0 == *location) {
            self.creating = None;
        }
        // The SSH form and the name editor address their project by position, which this may shift.
        self.adding_ssh = None;
        self.renaming = None;
        let state = if self.projects[p].locations.len() == 1 {
            self.projects.remove(p).locations.remove(l)
        } else {
            let project = &mut self.projects[p];
            let state = project.locations.remove(l);
            project.aliases.retain(|(key, _)| !state.owns(key));
            state
        };
        let projects = &self.projects;
        self.hosts.retain(|dest, _| connected(projects, dest));
        // Don't stay on a worktree that is no longer listed, or on the location itself, nor
        // wait for a saved selection it held.
        if self.selected.as_ref().is_some_and(|sel| state.owns(sel))
            || self
                .restore
                .as_ref()
                .is_some_and(|r| r.location == state.location)
        {
            let next = self
                .projects
                .iter()
                .flat_map(|p| &p.locations)
                .find_map(|s| match &s.worktrees {
                    Load::Loaded(list) => list.first().map(|w| Location {
                        host: s.location.host.clone(),
                        path: w.path.clone(),
                    }),
                    _ => None,
                });
            self.select(next, cx);
        }
        self.save(cx);
        cx.notify();
    }

    /// Counts the worktree's uncommitted changes in the background, then asks for confirmation.
    pub(super) fn remove_worktree(
        &mut self,
        location: Location,
        worktree: Worktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (counted, path) = (location.clone(), worktree.path.clone());
        let task = cx.background_spawn(async move { worktree::uncommitted(&counted, &path).ok() });
        cx.spawn_in(window, async move |this, cx| {
            let changes = task.await;
            this.update_in(cx, |this, window, cx| {
                this.confirm_remove(location, worktree, changes, window, cx)
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn confirm_remove(
        &mut self,
        location: Location,
        worktree: Worktree,
        changes: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The location may have been removed while its changes were being counted.
        if self.find_location(&location).is_none() {
            return;
        }
        let listed = location.clone();
        let host = location.host.label();
        let name = worktree_label(&worktree);
        let title: SharedString = format!("Remove worktree {name} on {host}?").into();
        let selected = Location {
            host: location.host.clone(),
            path: worktree.path.clone(),
        };
        let tabs = self.status.get(&selected).map_or(0, |s| s.tabs);
        let dialog = cx.new(|cx| RemoveDialog {
            focus: cx.focus_handle(),
            tabs,
            force: changes.unwrap_or(0) > 0,
            changes: changes.unwrap_or(0),
            host,
            location,
            path: worktree.path,
            branch: worktree.branch,
            delete_branch: false,
            error: None,
            busy: false,
        });
        cx.subscribe(&dialog, move |this, _, _: &Removed, cx| {
            if let Some((p, l)) = this.find_location(&listed) {
                set_alias(&mut this.projects[p].aliases, &selected, "");
                this.save(cx);
                let known = &mut this.projects[p].locations[l].known;
                // A failed reload must not bring the deleted worktree back.
                known.retain(|w| w.path != selected.path);
                let main = known.first().map(|w| Location {
                    host: selected.host.clone(),
                    path: w.path.clone(),
                });
                // Don't leave the files panel on a deleted directory: fall back to the main checkout.
                if this.selected.as_ref() == Some(&selected) && main.is_some() {
                    this.select(main, cx);
                }
            }
            this.load(listed.clone(), cx);
        })
        .detach();
        // As in remove_location: the menu that asked is gone, so Cancel must not return there.
        self.focus.focus(window, cx);
        // Enter must never remove: it cancels, and only the button or Ctrl+Enter removes.
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                let focus = dialog.read(cx).focus.clone();
                focus.focus(window, cx);
            }
            let (remove, cancel, busy) = (dialog.clone(), dialog.clone(), dialog.clone());
            modal
                .title(title.clone())
                .close_button(false)
                .w(rems(30.).to_pixels(window.rem_size()))
                // Closing mid-removal would drop the dialog before the sidebar learns of the result.
                .on_ok(move |_, _, cx| !cancel.read(cx).busy)
                .on_cancel(move |_, _, cx| !busy.read(cx).busy)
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
                            Button::new("remove")
                                .danger()
                                .label("Remove worktree")
                                .disabled(tabs > 0)
                                .on_click(move |_, window, cx| {
                                    remove.update(cx, |dialog, cx| dialog.remove(window, cx))
                                }),
                        ),
                )
        });
    }
}
