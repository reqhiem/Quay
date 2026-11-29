use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{ActiveTheme as _, Icon, IndexPath, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::Agent;
use crate::project::{Host, Location, Worktree};

/// What the dialog asks the workspace to open.
pub struct Launch {
    pub location: Location,
    /// A path on `location`'s host.
    pub path: PathBuf,
    pub agent: Agent,
}

impl Launch {
    /// The argv for `TerminalView::new`; `None` runs the local `$SHELL`.
    pub fn command(&self, session_id: Option<&str>) -> Option<Vec<String>> {
        self.agent.command(&self.location, &self.path, session_id)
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

/// A project's locations with their worktrees.
pub type Choices = Vec<(Location, Vec<Worktree>)>;
type OnLaunch = Rc<dyn Fn(Launch, &mut Window, &mut App)>;

/// Why `agent` cannot start on `location` (shown next to it), or `None` when it can.
pub type Missing = dyn Fn(&Location, Agent) -> Option<SharedString>;

/// Opens the new-tab dialog for `project`. `choices` are its locations with their worktrees
/// (a location without worktrees launches in its own path); the worktree at `selected`
/// starts selected. `missing` is asked per agent
/// when the location changes and when the user presses R; pass `|_, _| None` to allow all.
/// Enter or "Open tab" closes the dialog, then calls `on_launch`. `missing` runs on the UI
/// thread, so it must not block (no ssh probe); when Teams is unavailable the dialog shows a
/// tmux-specific callout, so only report tmux for that agent.
pub fn open(
    window: &mut Window,
    cx: &mut App,
    project: &str,
    choices: Choices,
    selected: &Path,
    missing: impl Fn(&Location, Agent) -> Option<SharedString> + 'static,
    on_launch: impl Fn(Launch, &mut Window, &mut App) + 'static,
) {
    if choices.is_empty() {
        return;
    }
    let title: SharedString = format!("New tab in {project}").into();
    let view = cx.new(|cx| {
        NewTab::new(
            choices,
            selected,
            Rc::new(missing),
            Rc::new(on_launch),
            window,
            cx,
        )
    });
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
                    .child(div().flex_1().child(title.clone()))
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
                            .child("↑↓ choose · 1–5 pick · Tab next field"),
                    )
                    .child(
                        Button::new("cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("open")
                            .primary()
                            .child("Open tab")
                            .child(kbd("enter"))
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

type Labels = Vec<SharedString>;

struct NewTab {
    choices: Choices,
    location: Entity<SelectState<Labels>>,
    worktree: Entity<SelectState<Labels>>,
    agent: usize,
    notes: [Option<SharedString>; 5],
    missing: Rc<Missing>,
    on_launch: OnLaunch,
    focus: FocusHandle,
    _on_location: Subscription,
}

impl NewTab {
    fn new(
        choices: Choices,
        selected: &Path,
        missing: Rc<Missing>,
        on_launch: OnLaunch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (l, w) = choices
            .iter()
            .enumerate()
            .find_map(|(l, (_, worktrees))| {
                worktrees
                    .iter()
                    .position(|wt| wt.path == selected)
                    .map(|w| (l, w))
            })
            .unwrap_or_default();
        let locations = choices.iter().map(|(l, _)| location_label(l)).collect();
        let location =
            cx.new(|cx| SelectState::new(locations, Some(IndexPath::default().row(l)), window, cx));
        let worktree = cx.new(|cx| {
            let labels = worktree_labels(&choices[l]);
            SelectState::new(labels, Some(IndexPath::default().row(w)), window, cx)
        });
        let on_location = cx.subscribe_in(
            &location,
            window,
            |this, _, _: &SelectEvent<Labels>, window, cx| {
                let labels = worktree_labels(&this.choices[this.location_ix(cx)]);
                this.worktree.update(cx, |state, cx| {
                    state.set_items(labels, window, cx);
                    state.set_selected_index(Some(IndexPath::default()), window, cx);
                });
                this.recheck(cx);
            },
        );
        let mut this = Self {
            choices,
            location,
            worktree,
            agent: 0,
            notes: Default::default(),
            missing,
            on_launch,
            focus: cx.focus_handle(),
            _on_location: on_location,
        };
        this.recheck(cx);
        this
    }

    fn location_ix(&self, cx: &App) -> usize {
        self.location
            .read(cx)
            .selected_index(cx)
            .map_or(0, |ix| ix.row)
    }

    fn enabled(&self) -> [bool; 5] {
        self.notes.each_ref().map(Option::is_none)
    }

    /// Asks `missing` again for the chosen location, and moves off an agent that is now unavailable.
    fn recheck(&mut self, cx: &mut Context<Self>) {
        let location = &self.choices[self.location_ix(cx)].0;
        self.notes = Agent::ALL.map(|agent| {
            (agent != Agent::Shell)
                .then(|| (self.missing)(location, agent))
                .flatten()
        });
        let enabled = self.enabled();
        if !enabled[self.agent] {
            self.agent = enabled
                .iter()
                .position(|on| *on)
                .unwrap_or(Agent::ALL.len() - 1);
        }
        cx.notify();
    }

    /// Calls `on_launch` unless the chosen agent is unavailable; true when it did.
    fn launch(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.notes[self.agent].is_some() {
            return false;
        }
        let (location, worktrees) = &self.choices[self.location_ix(cx)];
        let row = self
            .worktree
            .read(cx)
            .selected_index(cx)
            .map_or(0, |ix| ix.row);
        let path = worktrees
            .get(row)
            .map_or_else(|| location.path.clone(), |w| w.path.clone());
        let launch = Launch {
            location: location.clone(),
            path,
            agent: Agent::ALL[self.agent],
        };
        // Close first: closing hands focus back to the old pane, and `on_launch` focuses the new one.
        window.close_dialog(cx);
        (self.on_launch)(launch, window, cx);
        true
    }

    fn key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if event.keystroke.modifiers.modified() {
            return;
        }
        let enabled = self.enabled();
        match key {
            "up" => self.agent = step(&enabled, self.agent, -1),
            "down" => self.agent = step(&enabled, self.agent, 1),
            "r" => return self.recheck(cx),
            _ => match pick(&enabled, key) {
                Some(i) => self.agent = i,
                None => return,
            },
        }
        cx.notify();
    }

    fn option(&self, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let agent = Agent::ALL[i];
        let note = self.notes[i].clone();
        let off = note.is_some();
        let (text, muted) = if off {
            (theme.muted_foreground, theme.muted_foreground)
        } else {
            (theme.foreground, theme.muted_foreground)
        };
        h_flex()
            .id(("agent", i))
            .role(Role::RadioButton)
            .aria_label(agent.label())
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
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.agent = i;
                        cx.notify();
                    }))
            })
            .child(
                Icon::empty()
                    .path(agent.icon_path())
                    .size_4()
                    .text_color(agent.tint(cx)),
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

fn location_label(location: &Location) -> SharedString {
    let host = match &location.host {
        Host::Local => "local",
        Host::Ssh(dest) => dest,
    };
    format!("{host} · {}", location.path.display()).into()
}

/// One label per worktree, or the location's own path when it has none.
fn worktree_labels((location, worktrees): &(Location, Vec<Worktree>)) -> Labels {
    if worktrees.is_empty() {
        return vec![location.path.to_string_lossy().into_owned().into()];
    }
    worktrees
        .iter()
        .map(|w| {
            w.branch
                .clone()
                .unwrap_or_else(|| format!("detached {}", w.head.get(..7).unwrap_or(&w.head)))
                .into()
        })
        .collect()
}

impl Render for NewTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = (0..Agent::ALL.len()).map(|i| self.option(i, cx)).collect();
        let theme = cx.theme();
        let field = |label: &'static str, select: Select<Labels>| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(select)
        };
        let (location, _) = &self.choices[self.location_ix(cx)];
        let teams_missing = self.notes[Agent::ClaudeTeams as usize].is_some();
        let on_host = match &location.host {
            Host::Local => "this machine".to_string(),
            Host::Ssh(dest) => dest.clone(),
        };
        let icon = match location.host {
            Host::Local => IconName::Laptop,
            Host::Ssh(_) => IconName::Server,
        };
        v_flex()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event, _, cx| this.key(event, cx)))
            .gap_3()
            .py_2()
            .child(
                h_flex()
                    .gap_3()
                    .pb_2()
                    .items_start()
                    .child(field(
                        "Location",
                        Select::new(&self.location).icon(Icon::new(icon)),
                    ))
                    .child(field(
                        "Worktree",
                        Select::new(&self.worktree).icon(Icon::new(IconName::GitBranch)),
                    )),
            )
            .child(v_flex().children(rows))
            .when(teams_missing, |col| {
                col.child(
                    h_flex()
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
    }
}

#[cfg(test)]
mod tests {
    use super::{pick, step};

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
