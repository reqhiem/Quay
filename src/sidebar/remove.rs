use super::*;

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
