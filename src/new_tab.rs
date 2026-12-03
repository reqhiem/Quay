use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::{ActiveTheme as _, Icon, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::{self, Agent, Session};
use crate::project::{Host, Location};
use crate::theme::palette;

/// What the dialog asks the workspace to open.
pub struct Launch {
    pub location: Location,
    /// A path on `location`'s host.
    pub path: PathBuf,
    pub agent: Agent,
    pub yolo: bool,
}

impl Launch {
    /// The argv for `TerminalView::new`; `None` runs the local `$SHELL`.
    pub fn command(&self, session: Option<Session>) -> Option<Vec<String>> {
        self.agent
            .command(&self.location, &self.path, session, self.yolo)
    }

    /// The local directory for `TerminalView::new`: `path` itself only exists locally,
    /// so a remote launch starts in the home directory and `cd`s over ssh.
    pub fn cwd(&self) -> PathBuf {
        match self.location.host {
            Host::Local => self.path.clone(),
            Host::Ssh(_) => std::env::var_os("HOME").map_or("/".into(), Into::into),
        }
    }
}

type OnLaunch = Rc<dyn Fn(Launch, &mut Window, &mut App)>;

/// Looks up the agents' programs on a location, like [`agent::look_up`]: the output for
/// [`agent::not_found`], or `None` when it didn't finish.
type Lookup = Arc<dyn Fn(&Location) -> Option<String> + Send + Sync>;

/// Opens the new-tab dialog for `worktree`, titled "New tab in {name} · {host}" (no host when
/// local). `lookup` runs on a background task on open and when the user presses R; an agent it
/// doesn't clearly report missing stays enabled.
/// Enter or "Open tab" closes the dialog, then calls `on_launch`.
pub fn open(
    window: &mut Window,
    cx: &mut App,
    name: SharedString,
    host: Option<SharedString>,
    worktree: Location,
    lookup: impl Fn(&Location) -> Option<String> + Send + Sync + 'static,
    on_launch: impl Fn(Launch, &mut Window, &mut App) + 'static,
) {
    let title: SharedString = format!("New tab in {name}").into();
    let host: Option<SharedString> = host.map(|host| format!(" · {host}").into());
    let view = cx.new(|cx| NewTab::new(worktree, Arc::new(lookup), Rc::new(on_launch), window, cx));
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if initial_focus.replace(false) {
            let focus = view.read(cx).focus.clone();
            focus.focus(window, cx);
        }
        let ok = view.clone();
        dialog
            .w(rems(37.5).to_pixels(window.rem_size()))
            .close_button(false)
            .title(
                h_flex()
                    .gap_2()
                    .child(
                        h_flex().flex_1().child(title.clone()).children(
                            host.clone().map(|host| {
                                div().text_color(cx.theme().muted_foreground).child(host)
                            }),
                        ),
                    )
                    .child(kbd("escape")),
            )
            // `launch` closes the dialog itself, so the dialog must not also close.
            .on_ok(move |_, window, cx| {
                ok.update(cx, |this, cx| this.launch(window, cx));
                false
            })
            .child(view.clone())
            .footer(
                h_flex()
                    .gap_2()
                    .pb_1()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(if view.read(cx).shell() {
                                "↑↓ choose · 1–5 pick"
                            } else {
                                "↑↓ choose · 1–5 pick · N ask"
                            }),
                    )
                    .child(
                        Button::new("cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("open")
                            .primary()
                            .label("Open tab")
                            .child(enter_hint(cx))
                            .tooltip("Enter")
                            .on_click({
                                let view = view.clone();
                                move |_, window, cx| {
                                    view.update(cx, |this, cx| this.launch(window, cx));
                                }
                            }),
                    ),
            )
    });
}

fn kbd(key: &str) -> Kbd {
    Kbd::new(Keystroke {
        modifiers: Modifiers::default(),
        key: key.into(),
        key_char: None,
    })
    .outline()
}

