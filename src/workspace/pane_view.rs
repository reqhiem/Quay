use std::any::Any;

use super::pane::PaneView;
use super::*;
use crate::agent::session_title;
use crate::path_drop::{self, DraggedPath, path_text};
use crate::settings::{Appearance, UsageLabel};
use crate::usage::stats::Total;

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
        let host = &pane.launch.location.host;
        let worktree = self.worktree_name(
            &Location {
                host: host.clone(),
                path: pane.launch.path.clone(),
            },
            cx,
        );
        let action = |id: (&'static str, PaneId), icon: IconName| {
            Button::new(id).icon(icon).ghost().xsmall().flex_shrink_0()
        };
        let waiting = pane.waiting(window, cx);
        let state = pane_state(agent, pane.exited, waiting);
        let (dot, word) = state.look(cx);
        let name = match (&pane.view, &pane.mate) {
            (_, Some(mate)) => {
                let team = mate.team.read(cx);
                team.name(mate.id).unwrap_or("Teammate").to_owned()
            }
            // Claude's own name for the lead until the session has one.
            (PaneView::Team(team), _) => {
                (team.read(cx).lead_title()).unwrap_or_else(|| "team-lead".into())
            }
            _ => pane_name(pane, cx),
        };
        let counts = cx.global::<Appearance>().usage;
        let total = pane.usage.as_ref().map(|u| &u.total);
        // A team's total spans its sessions, and a context share belongs to one.
        let context = (pane.usage.as_ref())
            .and_then(|u| u.context)
            .filter(|_| !matches!(pane.view, PaneView::Team(_)));
        let usage = |ctx_only| pane_usage(total, context, counts, ctx_only);
        let host_label = host.label();

        let sans = theme.font_family.clone();
        let mono = theme.mono_font_family.clone();
        // The row's constants are in 16 px rems: scale what is measured to match them.
        let unit = f32::from(window.rem_size()) / 16.;
        let width = |text: &str, family: &SharedString| text_width(window, text, family) / unit;
        let actions = if focused { 3. } else { 1. };
        let fixed = row_width(
            [16., 7., width(&name, &sans)]
                .into_iter()
                .chain(word.map(|(word, _)| width(word, &sans)))
                .chain(std::iter::repeat_n(ACTION, actions as usize)),
        );
        let fit = fit(
            self.header_widths
                .get(&id)
                .map_or(f32::INFINITY, |w| f32::from(*w) / unit),
            fixed,
            width(&host_label, &sans),
            [width(&usage(false), &mono), width(&usage(true), &mono)],
        );
        let this = cx.weak_entity();
        let measure = canvas(
            |_, _, _| {},
            move |bounds, (), window, cx| {
                let width = bounds.size.width;
                let changed = this
                    .update(cx, |this, _| {
                        this.header_widths.insert(id, width) != Some(width)
                    })
                    .unwrap_or(false);
                if changed {
                    // Notifying while painting draws no further frame, so notify on the next.
                    let this = this.clone();
                    window.on_next_frame(move |_, cx| {
                        let _ = this.update(cx, |_, cx| cx.notify());
                    });
                }
            },
        )
        .absolute()
        .size_full();

        let muted = theme.muted_foreground;
        let title = header_title(("pane-title", id), name)
            .when(state == PaneState::Idle, |title| title.text_color(muted));
        header_frame(focused, cx)
            .child(measure)
            .child(agent_tile(agent, cx))
            .child(header_dot(dot, state == PaneState::Idle))
            .child(title)
            .children(word.map(|(word, color)| {
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_color(color)
                    .child(word)
            }))
            .when(fit.place, |row| {
                let icon = match host {
                    Host::Local => IconName::Laptop,
                    Host::Ssh(_) => IconName::Server,
                };
                row.child(
                    div()
                        .id(("pane-host", id))
                        .flex_shrink_0()
                        .child(Icon::new(icon).size_3p5().text_color(muted))
                        .tooltip({
                            let tip = host.tooltip(None);
                            move |window, cx| Tooltip::new(tip.clone()).build(window, cx)
                        }),
                )
                .when(fit.host, |row| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_color(muted)
                            .child(host_label.clone()),
                    )
                })
                .child(
                    Icon::new(IconName::GitBranch)
                        .size_3p5()
                        .flex_shrink_0()
                        .text_color(muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(MIN_WORKTREE))
                        .truncate()
                        .font_family(mono.clone())
                        .text_color(muted)
                        .child(worktree),
                )
            })
            .when(!fit.place, |row| row.child(div().flex_1()))
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .font_family(mono)
                    .text_color(muted)
                    .child(usage(!fit.usage)),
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
    /// A teammate has none: only its lead starts it.
    pub(super) fn exit_callout(
        &self,
        id: PaneId,
        code: Option<i32>,
        restarts: bool,
        cx: &Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let message = match code {
            Some(code) => format!("Process exited with code {code}. Ctrl+Shift+W closes the pane."),
            None => "Process exited. Ctrl+Shift+W closes the pane.".into(),
        };
        let (tone, icon) = match code {
            Some(0) => (theme.info, IconName::Info),
            _ => (theme.danger, IconName::TriangleAlert),
        };
        h_flex()
            .flex_shrink_0()
            .m_3()
            .px_2p5()
            .py_2()
            .gap_2()
            .rounded(theme.radius)
            .bg(tone.opacity(0.12))
            .text_size(rems(0.8125))
            .child(Icon::new(icon).size_4().text_color(tone))
            .child(div().flex_1().min_w_0().child(message))
            .when(restarts, |callout| {
                callout.child(
                    Button::new(("restart-pane", id))
                        .icon(IconName::RotateCcw)
                        .label("Restart")
                        .outline()
                        .small()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.restart_pane(id, window, cx)
                        })),
                )
            })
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
                let terminal = pane.view.terminal(cx);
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
                    .when_some(pane.exited, |p, code| {
                        p.child(self.exit_callout(*id, code, pane.mate.is_none(), cx))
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

fn header_frame(focused: bool, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .relative()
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
}

/// A ring instead of a dot where nothing runs yet.
fn header_dot(color: Hsla, hollow: bool) -> Div {
    let dot = div().size(rems(0.4375)).flex_shrink_0().rounded_full();
    if hollow {
        dot.border_1().border_color(color)
    } else {
        dot.bg(color)
    }
}

/// Truncated to one line, with the whole name in a tooltip.
fn header_title(id: impl Into<ElementId>, name: String) -> Stateful<Div> {
    let tip = name.clone();
    div()
        .id(id)
        .aria_label(name.clone())
        .min_w_0()
        .truncate()
        .child(name)
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum PaneState {
    Live,
    NeedsInput,
    /// A shell, which has nothing to report.
    Idle,
    /// Code 0: only a shell gets here, as an agent that exits 0 becomes one.
    Exited,
    /// A failing code, a signal or a start that failed.
    Error,
}

/// The pane's session title, else its product name.
pub(super) fn pane_name(pane: &Pane, cx: &App) -> String {
    let agent = pane.launch.agent;
    match &pane.view {
        PaneView::Terminal(view) if agent != Agent::Shell => view
            .read(cx)
            .title()
            .and_then(|title| session_title(&title)),
        PaneView::Team(team) => team.read(cx).lead_title(),
        PaneView::Terminal(_) => None,
    }
    .unwrap_or_else(|| agent.label().to_owned())
}

pub(super) fn pane_state(agent: Agent, exited: Option<Option<i32>>, waiting: bool) -> PaneState {
    match exited {
        Some(Some(0)) => PaneState::Exited,
        Some(_) => PaneState::Error,
        None if waiting => PaneState::NeedsInput,
        None if agent == Agent::Shell => PaneState::Idle,
        None => PaneState::Live,
    }
}

impl PaneState {
    /// The dot's colour, and the status word with its colour.
    fn look(self, cx: &App) -> (Hsla, Option<(&'static str, Hsla)>) {
        let theme = cx.theme();
        match self {
            PaneState::Live => (theme.success, None),
            PaneState::NeedsInput => (theme.warning, Some(("· needs input", theme.warning))),
            PaneState::Idle => (theme.muted_foreground, None),
            PaneState::Exited => (
                theme.muted_foreground,
                Some(("· exited", theme.muted_foreground)),
            ),
            PaneState::Error => (theme.danger, Some(("· error", theme.danger))),
        }
    }
}

/// "48.2k · ctx 31%" (the count follows the status bar's tokens-or-cost setting), or "—" where
/// nothing reads the pane's usage; `ctx_only` drops the count where there is a share.
pub(super) fn pane_usage(
    total: Option<&Total>,
    context: Option<f32>,
    counts: UsageLabel,
    ctx_only: bool,
) -> String {
    let Some(total) = total else {
        return "—".into();
    };
    let count = match counts {
        UsageLabel::Tokens => crate::usage::short(total.tokens.total()),
        UsageLabel::Cost => total.cost.to_string(),
    };
    match context.map(|c| format!("ctx {:.0}%", c * 100.0)) {
        Some(context) if ctx_only => context,
        Some(context) => format!("{count} · {context}"),
        None => count,
    }
}

const ACTION: f32 = 20.;
const GAP: f32 = 6.;
const MIN_WORKTREE: f32 = 30.;

/// What a header shows of its optional parts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Fit {
    /// The host's name next to its icon.
    host: bool,
    /// The host icon, the branch icon and the worktree.
    place: bool,
    /// The count and the context share, not only the share.
    usage: bool,
}

/// A row of these children: the padding plus a gap between each.
fn row_width(children: impl IntoIterator<Item = f32>) -> f32 {
    let (n, sum) = children
        .into_iter()
        .fold((0, 0.), |(n, sum), w| (n + 1, sum + w));
    2. * 8. + sum + GAP * (n - 1).max(0) as f32
}

/// Out of room, a header drops the host's name, then the place, then the usage's count, and only
/// then does its title truncate: `fixed` is the row with the title whole and none of the optional
/// parts, `host` the host's name and `usage` the usage with and without the count.
pub(super) fn fit(avail: f32, fixed: f32, host: f32, usage: [f32; 2]) -> Fit {
    // Each optional child adds its width and the gap before it; the worktree shrinks to its minimum.
    let place = |host: Option<f32>| {
        let host = host.map_or(0., |w| w + GAP);
        14. + GAP + host + 14. + GAP + MIN_WORKTREE + GAP
    };
    let tiers = [
        (
            Fit {
                host: true,
                place: true,
                usage: true,
            },
            place(Some(host)),
            usage[0],
        ),
        (
            Fit {
                host: false,
                place: true,
                usage: true,
            },
            place(None),
            usage[0],
        ),
        (
            Fit {
                host: false,
                place: false,
                usage: true,
            },
            GAP,
            usage[0],
        ),
        (
            Fit {
                host: false,
                place: false,
                usage: false,
            },
            GAP,
            usage[1],
        ),
    ];
    tiers
        .into_iter()
        .find(|(_, place, usage)| fixed + place + usage + GAP <= avail)
        .map_or(tiers[3].0, |(fit, ..)| fit)
}

fn text_width(window: &Window, text: &str, family: &SharedString) -> f32 {
    let run = TextRun {
        len: text.len(),
        font: font(family.clone()),
        color: transparent_black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let size = rems(0.75).to_pixels(window.rem_size());
    f32::from(
        window
            .text_system()
            .shape_line(text.to_owned().into(), size, &[run], None)
            .width,
    )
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

#[cfg(test)]
mod tests {
    // Not a glob: gpui_kit's `test` macro would shadow the std one.
    use super::{Agent, Fit, PaneState, Total, UsageLabel, fit, pane_state, pane_usage};
    use crate::usage::{Tokens, Usage};

    fn usage(input: u64, usd: Option<f64>, context: Option<f32>) -> Usage {
        Usage {
            total: Total {
                tokens: Tokens {
                    input,
                    ..Tokens::default()
                },
                cost: usd.into(),
            },
            context,
            ..Usage::default()
        }
    }

    #[test]
    fn pane_state_should_tell_exits_apart_and_leave_a_live_shell_idle() {
        let state = |agent, exited, waiting| pane_state(agent, exited, waiting);
        assert_eq!(state(Agent::Codex, None, false), PaneState::Live);
        assert_eq!(state(Agent::Codex, None, true), PaneState::NeedsInput);
        assert_eq!(state(Agent::Shell, None, false), PaneState::Idle);
        assert_eq!(state(Agent::Shell, None, true), PaneState::NeedsInput);
        assert_eq!(state(Agent::Shell, Some(Some(0)), false), PaneState::Exited);
        assert_eq!(state(Agent::Codex, Some(Some(1)), false), PaneState::Error);
        assert_eq!(state(Agent::Codex, Some(None), false), PaneState::Error);
    }

    #[test]
    fn pane_usage_should_follow_the_setting_and_dash_what_nothing_reads() {
        let full = usage(48_200, Some(1.84), Some(0.31));
        let pane_usage = |u: Option<&Usage>, counts, ctx_only| {
            pane_usage(
                u.map(|u| &u.total),
                u.and_then(|u| u.context),
                counts,
                ctx_only,
            )
        };
        assert_eq!(pane_usage(None, UsageLabel::Tokens, false), "—");
        assert_eq!(
            pane_usage(Some(&full), UsageLabel::Tokens, false),
            "48k · ctx 31%"
        );
        assert_eq!(
            pane_usage(Some(&full), UsageLabel::Cost, false),
            "$1.84 · ctx 31%"
        );
        assert_eq!(pane_usage(Some(&full), UsageLabel::Tokens, true), "ctx 31%");
    }

    #[test]
    fn pane_usage_should_keep_the_count_without_a_context_share() {
        let none = usage(900, None, None);
        assert_eq!(
            pane_usage(Some(&none.total), None, UsageLabel::Tokens, true),
            "900"
        );
    }

    #[test]
    fn fit_should_give_up_the_host_then_the_place_then_the_count() {
        // Fixed 150, host 40, usage 90 or 50: the worktree at 30 px.
        let fit = |avail| fit(avail, 150., 40., [90., 50.]);
        let all = |host, place, usage| Fit { host, place, usage };
        assert_eq!(fit(f32::INFINITY), all(true, true, true));
        assert_eq!(fit(368.), all(true, true, true));
        assert_eq!(fit(367.), all(false, true, true));
        assert_eq!(fit(322.), all(false, true, true));
        assert_eq!(fit(321.), all(false, false, true));
        assert_eq!(fit(252.), all(false, false, true));
        assert_eq!(fit(251.), all(false, false, false));
        assert_eq!(fit(212.), all(false, false, false));
        assert_eq!(fit(0.), all(false, false, false));
    }
}
