use super::*;

impl Workspace {
    /// Asks whether to save a file tab's changes before closing it; Enter never discards.
    pub(super) fn save_then_close(
        &mut self,
        view: Entity<FileView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = view
            .read(cx)
            .file()
            .path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let title: SharedString = format!("Save changes to \"{name}\"?").into();
        let workspace = cx.weak_entity();
        let close = Rc::new(move |save: bool, window: &mut Window, cx: &mut App| {
            if save && let Err(e) = view.update(cx, |view, cx| view.write(false, cx)) {
                // Keep the tab, and the changes, when they couldn't be written.
                let message = format!("Couldn't save {name}: {e}");
                return window.push_notification(Notification::error(message), cx);
            }
            window.close_dialog(cx);
            workspace
                .update(cx, |this, cx| {
                    // The dialog may outlive a switch, so look in every worktree.
                    let id = this
                        .all_tabs()
                        .find(|tab| matches!(tab, Tab::File(file) if file.view == view))
                        .map(Tab::id);
                    if let Some(id) = id {
                        this.close_tab_now(id, window, cx);
                    }
                })
                .ok();
        });
        let focus = cx.focus_handle();
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                focus.focus(window, cx);
            }
            let (discard, save) = (Rc::clone(&close), Rc::clone(&close));
            modal
                .title(title.clone())
                .close_button(false)
                .w(rems(26.).to_pixels(window.rem_size()))
                .child(
                    div()
                        .track_focus(&focus)
                        .text_color(cx.theme().muted_foreground)
                        .child("Your changes will be lost if you don't save them."),
                )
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
                            Button::new("discard")
                                .danger()
                                .label("Discard")
                                .on_click(move |_, window, cx| discard(false, window, cx)),
                        )
                        .child(
                            Button::new("save")
                                .primary()
                                .label("Save")
                                .on_click(move |_, window, cx| save(true, window, cx)),
                        ),
                )
        });
    }

    /// Whether the window may close now. With unsaved file tabs it asks first, and its
    /// Save all and Discard buttons close the window themselves.
    pub(super) fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.save_tabs(cx);
        let dirty = dirty(self.all_tabs(), cx);
        if dirty.is_empty() {
            return true;
        }
        let note = "Your changes will be lost if you don't save them.".to_owned();
        save_all_then(dirty, note, window, cx, |window, _| window.remove_window());
        false
    }

    /// Runs `close` at once when no teammates run, otherwise once the user confirms that
    /// ending the team stops them. Closing a team's pane ends its tmux session.
    pub(super) fn end_team_then(
        &mut self,
        teammates: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        close: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if teammates == 0 {
            return close(self, window, cx);
        }
        let body = format!("{} will stop.", teammates_phrase(teammates));
        self.end_teams_then(1, body, window, cx, close);
    }

    /// Runs `close` at once with no team to end, otherwise once the user confirms ending the
    /// `teams` whose teammates `body` says stop.
    pub(super) fn end_teams_then(
        &mut self,
        teams: usize,
        body: String,
        window: &mut Window,
        cx: &mut Context<Self>,
        close: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if teams == 0 {
            return close(self, window, cx);
        }
        let (title, button): (SharedString, _) = match teams {
            1 => ("End team session?".into(), "End team session"),
            n => (
                format!("End {n} team sessions?").into(),
                "End team sessions",
            ),
        };
        let workspace = cx.weak_entity();
        let end = Rc::new(move |window: &mut Window, cx: &mut App| {
            window.close_dialog(cx);
            workspace
                .update(cx, |this, cx| close(this, window, cx))
                .ok();
        });
        let focus = cx.focus_handle();
        // Enter must never end the team: it cancels, and only the button or Ctrl+Enter ends it.
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                focus.focus(window, cx);
            }
            let (on_action, on_click) = (Rc::clone(&end), Rc::clone(&end));
            modal
                .title(title.clone())
                .close_button(false)
                .w(rems(26.).to_pixels(window.rem_size()))
                .child(
                    div()
                        .track_focus(&focus)
                        .on_action(move |_: &EndTeam, window, cx| on_action(window, cx))
                        .text_color(cx.theme().muted_foreground)
                        .child(body.clone()),
                )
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
                            Button::new("end-team")
                                .danger()
                                .label(button)
                                .on_click(move |_, window, cx| on_click(window, cx)),
                        ),
                )
        });
    }
}

/// The file tabs among `tabs` with unsaved changes.
pub(super) fn dirty<'a>(tabs: impl Iterator<Item = &'a Tab>, cx: &App) -> Vec<Entity<FileView>> {
    tabs.filter_map(|tab| match tab {
        Tab::File(tab) if tab.view.read(cx).is_dirty() => Some(tab.view.clone()),
        _ => None,
    })
    .collect()
}

/// "1 teammate", "3 teammates".
pub(super) fn teammates_phrase(n: usize) -> String {
    match n {
        1 => "1 teammate".to_owned(),
        n => format!("{n} teammates"),
    }
}

/// The teammates of each team among `tabs` that has some.
pub(super) fn teams<'a>(tabs: impl Iterator<Item = &'a Tab>, cx: &App) -> Vec<usize> {
    tabs.filter_map(Tab::panes)
        .flat_map(|tab| tab.panes.values())
        .map(|pane| pane.teammates(cx))
        .filter(|&n| n > 0)
        .collect()
}

/// Asks to save `dirty` before `then` runs, which Discard runs without saving; `note` ends the
/// list of files. A file that can't be written keeps its changes, and `then` doesn't run.
pub(super) fn save_all_then(
    dirty: Vec<Entity<FileView>>,
    note: String,
    window: &mut Window,
    cx: &mut App,
    then: impl Fn(&mut Window, &mut App) + 'static,
) {
    let then = Rc::new(then);
    let mut lines: Vec<SharedString> = dirty
        .iter()
        .map(|view| view.read(cx).relative_path().into())
        .collect();
    let title = match dirty.as_slice() {
        [view] => format!("Save changes to \"{}\"?", view.read(cx).name()),
        views => format!("Save changes to {} files?", views.len()),
    };
    lines.push(note.into());
    let discard = Rc::clone(&then);
    let save_all = Rc::new(move |window: &mut Window, cx: &mut App| {
        for view in &dirty {
            if let Err(e) = view.update(cx, |view, cx| view.write(false, cx)) {
                let name = view.read(cx).relative_path();
                let message = format!("Couldn't save {name}: {e}");
                return window.push_notification(Notification::error(message), cx);
            }
        }
        then(window, cx)
    });
    let choices: Vec<Choice> = vec![("Discard", true, discard), ("Save all", false, save_all)];
    confirm(window, cx, title.into(), lines, choices);
}