pub(crate) fn enter_hint(cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .debug_selector(|| "kbd:enter".into())
        .flex_shrink_0()
        .py_0p5()
        .px_1()
        .border_1()
        .border_color(theme.border)
        .bg(theme.tokens.background)
        .rounded(theme.radius.half())
        .text_color(theme.muted_foreground)
        .child(Icon::new(IconName::CornerDownLeft).size_3())
}

/// The next enabled agent from `from` in direction `step`, or `from` when there is none.
fn step(enabled: &[bool; 5], from: usize, step: isize) -> usize {
    let mut i = from;
    loop {
        i = match i.checked_add_signed(step) {
            Some(i) if i < enabled.len() => i,
            _ => return from,
        };
        if enabled[i] {
            return i;
        }
    }
}

/// The enabled agent a digit key picks.
fn pick(enabled: &[bool; 5], key: &str) -> Option<usize> {
    let i = key.parse::<usize>().ok()?.checked_sub(1)?;
    enabled.get(i).copied().unwrap_or(false).then_some(i)
}

struct NewTab {
    /// The worktree the tab opens in; its host decides what's missing.
    worktree: Location,
    agent: usize,
    ask_permission: bool,
    notes: [Option<SharedString>; 5],
    no_tmux: bool,
    lookup: Lookup,
    /// The running lookup; replacing or dropping it drops its answer.
    check: Task<()>,
    on_launch: OnLaunch,
    focus: FocusHandle,
}

impl NewTab {
    fn new(
        worktree: Location,
        lookup: Lookup,
        on_launch: OnLaunch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            worktree,
            agent: 0,
            ask_permission: false,
            notes: Default::default(),
            no_tmux: false,
            lookup,
            check: Task::ready(()),
            on_launch,
            focus: cx.focus_handle(),
        };
        this.recheck(window, cx);
        this
    }

    fn host_name(&self) -> String {
        match &self.worktree.host {
            Host::Local => "this machine".into(),
            Host::Ssh(dest) => dest.clone(),
        }
    }

    fn shell(&self) -> bool {
        Agent::ALL[self.agent] == Agent::Shell
    }

    /// Shell hides the checkbox, so focus on it falls back to the dialog.
    fn leave_checkbox(&self, window: &mut Window, cx: &mut App) {
        if self.shell() && self.focus.contains_focused(window, cx) {
            self.focus.focus(window, cx);
        }
    }

    fn enabled(&self) -> [bool; 5] {
        self.notes.each_ref().map(Option::is_none)
    }

    /// Starts the lookup again; the rows keep the last answer until it answers.
    fn recheck(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (lookup, worktree) = (self.lookup.clone(), self.worktree.clone());
        let out = cx.background_spawn(async move { lookup(&worktree) });
        self.check = cx.spawn_in(window, async move |this, cx| {
            let out = out.await;
            this.update_in(cx, |this, window, cx| {
                this.answered(out.as_deref(), window, cx)
            })
            .ok();
        });
    }

    /// Disables what the lookup reports missing, and moves off an agent that is now unavailable.
    fn answered(&mut self, out: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        let missing = out.and_then(agent::not_found).unwrap_or_default();
        let host = self.host_name();
        self.no_tmux = missing.contains(&"tmux");
        self.notes = Agent::ALL.map(|agent| {
            let program = match agent {
                Agent::Shell => return None,
                Agent::ClaudeTeams if !missing.contains(&"claude") => "tmux",
                agent => agent.program(),
            };
            missing
                .contains(&program)
                .then(|| format!("{program} not found on {host}").into())
        });
        let enabled = self.enabled();
        if !enabled[self.agent] {
            self.agent = enabled
                .iter()
                .position(|on| *on)
                .unwrap_or(Agent::ALL.len() - 1);
        }
        self.leave_checkbox(window, cx);
        cx.notify();
    }

    /// Calls `on_launch` unless the chosen agent is unavailable; true when it did.
    fn launch(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.notes[self.agent].is_some() {
            return false;
        }
        let launch = Launch {
            location: self.worktree.clone(),
            path: self.worktree.path.clone(),
            agent: Agent::ALL[self.agent],
            yolo: !self.ask_permission,
        };
        // Close first: closing hands focus back to the old pane, and `on_launch` focuses the new one.
        window.close_dialog(cx);
        (self.on_launch)(launch, window, cx);
        true
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if event.keystroke.modifiers.modified() {
            return;
        }
        let enabled = self.enabled();
        match key {
            "up" => self.agent = step(&enabled, self.agent, -1),
            "down" => self.agent = step(&enabled, self.agent, 1),
            // A held R would start a login shell per repeat.
            "r" if !event.is_held => self.recheck(window, cx),
            "n" if !self.shell() => self.ask_permission = !self.ask_permission,
            _ => match pick(&enabled, key) {
                Some(i) => self.agent = i,
                None => return,
            },
        }
        self.leave_checkbox(window, cx);
        cx.notify();
    }

    fn option(&self, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let agent = Agent::ALL[i];
        let note = self.notes[i].clone();
        let off = note.is_some();
        let (text, muted) = if off {
            let subtle = rgb(palette().text_subtle).into();
            (subtle, subtle)
        } else {
            (theme.foreground, theme.muted_foreground)
        };
        h_flex()
            .id(("agent", i))
            .role(Role::RadioButton)
            .aria_label(agent.label())
            .when_some(note.clone(), |row, note| row.aria_description(note))
            .h_9()
            .w_full()
            .px_2p5()
            .gap_2p5()
            .items_center()
            .rounded_md()
            .border_1()
            .border_color(transparent_black())
            .when(i == self.agent, |row| {
                row.bg(theme.list_active).border_color(theme.ring)
            })
            .when(!off, |row| {
                row.cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.agent = i;
                        this.leave_checkbox(window, cx);
                        cx.notify();
                    }))
            })
            .child(
                Icon::empty()
                    .path(agent.icon_path())
                    .size_4()
                    .text_color(if off { muted } else { agent.tint(cx) }),
            )
            .child(
                div()
                    .text_size(rems(0.8125))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text)
                    .child(agent.label()),
            )
            .child(
                div()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(muted)
                    .child(agent.program()),
            )
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .text_right()
                    .text_color(if off { theme.warning } else { muted })
                    .child(note.unwrap_or_else(|| tip(agent).into())),
            )
            .child(div().when(off, |d| d.opacity(0.5)).child(kbd(DIGITS[i])))
            .into_any_element()
    }
}

