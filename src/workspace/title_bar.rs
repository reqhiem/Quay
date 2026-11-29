use super::*;
use crate::files::{icon_color, icon_for};

impl Workspace {
    /// Tab `ix` of the selected worktree.
    fn tab(
        &self,
        ix: usize,
        item: &Tab,
        active: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        // The tab in front shows its own panes' headers.
        let waiting = !active
            && item
                .panes()
                .is_some_and(|tab| tab.panes.values().any(|p| p.waiting(window, cx)));
        h_flex()
            .id(("tab", item.id()))
            .h_full()
            .min_w_0()
            .gap_2()
            .pl_3()
            .pr_2()
            .border_r_1()
            .border_color(theme.border)
            .group("tab")
            .text_size(rems(0.8125))
            .map(|tab| {
                if active {
                    tab.bg(theme.background).font_medium()
                } else {
                    let hover = theme.list_hover;
                    tab.text_color(theme.muted_foreground)
                        .hover(move |tab| tab.bg(hover))
                }
            })
            // Keeps the title bar from turning a click into a window move.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.select_tab(ix, window, cx);
            }))
            .map(|row| match item {
                Tab::Panes(tab) => row
                    .child(agent_tile(tab.agent, cx))
                    .child(div().min_w_0().truncate().child(tab.agent.label()))
                    .when(waiting, |row| {
                        row.child(
                            div()
                                .size(rems(0.4375))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(theme.warning),
                        )
                    }),
                Tab::File(tab) => {
                    let view = tab.view.read(cx);
                    let file = view.file();
                    let name = file
                        .path
                        .file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                    // Figma: a remote file is read-only and says where it lives.
                    let (icon, label) = match &file.host {
                        Host::Ssh(dest) => (IconName::Lock, format!("{name} · {dest}")),
                        Host::Local if view.is_dirty() => {
                            (icon_for(&name, false, false), format!("{name} ●"))
                        }
                        Host::Local => (icon_for(&name, false, false), name),
                    };
                    row.child(
                        Icon::new(icon)
                            .size_4()
                            .flex_shrink_0()
                            .text_color(icon_color(icon, cx)),
                    )
                    .child(div().min_w_0().truncate().child(label))
                }
            })
            .child(
                div()
                    .id(("close-tab", item.id()))
                    .flex_shrink_0()
                    .when(!active, |close| {
                        close
                            .invisible()
                            .group_hover("tab", |close| close.visible())
                    })
                    .child(
                        Icon::new(IconName::Close)
                            .size_3p5()
                            .text_color(theme.muted_foreground),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_tab(ix, window, cx);
                    })),
            )
    }

    /// One 32px row per Figma: logo, menu, sidebar toggle, tabs, new tab, drag space,
    /// files toggle, then the window controls TitleBar adds.
    pub(super) fn title_bar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let pane = self
            .active_tab()
            .map_or_else(|| self.focus.clone(), |tab| tab.focus_handle(cx));
        let tabs: Vec<_> = self.set().map_or_else(Vec::new, |set| {
            set.tabs
                .iter()
                .enumerate()
                .map(|(ix, tab)| self.tab(ix, tab, ix == set.active, window, cx))
                .collect()
        });
        let (can_back, can_forward) = self.set().map_or((false, false), |set| {
            (set.history.can_go_back(), set.history.can_go_forward())
        });
        let no_worktree = self.current.is_none();
        let files_open = self.files_open && !no_worktree;
        let theme = cx.theme();
        // Figma's toggled fill is the selection colour, not gpui-kit's pressed grey.
        let toggled = theme.list_active;
        let icon_button =
            |id: &'static str, icon: IconName| Button::new(id).icon(icon).ghost().small().size_7();
        TitleBar::new()
            .on_close_window(cx.listener(|this, _, window, cx| {
                if this.request_close(window, cx) {
                    window.remove_window();
                }
            }))
            // gpui-kit's bar is 34px with a gradient and 12px inset; Figma's is a flat 32px with 8px.
            .h_8()
            .pl_2()
            .bg(theme.title_bar)
            .child(
                // Absolute so the tabs' width can't push TitleBar's non-shrinking bar, and the
                // window controls with it, off screen; tabs shrink, then clip.
                // ponytail: no tab scrolling, so with very many tabs the last ones are cut off.
                h_flex()
                    .absolute()
                    .size_full()
                    .gap_0p5()
                    .child(
                        div()
                            .size(rems(1.125))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius)
                            .bg(theme.primary)
                            .text_color(theme.primary_foreground)
                            .text_xs()
                            .font_medium()
                            .child("Q"),
                    )
                    .child(
                        icon_button("menu", IconName::Ellipsis)
                            .ml_2()
                            .tooltip("More actions")
                            .dropdown_menu(move |menu, _, _| {
                                menu.action_context(pane.clone())
                                    .menu("New tab", Box::new(NewTab))
                                    .menu("Split right", Box::new(SplitRight))
                                    .menu("Split down", Box::new(SplitDown))
                                    .separator()
                                    .menu("Close pane", Box::new(ClosePane))
                            }),
                    )
                    .child(
                        icon_button("toggle-sidebar", IconName::PanelLeft)
                            .tooltip_with_action(
                                if self.sidebar_open {
                                    "Hide sidebar"
                                } else {
                                    "Show sidebar"
                                },
                                &ToggleSidebar,
                                None,
                            )
                            .selected(self.sidebar_open)
                            .when(self.sidebar_open, |button| button.bg(toggled))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_sidebar(window, cx)),
                            ),
                    )
                    .child(
                        icon_button("go-back", IconName::ArrowLeft)
                            .ml_2()
                            .tooltip("Back")
                            .disabled(!can_back)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.navigate(true, window, cx)),
                            ),
                    )
                    .child(
                        icon_button("go-forward", IconName::ArrowRight)
                            .tooltip("Forward")
                            .disabled(!can_forward)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.navigate(false, window, cx)),
                            ),
                    )
                    .child(
                        h_flex()
                            .ml_2()
                            .h_full()
                            .min_w_0()
                            .overflow_hidden()
                            .children(tabs),
                    )
                    .child(
                        icon_button("new-tab", IconName::Plus)
                            .tooltip_with_action("New tab", &NewTab, None)
                            .disabled(no_worktree)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.new_tab_dialog(window, cx)),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        icon_button("toggle-files", IconName::PanelRight)
                            .mr_2()
                            .tooltip_with_action(
                                if files_open {
                                    "Hide files panel"
                                } else {
                                    "Show files panel"
                                },
                                &ToggleFiles,
                                None,
                            )
                            .disabled(no_worktree)
                            .selected(files_open)
                            .when(files_open, |button| button.bg(toggled))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_files(window, cx)),
                            ),
                    ),
            )
    }
}
