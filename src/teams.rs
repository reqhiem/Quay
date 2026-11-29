//! Claude Code Teams: one tmux session in control mode, each of its panes a `TerminalView` at
//! the rectangle tmux confirmed. The lead runs in a full-height column on the left, teammates
//! in a grid on the right; each pane's header sits in the border row above it.

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::Agent;
use crate::new_tab::Launch;
use crate::terminal::{TerminalEvent, TerminalView, cell_size};
use crate::tmux::{self, Change, ControlClient, Layout, PaneId, Rect};

/// Claude rearranges panes as it spawns teammates: wait for it to settle before imposing ours.
const SETTLE: Duration = Duration::from_millis(150);

/// The control client for `launch`: a new session, unique to this tab, on Quay's tmux server.
pub fn command(launch: &Launch) -> Command {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let session = format!("quay-{}-{n}", std::process::id());
    let argv = launch
        .agent
        .tmux_control(&launch.location, &launch.path, &session);
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command
}

struct TeamPane {
    id: PaneId,
    rect: Rect,
    view: Entity<TerminalView>,
    _focus: Subscription,
}

pub struct TeamsView {
    client: Option<Arc<ControlClient>>,
    error: Option<String>,
    /// In layout order.
    panes: Vec<TeamPane>,
    /// Window order, the lead first, with each pane's title.
    titles: Vec<(PaneId, String)>,
    /// The layout tmux last confirmed.
    layout: Option<Layout>,
    /// The pane keys go to.
    focused: Option<PaneId>,
    focus: FocusHandle,
    /// The client size last declared to tmux, in cells.
    declared: Option<(u16, u16)>,
    /// The layout last sent and how many times in a row, so one tmux won't take can't loop.
    sent: Option<(String, u8)>,
    ended: bool,
    settle: Option<Task<()>>,
    _changes: Task<()>,
    _focus: Subscription,
}

impl TeamsView {
    /// `command` starts the control client, e.g. [`command`].
    pub fn new(command: Command, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // Focus given to the team goes on to the pane that had it.
        let forward = cx.on_focus(&focus, window, |this, window, cx| {
            this.focus_pane(window, cx)
        });
        let (client, error) = match ControlClient::spawn(command) {
            Ok(client) => (Some(Arc::new(client)), None),
            Err(err) => (None, Some(format!("quay: cannot start tmux: {err}"))),
        };
        let changes = match client.clone() {
            Some(client) => cx.spawn_in(window, async move |this, cx| {
                loop {
                    let changes = client.changes().await;
                    let ended =
                        this.update_in(cx, |this, window, cx| this.apply(changes, window, cx));
                    if !matches!(ended, Ok(false)) {
                        break;
                    }
                }
            }),
            None => cx.spawn(async |this, cx| {
                let _ = this.update(cx, |_, cx| cx.emit(TerminalEvent::Exited(None)));
            }),
        };
        Self {
            client,
            error,
            panes: Vec::new(),
            titles: Vec::new(),
            layout: None,
            focused: None,
            focus,
            declared: None,
            sent: None,
            ended: false,
            settle: None,
            _changes: changes,
            _focus: forward,
        }
    }

    /// Panes running in the team, the lead included.
    pub fn live_panes(&self) -> usize {
        if self.ended {
            0
        } else {
            self.panes.len().max(1)
        }
    }

    /// Applies what the client reported; `true` once the session is gone.
    fn apply(&mut self, changes: Vec<Change>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        for change in changes {
            match change {
                Change::Layout(layout) => self.set_layout(layout, window, cx),
                Change::Panes(titles) => {
                    self.titles = titles;
                    self.settle(cx);
                }
                Change::Exit => {
                    self.ended = true;
                    cx.emit(TerminalEvent::Exited(None));
                    cx.notify();
                    return true;
                }
            }
        }
        cx.notify();
        false
    }