const DIGITS: [&str; 5] = ["1", "2", "3", "4", "5"];

fn tip(agent: Agent) -> &'static str {
    match agent {
        Agent::ClaudeTeams => "tmux · one pane per teammate",
        Agent::Antigravity => "token usage unavailable",
        _ => "",
    }
}

impl Render for NewTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = (0..Agent::ALL.len()).map(|i| self.option(i, cx)).collect();
        let theme = cx.theme();
        let shell = self.shell();
        let on_host = self.host_name();
        v_flex()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event, window, cx| this.key(event, window, cx)))
            .gap_3()
            .py_2()
            .child(v_flex().children(rows))
            .when(self.no_tmux, |col| {
                col.child(
                    h_flex()
                        .debug_selector(|| "tmux-callout".into())
                        .gap_2()
                        .items_start()
                        .px_2p5()
                        .py_2()
                        .rounded_md()
                        .bg(theme.info.opacity(0.2))
                        .text_size(rems(0.8125))
                        .child(Icon::new(IconName::Info).size_4())
                        .child(div().flex_1().child(format!(
                            "Teams opens one tmux pane per teammate. Install tmux on {on_host}, then press R to recheck."
                        ))),
                )
            })
            .child(
                // Fixed so Shell, which builds neither child, keeps the dialog's height.
                v_flex()
                    .debug_selector(|| "ask-band".into())
                    .h(rems(2.625))
                    .items_start()
                    .pl(rems(0.6875))
                    .gap_1()
                    .when(!shell, |band| {
                        band.child(
                            Checkbox::new("normal-mode")
                                .label("Ask before each action")
                                .checked(self.ask_permission)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.ask_permission = *checked;
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .debug_selector(|| "ask-helper".into())
                                .pl_6()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("When off, the agent runs commands and edits files without asking."),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, EmptyView, Entity, MouseButton, TestAppContext,
        VisualTestContext, point, px,
    };

    use super::{NewTab, open, pick, step};
    use crate::agent::Agent;
    use crate::project::{Host, Location};
    use crate::settings::{Appearance, InterfaceSize};
    use crate::theme;

    const ASK: &str = "Ask before each action";

    /// What the lookup answers; `None` until set.
    type Answer = Arc<Mutex<Option<String>>>;

    /// A lookup's output that finds every program but `missing`.
    fn found_all_but(missing: &[&str]) -> Option<String> {
        let found = ["tmux", "sh", "claude", "codex", "agy", "end"];
        let found = found.iter().filter(|program| !missing.contains(program));
        Some(
            found
                .map(|program| format!("quay-lookup:{program}\n"))
                .collect(),
        )
    }

    fn answer(answer: &Answer, out: Option<String>) {
        *answer.lock().unwrap() = out;
    }

    /// Mounts the dialog's body as the window, focused, once the first lookup has answered.
    fn mount(answer: Answer, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<NewTab>) {
        cx.update(gpui_kit::init);
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                let worktree = Location {
                    host: Host::Local,
                    path: "/w".into(),
                };
                let lookup = Arc::new(move |_: &Location| answer.lock().unwrap().clone());
                cx.new(|cx| NewTab::new(worktree, lookup, Rc::new(|_, _, _| {}), window, cx))
            })
            .unwrap()
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| {
            let focus = view.read(cx).focus.clone();
            focus.focus(window, cx);
            window.render_frame(cx);
        })
        .unwrap();
        (window, view)
    }

    fn state(view: &Entity<NewTab>, cx: &mut TestAppContext) -> (Agent, bool) {
        view.read_with(cx, |view, _| (Agent::ALL[view.agent], view.ask_permission))
    }

    fn checkbox_focused(
        window: AnyWindowHandle,
        view: &Entity<NewTab>,
        cx: &mut TestAppContext,
    ) -> bool {
        cx.update_window(window, |_, window, cx| {
            let focus = &view.read(cx).focus;
            focus.contains_focused(window, cx) && !focus.is_focused(window)
        })
        .unwrap()
    }

    #[gpui_kit::test]
    fn n_should_do_nothing_on_shell(cx: &mut TestAppContext) {
        let (window, view) = mount(Answer::default(), cx);
        cx.simulate_keystrokes(window, "5 n");
        assert_eq!(state(&view, cx), (Agent::Shell, false));
    }

    #[gpui_kit::test]
    fn ask_should_be_kept_across_shell(cx: &mut TestAppContext) {
        let (window, view) = mount(Answer::default(), cx);
        cx.simulate_keystrokes(window, "n 5 3");
        assert_eq!(state(&view, cx), (Agent::Codex, true));
    }

    #[gpui_kit::test]
    fn shell_should_not_build_the_checkbox(cx: &mut TestAppContext) {
        let (window, view) = mount(Answer::default(), cx);
        let box_at = cx
            .update_window(window, |_, window, _| {
                window.find_by_label(ASK).bounds().center()
            })
            .unwrap();
        let mut built = Vec::new();
        for key in ["5", "1", "5"] {
            cx.simulate_keystrokes(window, key);
            built.push(
                cx.update_window(window, |_, window, _| {
                    window.try_find_by_label(ASK).is_some()
                })
                .unwrap(),
            );
        }
        cx.update_window(window, |_, window, cx| {
            window.pointer_down(box_at, MouseButton::Left, cx);
            window.pointer_up(box_at, MouseButton::Left, cx);
        })
        .unwrap();
        cx.simulate_keystrokes(window, "tab");
        assert_eq!(
            (built, state(&view, cx), checkbox_focused(window, &view, cx)),
            (vec![false, true, false], (Agent::Shell, false), false)
        );
    }

    #[gpui_kit::test]
    fn the_band_should_keep_its_height_on_shell_and_scale_with_the_interface(
        cx: &mut TestAppContext,
    ) {
        let (window, _) = mount(Answer::default(), cx);
        let mut heights = Vec::new();
        for size in InterfaceSize::ALL {
            cx.update(|cx| {
                theme::apply(
                    Appearance {
                        size,
                        ..Default::default()
                    },
                    cx,
                )
            });
            cx.simulate_keystrokes(window, "1");
            let mut vcx = VisualTestContext::from_window(window, cx);
            let agent = vcx.debug_bounds("ask-band").unwrap();
            let helper = vcx.debug_bounds("ask-helper").unwrap();
            assert!(helper.bottom() <= agent.bottom(), "{size:?} overflows");
            cx.simulate_keystrokes(window, "5");
            let shell = VisualTestContext::from_window(window, cx).debug_bounds("ask-band");
            assert_eq!(
                shell.map(|b| b.size.height),
                Some(agent.size.height),
                "{size:?}"
            );
            heights.push(agent.size.height);
        }
        assert!(heights.is_sorted() && heights[0] < heights[2]);
    }

    #[gpui_kit::test]
    fn focus_on_the_checkbox_should_return_to_the_dialog_on_shell(cx: &mut TestAppContext) {
        let lookup = Answer::default();
        let (window, view) = mount(lookup.clone(), cx);
        let shell_row = cx
            .update_window(window, |_, window, _| {
                let checkbox = window.find_by_label(ASK).bounds();
                point(checkbox.center().x, checkbox.top() - px(24.))
            })
            .unwrap();
        let mut returned = Vec::new();

        cx.simulate_keystrokes(window, "tab");
        assert!(checkbox_focused(window, &view, cx));
        cx.simulate_keystrokes(window, "5");
        returned.push((state(&view, cx).0, checkbox_focused(window, &view, cx)));

        cx.simulate_keystrokes(window, "1 tab");
        assert!(checkbox_focused(window, &view, cx));
        cx.update_window(window, |_, window, cx| {
            window.pointer_down(shell_row, MouseButton::Left, cx);
            window.pointer_up(shell_row, MouseButton::Left, cx);
        })
        .unwrap();
        returned.push((state(&view, cx).0, checkbox_focused(window, &view, cx)));

        cx.simulate_keystrokes(window, "1 tab");
        assert!(checkbox_focused(window, &view, cx));
        answer(&lookup, found_all_but(&["claude", "codex", "agy"]));
        cx.simulate_keystrokes(window, "r");
        returned.push((state(&view, cx).0, checkbox_focused(window, &view, cx)));

        assert_eq!(returned, [(Agent::Shell, false); 3]);
    }

    #[gpui_kit::test]
    fn recheck_should_move_onto_shell_and_keep_ask(cx: &mut TestAppContext) {
        let lookup = Answer::default();
        let (window, view) = mount(lookup.clone(), cx);
        cx.simulate_keystrokes(window, "n");
        answer(&lookup, found_all_but(&["claude", "codex", "agy"]));
        cx.simulate_keystrokes(window, "r");
        cx.simulate_keystrokes(window, "1 up");
        assert_eq!(state(&view, cx), (Agent::Shell, true));
    }

    fn callout(window: AnyWindowHandle, cx: &mut TestAppContext) -> bool {
        VisualTestContext::from_window(window, cx)
            .debug_bounds("tmux-callout")
            .is_some()
    }

    #[gpui_kit::test]
    fn missing_tmux_should_show_the_callout_until_recheck(cx: &mut TestAppContext) {
        let lookup = Arc::new(Mutex::new(found_all_but(&["tmux"])));
        let (window, view) = mount(lookup.clone(), cx);
        let shown = callout(window, cx);
        let note = view.read_with(cx, |view, _| view.notes[1].clone());
        cx.simulate_keystrokes(window, "2");
        let picked = state(&view, cx).0;
        answer(&lookup, found_all_but(&[]));
        cx.simulate_keystrokes(window, "r");
        cx.simulate_keystrokes(window, "2");
        assert_eq!(
            (shown, note.as_deref(), picked),
            (
                true,
                Some("tmux not found on this machine"),
                Agent::ClaudeCode
            )
        );
        assert_eq!(
            (callout(window, cx), state(&view, cx).0),
            (false, Agent::ClaudeTeams)
        );
    }

    #[gpui_kit::test]
    fn missing_claude_should_disable_both_claude_rows_without_the_callout(cx: &mut TestAppContext) {
        let lookup = Arc::new(Mutex::new(found_all_but(&["claude"])));
        let (window, view) = mount(lookup, cx);
        let notes = view.read_with(cx, |view, _| view.notes.clone());
        let claude = Some("claude not found on this machine".into());
        assert_eq!(notes, [claude.clone(), claude, None, None, None]);
        assert_eq!(
            (callout(window, cx), state(&view, cx).0),
            (false, Agent::Codex)
        );
    }

    #[gpui_kit::test]
    fn an_unclear_answer_should_enable_every_agent(cx: &mut TestAppContext) {
        let lookup = Arc::new(Mutex::new(found_all_but(&["codex"])));
        let (window, view) = mount(lookup.clone(), cx);
        let mut disabled = Vec::new();
        let no_end = found_all_but(&["codex", "end"]);
        for out in [None, Some(String::new()), no_end] {
            answer(&lookup, found_all_but(&["codex"]));
            cx.simulate_keystrokes(window, "r");
            let before = view.read_with(cx, |view, _| view.enabled());
            answer(&lookup, out);
            cx.simulate_keystrokes(window, "r");
            disabled.push((before, view.read_with(cx, |view, _| view.enabled())));
        }
        let off = [true, true, false, true, true];
        assert_eq!(disabled, [(off, [true; 5]); 3]);
    }

    #[gpui_kit::test]
    fn enter_should_launch_from_the_open_button_and_its_hint(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(Default::default(), cx, |_, cx| cx.new(|_| EmptyView)).unwrap()
        });
        let launched = Rc::new(Cell::new(None));
        cx.update_window(window, |_, window, cx| {
            let launched = launched.clone();
            let worktree = Location {
                host: Host::Local,
                path: "/w".into(),
            };
            open(
                window,
                cx,
                "w".into(),
                None,
                worktree,
                |_| None,
                move |launch, _, _| launched.set(Some((launch.agent, launch.yolo))),
            );
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        let button = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                let button = window.find("open");
                assert_eq!(button.label(), Some("Open tab"));
                button.bounds()
            })
            .unwrap();
        let hint = VisualTestContext::from_window(window, cx).debug_bounds("kbd:enter");
        assert!(hint.is_some_and(|hint| button.contains(&hint.center())));

        cx.simulate_keystrokes(window, "n enter");
        assert_eq!(launched.get(), Some((Agent::ClaudeCode, false)));
    }

    #[test]
    fn step_should_skip_disabled_agents_and_stop_at_the_ends() {
        let enabled = [true, false, true, false, true];
        assert_eq!(step(&enabled, 0, 1), 2);
        assert_eq!(step(&enabled, 4, -1), 2);
        assert_eq!(step(&enabled, 4, 1), 4);
    }

    #[test]
    fn pick_should_ignore_disabled_and_out_of_range_keys() {
        let enabled = [true, false, true, true, true];
        assert_eq!(pick(&enabled, "3"), Some(2));
        assert_eq!(pick(&enabled, "2"), None);
        assert_eq!(pick(&enabled, "6"), None);
        assert_eq!(pick(&enabled, "0"), None);
        assert_eq!(pick(&enabled, "x"), None);
    }
}
