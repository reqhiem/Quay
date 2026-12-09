use std::any::Any;

use super::pane::PaneView;
use super::*;
use crate::agent::session_title;
use crate::path_drop::{self, DraggedPath, path_text};

impl Workspace {
    pub(super) fn worktree_name(&self, worktree: &Location, cx: &App) -> String {
        let path = &worktree.path;
        match self.sidebar.read(cx).worktree(worktree) {
            Some(w) => w
                .branch
                .clone()
                .unwrap_or_else(|| w.head.chars().take(7).collect()),
            None => path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned(),
        }
    }

    pub(super) fn pane_header(
        &self,
        id: PaneId,
        pane: &Pane,
        focused: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let agent = pane.launch.agent;
        let worktree = self.worktree_name(
            &Location {
                host: pane.launch.location.host.clone(),
                path: pane.launch.path.clone(),
            },
            cx,
        );
        let action = |id: (&'static str, PaneId), icon: IconName| {
            Button::new(id).icon(icon).ghost().xsmall().flex_shrink_0()
        };
        let waiting = pane.waiting(window, cx);
        let status = match pane.exited {
            None if waiting => theme.warning,
            None => theme.success,
            Some(Some(0)) => theme.muted_foreground,
            Some(_) => theme.danger,
        };
        let name = match &pane.view {
            PaneView::Terminal(view) if agent != Agent::Shell => view
                .read(cx)
                .title()
                .and_then(|title| session_title(&title)),
            _ => None,
        };
        let name = header_title(
            ("pane-title", id),
            name.unwrap_or_else(|| agent.label().to_owned()),
        );
        header_bar(agent, name, status, focused, cx)
            .when(waiting, |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_color(status)
                        .child("· needs input"),
                )
            })
            .when(pane.exited.is_some(), |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_color(status)
                        .child("· exited"),
                )
            })
            .child(
                Icon::new(IconName::GitBranch)
                    .size_3p5()
                    .flex_shrink_0()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(30.))
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child(worktree),
            )
            .when(focused, |row| {
                row.child(
                    action(("split-right", id), IconName::Columns2)
                        .tooltip_with_action("Split right", &SplitRight, None)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.split_shell(Axis::Horizontal, window, cx)
                        })),
                )
                .child(
                    action(("split-down", id), IconName::Rows2)
                        .tooltip_with_action("Split down", &SplitDown, None)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.split_shell(Axis::Vertical, window, cx)
                        })),
                )
            })
            .child(
                action(("close-pane", id), IconName::Close)
                    .tooltip_with_action("Close pane", &ClosePane, None)
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.close_pane(id, window, cx)),
                    ),
            )
    }

    /// Figma's Enter-to-restart is a button here because the dead terminal still takes the keys.
    pub(super) fn exit_callout(&self, id: PaneId, code: Option<i32>, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let message = match code {
            Some(code) => format!("Process exited with code {code}. Ctrl+Shift+W closes the pane."),
            None => "Process exited. Ctrl+Shift+W closes the pane.".into(),
        };
        h_flex()
            .flex_shrink_0()
            .m_3()
            .px_2p5()
            .py_2()
            .gap_2()
            .rounded(theme.radius)
            .bg(theme.danger.opacity(0.12))
            .text_size(rems(0.8125))
            .child(
                Icon::new(IconName::TriangleAlert)
                    .size_4()
                    .text_color(theme.danger),
            )
            .child(div().flex_1().min_w_0().child(message))
            .child(
                Button::new(("restart-pane", id))
                    .icon(IconName::RotateCcw)
                    .label("Restart")
                    .outline()
                    .small()
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.restart_pane(id, window, cx)),
                    ),
            )
    }

    pub(super) fn render_layout(
        &self,
        tab: &PaneTab,
        layout: &Layout,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        match layout {
            Layout::Pane(id) => {
                let pane = &tab.panes[id];
                let handle = pane.view.focus_handle(cx);
                // Only a split needs to show which pane has focus; every pane keeps the
                // border so focusing one doesn't shift the grid.
                let marked = tab.panes.len() > 1 && tab.focused == *id;
                let host = pane.launch.location.host.clone();
                let root = pane.launch.path.clone();
                let terminal = match &pane.view {
                    PaneView::Terminal(view) => Some(view.clone()),
                    PaneView::Team(_) => None,
                };
                let primary = cx.theme().primary;
                let is_terminal = terminal.is_some();
                let accepts = move |dragged: &dyn Any, _: &mut Window, _: &mut App| {
                    path_drop::accepts(dragged, &host)
                };
                // The terminal has no click handling of its own, so clicking a pane focuses it here,
                // unless a team inside already focused the teammate under the click.
                v_flex()
                    .relative()
                    .size_full()
                    .border_1()
                    .border_color(if marked { primary } else { transparent_black() })
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        if !handle.contains_focused(window, cx) {
                            window.focus(&handle, cx)
                        }
                    })
                    .when_some(terminal, |pane, terminal| {
                        let (files, view) = (terminal.clone(), terminal.clone());
                        let (files_focus, view_focus) =
                            (terminal.focus_handle(cx), terminal.focus_handle(cx));
                        pane.can_drop(accepts.clone())
                            .drag_over::<DraggedPath>(move |s, _, _, _| s.border_color(primary))
                            .drag_over::<ExternalPaths>(move |s, _, _, _| s.border_color(primary))
                            .on_drop::<DraggedPath>({
                                let root = root.clone();
                                move |dragged, window, cx| {
                                    let text = path_text([dragged.0.path.as_path()], &root);
                                    window.focus(&files_focus, cx);
                                    files.update(cx, |term, cx| term.paste_text(&text, cx));
                                }
                            })
                            .on_drop::<ExternalPaths>(move |dropped, window, cx| {
                                let text =
                                    path_text(dropped.paths().iter().map(|p| p.as_path()), &root);
                                if !text.is_empty() {
                                    window.focus(&view_focus, cx);
                                    view.update(cx, |term, cx| term.paste_text(&text, cx));
                                }
                            })
                    })
                    .child(self.pane_header(*id, pane, tab.focused == *id, window, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .when(pane.exited.is_some(), |term| term.opacity(0.6))
                            .child(pane.view.element()),
                    )
                    .when_some(pane.exited, |pane, code| {
                        pane.child(self.exit_callout(*id, code, cx))
                    })
                    .when(is_terminal, |pane| {
                        pane.child(
                            div()
                                .absolute()
                                .inset_0()
                                .can_drop(accepts)
                                .drag_over::<DraggedPath>(move |s, _, _, _| {
                                    s.bg(primary.opacity(0.16))
                                })
                                .drag_over::<ExternalPaths>(move |s, _, _, _| {
                                    s.bg(primary.opacity(0.16))
                                }),
                        )
                    })
                    .into_any_element()
            }
            Layout::Split { id, axis, a, b } => h_resizable(("split", *id))
                .with_state(&tab.splits[id])
                .axis(*axis)
                .child(resizable_panel().child(self.render_layout(tab, a, window, cx)))
                .child(resizable_panel().child(self.render_layout(tab, b, window, cx)))
                .into_any_element(),
        }
    }
}

