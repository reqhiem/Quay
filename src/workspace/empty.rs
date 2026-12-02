use super::*;

impl Workspace {
    /// Figma 09: the selected worktree has no tabs yet.
    pub(super) fn no_tabs(&self, worktree: &Location, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let host = match &worktree.host {
            Host::Local => None,
            Host::Ssh(dest) => Some(format!(" · {dest}")),
        };
        centred()
            .gap_3()
            .child(
                Icon::new(IconName::Terminal)
                    .size_7()
                    .text_color(theme.muted_foreground),
            )
            .child(
                h_flex()
                    .text_xl()
                    .font_semibold()
                    .child(format!("No tabs in {}", self.worktree_name(worktree, cx)))
                    .children(
                        host.map(|host| div().text_color(theme.muted_foreground).child(host)),
                    ),
            )
            .child(
                Button::new("no-tabs-new-tab")
                    .primary()
                    .icon(IconName::Plus)
                    .label("New tab")
                    .children(shortcut("ctrl-shift-t"))
                    .on_click(cx.listener(|this, _, window, cx| this.new_tab_dialog(window, cx))),
            )
    }

    /// Figma 05: the first launch, before any project.
    pub(super) fn no_projects(&self, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        centred().child(
            v_flex()
                .w(rems(27.5))
                .gap_3()
                .child(
                    Icon::new(IconName::FolderPlus)
                        .size_7()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_xl()
                        .font_semibold()
                        .child("Add your first project"),
                )
                .child(div().text_sm().text_color(theme.muted_foreground).child(
                    "A project groups one or more locations: a folder on this machine or a \
                         path on an SSH host. Each location lists its git worktrees and the \
                         agents running in them.",
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("add-local-folder")
                                .primary()
                                .icon(IconName::FolderPlus)
                                .label("Add local folder")
                                .children(shortcut("ctrl-o"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.sidebar
                                        .update(cx, |sidebar, cx| sidebar.add_project(window, cx))
                                })),
                        )
                        .child(
                            Button::new("add-ssh-location")
                                .outline()
                                .icon(IconName::Server)
                                .label("Add SSH location")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    // The form opens in the sidebar.
                                    this.sidebar_open = true;
                                    this.sidebar.update(cx, |sidebar, cx| {
                                        sidebar.add_ssh_location(None, window, cx)
                                    });
                                    cx.notify();
                                })),
                        ),
                ),
        )
    }

    /// Figma 10: projects exist, but no worktree is selected.
    pub(super) fn no_selection(&self, cx: &Context<Self>) -> Div {
        centred()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child("Select a worktree in the sidebar")
    }
}

fn centred() -> Div {
    v_flex().size_full().items_center().justify_center()
}

fn shortcut(keys: &'static str) -> Option<Kbd> {
    Keystroke::parse(keys)
        .ok()
        .map(|keys| Kbd::new(keys).appearance(false))
}
