use super::*;

impl Workspace {
    /// The quota hotkey: closes the floating card if it is open, else toggles the status bar's
    /// while Quay is focused, else opens a window of its own. `focused` overrides gpui's view of
    /// focus, which an X11 key grab disturbs. `token` lets the window take focus on Wayland.
    pub(crate) fn toggle_quota(
        &mut self,
        focused: Option<bool>,
        token: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let closed = self
            .quota_window
            .take()
            .is_some_and(|w| w.update(cx, |_, w, _| w.remove_window()).is_ok());
        if closed {
            return;
        }
        if focused.unwrap_or_else(|| window.is_window_active()) {
            self.quota.update(cx, |quota, cx| quota.toggle(cx));
        } else {
            match crate::quota::open_window(self.quota.clone(), token, cx) {
                Ok(handle) => self.quota_window = Some(handle),
                Err(e) => {
                    window.push_notification(Notification::error(e), cx);
                }
            }
        }
    }

    /// What is selected, the quota in the window's true centre, then usage. Both sides grow
    /// from a zero basis, so they stay equal however much each holds.
    pub(super) fn status_bar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let has_projects = self.sidebar.read(cx).has_projects();
        let left = match (has_projects, &self.current) {
            (false, _) => Some("No project open"),
            (true, None) => Some("No worktree selected"),
            (true, Some(_)) => None,
        };
        let host = self.current.as_ref().map(|worktree| {
            h_flex()
                .min_w_0()
                .gap_1p5()
                .child(
                    Icon::new(match worktree.host {
                        Host::Local => IconName::Laptop,
                        Host::Ssh(_) => IconName::Server,
                    })
                    .size_3p5()
                    .flex_shrink_0(),
                )
                .child(div().min_w_0().truncate().child(worktree.host.label()))
        });
        let side = || h_flex().flex_1().min_w_0().overflow_hidden();
        StatusBar::new()
            .child(
                side()
                    .gap_2()
                    .children(left)
                    .children(host)
                    .when(self.current.is_some(), |s| {
                        s.child(div().flex_shrink_0().child(self.ports.clone()))
                    }),
            )
            .child(div().flex_shrink_0().child(self.quota.clone()))
            .child(
                side()
                    .justify_end()
                    .when(has_projects, |side| side.child(self.status_usage(cx))),
            )
    }
}