pub(crate) const HEADER_HEIGHT: Rems = rems(1.875);

pub(crate) fn header_bar(
    agent: Agent,
    name: impl IntoElement,
    status: Hsla,
    focused: bool,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    h_flex()
        .h(HEADER_HEIGHT)
        .flex_shrink_0()
        .px_2()
        .gap_1p5()
        .border_b_1()
        .border_color(theme.border)
        .bg(if focused {
            theme.secondary
        } else {
            theme.tab_bar
        })
        .text_xs()
        .child(agent_tile(agent, cx))
        .child(
            div()
                .size(rems(0.4375))
                .flex_shrink_0()
                .rounded_full()
                .bg(status),
        )
        .child(name)
}

/// Truncated to one line, with the whole name in a tooltip.
pub(crate) fn header_title(id: impl Into<ElementId>, name: String) -> impl IntoElement {
    let tip = name.clone();
    div()
        .id(id)
        .aria_label(name.clone())
        .min_w_0()
        .truncate()
        .child(name)
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
}

pub(crate) fn agent_tile(agent: Agent, cx: &App) -> Div {
    h_flex()
        .size_4()
        .flex_shrink_0()
        .justify_center()
        .rounded_sm()
        .bg(cx.theme().list_hover)
        .child(
            Icon::empty()
                .path(agent.icon_path())
                .size_3()
                .text_color(agent.tint(cx)),
        )
}