    /// Creates views for new panes, drops those of closed ones and sizes the rest, all from the
    /// layout tmux confirmed.
    fn set_layout(&mut self, layout: Layout, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let had_focus = self.focus.contains_focused(window, cx);
        let mut old = std::mem::take(&mut self.panes);
        for (id, rect) in layout.panes() {
            let (cols, rows) = (rect.width.into(), rect.height.into());
            let pane = match old.iter().position(|p| p.id == id) {
                Some(ix) => {
                    let mut pane = old.swap_remove(ix);
                    pane.rect = rect;
                    pane.view
                        .update(cx, |view, cx| view.set_size(cols, rows, cx));
                    pane
                }
                None => {
                    let view = cx.new(|cx| {
                        TerminalView::tmux_pane(client.inbox(id), client.keys(id), cols, rows, cx)
                    });
                    let focus =
                        cx.on_focus_in(&view.focus_handle(cx), window, move |this, _, cx| {
                            this.focused = Some(id);
                            cx.notify();
                        });
                    TeamPane {
                        id,
                        rect,
                        view,
                        _focus: focus,
                    }
                }
            };
            self.panes.push(pane);
        }
        let lost = !self.panes.iter().any(|p| Some(p.id) == self.focused);
        if lost {
            self.focused = self.panes.first().map(|p| p.id);
        }
        if self.focus.is_focused(window) || (had_focus && lost) {
            self.focus_pane(window, cx);
        }
        self.layout = Some(layout);
        self.settle(cx);
    }

    fn focus_pane(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pane) = self.panes.iter().find(|p| Some(p.id) == self.focused) {
            window.focus(&pane.view.focus_handle(cx), cx);
        }
    }

    fn settle(&mut self, cx: &mut Context<Self>) {
        self.settle = Some(cx.spawn(async |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update(cx, |this, _| this.impose());
        }));
    }

    /// Puts the lead on the left and teammates in a grid, unless that is already the layout.
    fn impose(&mut self) {
        let (Some(client), Some(layout)) = (&self.client, &self.layout) else {
            return;
        };
        let order: Vec<PaneId> = self.titles.iter().map(|(id, _)| *id).collect();
        let Some(ours) = tmux::reapply(layout, &order) else {
            self.sent = None;
            return;
        };
        let wanted = ours.to_tmux();
        let tries = match &self.sent {
            Some((sent, n)) if *sent == wanted => n + 1,
            _ => 1,
        };
        if tries > 3 {
            return;
        }
        client.select_layout(&ours);
        self.sent = Some((wanted, tries));
    }

    /// Tells tmux how many cells fit; it resizes the window and confirms a new layout.
    fn declare(&mut self, cols: u16, rows: u16) {
        if self.declared == Some((cols, rows)) || cols < 2 || rows < 1 {
            return;
        }
        if let Some(client) = &self.client {
            client.resize(cols, rows);
            self.declared = Some((cols, rows));
        }
    }

    /// One cell row in the border above the pane: "team-lead" or the teammate's pane title.
    fn header(&self, pane: &TeamPane, cell: Size<Pixels>, cx: &App) -> Div {
        let theme = cx.theme();
        let lead = self.titles.first().is_none_or(|(id, _)| *id == pane.id);
        let name = match self.titles.iter().find(|(id, _)| *id == pane.id) {
            // Claude's own name for the lead.
            _ if lead => "team-lead".to_owned(),
            Some((_, title)) => title.clone(),
            None => String::new(),
        };
        let focused = self.focused == Some(pane.id);
        h_flex()
            .h(cell.height)
            .flex_shrink_0()
            .px_1()
            .gap_1()
            .overflow_hidden()
            .bg(if focused {
                theme.secondary
            } else {
                theme.tab_bar
            })
            .text_xs()
            .text_color(if focused {
                theme.foreground
            } else {
                theme.muted_foreground
            })
            .child(
                Icon::empty()
                    .path(Agent::ClaudeCode.icon_path())
                    .size_3()
                    .flex_shrink_0()
                    .text_color(Agent::ClaudeCode.tint(cx)),
            )
            .child(div().min_w_0().truncate().child(name))
    }
}

impl EventEmitter<TerminalEvent> for TeamsView {}

impl Focusable for TeamsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TeamsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cell = cell_size(window, cx);
        let theme = cx.theme();
        let window_cols = self.layout.as_ref().map_or(0, |l| l.rect().width);
        let view = cx.entity();
        let panes = self.panes.iter().map(|pane| {
            let Rect {
                width,
                height,
                x,
                y,
            } = pane.rect;
            // Cell rows are offset by one: row 0 holds the top panes' headers.
            let (left, top) = (cell.width * f32::from(x), cell.height * f32::from(y));
            let size = size(
                cell.width * f32::from(width),
                cell.height * f32::from(height + 1),
            );
            let handle = pane.view.focus_handle(cx);
            v_flex()
                .absolute()
                .left(left)
                .top(top)
                .w(size.width)
                .h(size.height)
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    window.focus(&handle, cx)
                })
                .child(self.header(pane, cell, cx))
                .child(div().flex_1().min_h_0().child(pane.view.clone()))
                .when(x + width < window_cols, |pane| {
                    // tmux's one-column border, drawn as a line down its middle.
                    pane.child(
                        div()
                            .absolute()
                            .left(size.width + cell.width / 2.)
                            .top_0()
                            .w(px(1.))
                            .h_full()
                            .bg(theme.border),
                    )
                })
        });
        div()
            .size_full()
            .relative()
            .overflow_hidden()
            .bg(theme.background)
            .track_focus(&self.focus)
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), _, cx| {
                        let cols = (bounds.size.width / cell.width) as u16;
                        let rows = (bounds.size.height / cell.height) as u16;
                        // One row less: the top row holds headers.
                        view.update(cx, |this, _| this.declare(cols, rows.saturating_sub(1)));
                    },
                )
                .absolute()
                .size_full(),
            )
            .children(panes)
            .when_some(self.error.clone(), |team, error| {
                team.child(
                    div()
                        .p_4()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.danger)
                        .child(error),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::process::Command;
    use std::rc::Rc;
    use std::time::Duration;

    use gpui_kit::{AppContext as _, WindowOptions, WindowingRequest};

    // Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
    use super::TeamsView;
    use crate::tmux::{self, PaneId, Rect};

    /// A program that splits itself, as Claude does, ends up in our layout.
    #[test]
    fn team_panes_take_our_layout_after_the_program_splits() {
        let _app = crate::terminal::tests::one_app_at_a_time();
        let socket = format!("quay-test-{}-teams", std::process::id());
        let tmux = |args: &[&str]| {
            Command::new("tmux")
                .args(["-L", &socket, "-f", "/dev/null"])
                .args(args)
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .output()
        };
        if tmux(&["-V"]).is_err() {
            eprintln!("tmux not installed; skipping");
            return;
        }
        // A detached session keeps the throwaway server up and tells us its socket.
        let _ = tmux(&["new-session", "-d", "-s", "keep"]);
        let socket_path = tmux(&["display", "-p", "#{socket_path}"])
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        let mut command = Command::new("tmux");
        // Splits itself the way Claude does, inside the session ($TMUX is the throwaway server).
        command.args([
            "-L",
            &socket,
            "-f",
            "/dev/null",
            "-C",
            "new-session",
            "-s",
            "t",
        ]);
        command.args([
            "--",
            "sh",
            "-c",
            "tmux split-window -h; tmux split-window -v; exec sh",
        ]);

        type Settled = (Vec<PaneId>, Vec<(PaneId, Rect)>);
        let seen: Rc<RefCell<Option<Settled>>> = Rc::default();
        let shown = Rc::clone(&seen);
        gpui_kit::application()
            .with_windowing(WindowingRequest::Headless)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (_, team) =
                    gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                        cx.new(|cx| TeamsView::new(command, window, cx))
                    })
                    .expect("headless window");
                cx.spawn(async move |cx| {
                    for _ in 0..100 {
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                        let state = cx.update(|cx| {
                            let team = team.read(cx);
                            let order: Vec<PaneId> =
                                team.titles.iter().map(|(id, _)| *id).collect();
                            let layout = team.layout.as_ref()?;
                            let ours = tmux::reapply(layout, &order).is_none() && order.len() == 3;
                            ours.then(|| {
                                (order, team.panes.iter().map(|p| (p.id, p.rect)).collect())
                            })
                        });
                        if let Some(state) = state {
                            *shown.borrow_mut() = Some(state);
                            break;
                        }
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        let _ = tmux(&["kill-server"]);
        if !socket_path.is_empty() {
            let _ = std::fs::remove_file(&socket_path);
        }
        let (order, panes) = seen.take().expect("team settled in our layout");
        let lead = panes
            .iter()
            .find(|(id, _)| *id == order[0])
            .expect("lead")
            .1;
        assert_eq!((lead.x, lead.y), (0, 0), "lead on the left");
        let window = panes.iter().map(|(_, r)| r.y + r.height).max().unwrap_or(0);
        assert_eq!(lead.height, window, "lead spans the full height");
        assert!(
            panes
                .iter()
                .all(|(id, r)| *id == order[0] || r.x > lead.width),
            "{panes:?}"
        );
    }
}
