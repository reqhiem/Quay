//! Claude Code Teams: one tmux session in control mode, each of its panes a `TerminalView` under
//! a pane header. Quay lays the panes out in pixels, the lead in a full-height column on the left
//! and teammates in a grid on the right, then has tmux give each pane the cells that fit in it.

use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::Agent;
use crate::new_tab::Launch;
use crate::terminal::{PADDING, TerminalEvent, TerminalView, cell_size};
use crate::tmux::{self, Change, ControlClient, Layout, PaneId, PaneInfo};
use crate::workspace::{HEADER_HEIGHT, header_bar};

/// Claude rearranges panes as it spawns teammates: wait for it to settle before imposing ours.
const SETTLE: Duration = Duration::from_millis(150);

/// The control client for `launch`: a new session, unique to this tab, on Quay's tmux server.
/// `session_id` starts the lead under that Claude Code session id.
pub fn command(launch: &Launch, session_id: Option<&str>) -> Command {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let session = format!("quay-{}-{n}", std::process::id());
    let argv = launch
        .agent
        .tmux_control(&launch.location, &launch.path, &session, session_id);
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command
}

struct TeamPane {
    id: PaneId,
    view: Entity<TerminalView>,
    _focus: Subscription,
    /// Tells the workspace, which sees only the team, when a bell flips [`TeamsView::rang`].
    _bell: Subscription,
}

/// The room the view has, as last painted.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Metrics {
    size: Size<Pixels>,
    cell: Size<Pixels>,
    /// Each pane's header and padding: the space above and left of its terminal grid.
    chrome: Size<Pixels>,
}

/// `total` split into `n` spans with 1px dividers between them, in whole pixels but for the last
/// span, which takes what is left.
fn spans(total: Pixels, n: usize) -> impl Iterator<Item = (Pixels, Pixels)> {
    let each = ((total - px((n - 1) as f32)) * (1. / n as f32))
        .floor()
        .max(px(0.));
    (0..n).map(move |i| {
        let start = (each + px(1.)) * i as f32;
        (start, if i + 1 == n { total - start } else { each })
    })
}

/// `caps` cut down, the largest first, until they add up to `total`; `None` if one reaches 0.
fn fit(mut caps: Vec<u16>, total: u16) -> Option<Vec<u16>> {
    while caps.iter().sum::<u16>() > total {
        *caps.iter_mut().max()? -= 1;
    }
    caps.iter().all(|&c| c > 0).then_some(caps)
}

/// Our layout for the panes in window order `order` (lead first): each pane's rectangle in the
/// view, the lead in a column two fifths wide and teammates in a grid filled row by row, and the
/// tmux layout giving each pane the cells that fit in its rectangle. `None` for the layout when a
/// pane has no room for a cell.
fn plan(order: &[PaneId], metrics: Metrics) -> (Vec<Bounds<Pixels>>, Option<Layout>) {
    let Some(mates) = order.len().checked_sub(1) else {
        return (Vec::new(), None);
    };
    let grid_cols = (1..=mates).find(|c| c * c >= mates).unwrap_or(1);
    let mut rects = vec![Bounds::new(Point::default(), metrics.size)];
    if mates > 0 {
        let lead_w = (metrics.size.width * 0.4).floor();
        rects[0].size.width = lead_w;
        let grid_x = lead_w + px(1.);
        for (row, (y, height)) in spans(metrics.size.height, mates.div_ceil(grid_cols)).enumerate()
        {
            let in_row = (mates - row * grid_cols).min(grid_cols);
            for (x, width) in spans(metrics.size.width - grid_x, in_row) {
                rects.push(Bounds::new(point(grid_x + x, y), size(width, height)));
            }
        }
    }
    let layout = cells(order, &rects, metrics, grid_cols);
    (rects, layout)
}

/// The tmux layout for `rects`: no pane gets more cells than fit in its rectangle, and the sizes
/// add up as tmux needs. Where a pane has room for more than its row or column allows, the rest
/// stays blank.
fn cells(
    order: &[PaneId],
    rects: &[Bounds<Pixels>],
    metrics: Metrics,
    grid_cols: usize,
) -> Option<Layout> {
    let Metrics { cell, chrome, .. } = metrics;
    let fits: Vec<(u16, u16)> = rects
        .iter()
        .map(|r| {
            let cols = (r.size.width - chrome.width) / cell.width;
            let rows = (r.size.height - chrome.height) / cell.height;
            (cols as u16, rows as u16)
        })
        .collect();
    if fits.iter().any(|&(cols, rows)| cols == 0 || rows == 0) {
        return None;
    }
    let (&(lead_cols, lead_rows), mates) = fits.split_first()?;
    if mates.is_empty() {
        return tmux::lead_and_grid(order, lead_cols, lead_rows, &[]);
    }
    let grid: Vec<&[(u16, u16)]> = mates.chunks(grid_cols).collect();
    let borders = |n: usize| n as u16 - 1;
    let heights: Vec<u16> = grid
        .iter()
        .map(|row| row.iter().map(|&(_, rows)| rows).min().unwrap_or(0))
        .collect();
    let rows = lead_rows.min(heights.iter().sum::<u16>() + borders(grid.len()));
    let heights = fit(heights, rows.checked_sub(borders(grid.len()))?)?;
    let width = grid
        .iter()
        .map(|row| row.iter().map(|&(cols, _)| cols).sum::<u16>() + borders(row.len()))
        .min()?;
    let grid = heights
        .into_iter()
        .zip(&grid)
        .map(|(height, row)| {
            let widths = row.iter().map(|&(cols, _)| cols).collect();
            Some((height, fit(widths, width.checked_sub(borders(row.len()))?)?))
        })
        .collect::<Option<Vec<_>>>()?;
    tmux::lead_and_grid(order, lead_cols, rows, &grid)
}

pub struct TeamsView {
    client: Option<Arc<ControlClient>>,
    error: Option<String>,
    /// In layout order.
    panes: Vec<TeamPane>,
    /// Window order, the lead first, with each pane's name and exit.
    info: Vec<PaneInfo>,
    /// The layout tmux last confirmed.
    layout: Option<Layout>,
    /// The pane keys go to.
    focused: Option<PaneId>,
    focus: FocusHandle,
    metrics: Option<Metrics>,
    /// The client size last declared to tmux, in cells.
    declared: Option<(u16, u16)>,
    /// The layout last sent and how many times in a row, so one tmux won't take can't loop.
    sent: Option<(String, u8)>,
    /// [`TeamsView::rang`] as last notified.
    waiting: bool,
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
            info: Vec::new(),
            layout: None,
            focused: None,
            focus,
            metrics: None,
            declared: None,
            sent: None,
            waiting: false,
            ended: false,
            settle: None,
            _changes: changes,
            _focus: forward,
        }
    }

    /// Panes running in the team, the lead included.
    pub fn live_panes(&self) -> usize {
        let dead = self.info.iter().filter(|i| i.exit.is_some()).count();
        if self.ended {
            0
        } else {
            self.panes.len().saturating_sub(dead).max(1)
        }
    }

    /// Whether a running pane rang the bell, or a hook said it asks, and the user hasn't
    /// answered since, shown or not.
    pub(crate) fn rang(&self, cx: &App) -> bool {
        self.panes.iter().any(|pane| {
            let info = self.info.iter().find(|i| i.id == pane.id);
            let dead = info.is_some_and(|i| i.exit.is_some());
            let asks = info.is_some_and(|i| i.asks);
            !dead && (asks || pane.view.read(cx).needs_input())
        })
    }

    /// What `pane`'s header says: the bell is kept but not shown while the user is in the pane.
    fn status(&self, pane: &TeamPane, window: &Window, cx: &App) -> Status {
        let info = self.info.iter().find(|i| i.id == pane.id);
        let (exit, asks) = info.map_or((None, false), |i| (i.exit, i.asks));
        let view = pane.view.read(cx);
        Status::of(exit, asks || view.needs_input(), view.has_focus(window))
    }

    /// Whether a pane other than the one the user is in asks for them.
    pub fn needs_input(&self, window: &Window, cx: &App) -> bool {
        self.panes
            .iter()
            .any(|pane| self.status(pane, window, cx) == Status::NeedsInput)
    }

    /// Applies what the client reported; `true` once the session is gone.
    fn apply(&mut self, changes: Vec<Change>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        for change in changes {
            match change {
                Change::Layout(layout) => self.set_layout(layout, window, cx),
                Change::Panes(info) => {
                    self.info = info;
                    // Dead panes stay in the session: with none left running, the team has
                    // exited as the lead did.
                    let code = self.info.first().and_then(|lead| lead.exit).flatten();
                    let all_dead =
                        !self.info.is_empty() && self.info.iter().all(|i| i.exit.is_some());
                    if all_dead && !self.ended {
                        self.ended = true;
                        cx.emit(TerminalEvent::Exited(code));
                    }
                    self.settle(cx);
                }
                Change::Exit => {
                    if !std::mem::replace(&mut self.ended, true) {
                        cx.emit(TerminalEvent::Exited(None));
                    }
                    cx.notify();
                    return true;
                }
            }
        }
        self.waiting = self.rang(cx);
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
                    let pane = old.swap_remove(ix);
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
                    let bell = cx.observe(&view, |this, _, cx| {
                        let waiting = this.rang(cx);
                        if std::mem::replace(&mut this.waiting, waiting) != waiting {
                            cx.notify();
                        }
                    });
                    TeamPane {
                        id,
                        view,
                        _focus: focus,
                        _bell: bell,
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

    /// Window order, the lead first, once the pane list covers the panes tmux confirmed.
    fn order(&self) -> Option<Vec<PaneId>> {
        let order: Vec<PaneId> = self.info.iter().map(|i| i.id).collect();
        let mut listed = order.clone();
        let mut confirmed: Vec<PaneId> = self.panes.iter().map(|p| p.id).collect();
        listed.sort_unstable();
        confirmed.sort_unstable();
        (listed == confirmed).then_some(order)
    }

    /// Declares the window size our layout needs, then puts the panes in it, unless they
    /// already are.
    fn impose(&mut self) {
        let Some(order) = self.order() else {
            return;
        };
        let (Some(client), Some(layout), Some(metrics)) =
            (&self.client, &self.layout, self.metrics)
        else {
            return;
        };
        let Some(ours) = plan(&order, metrics).1 else {
            return;
        };
        let window = ours.rect();
        let size = (window.width, window.height);
        if self.declared != Some(size) {
            client.resize(size.0, size.1);
            self.declared = Some(size);
        }
        // tmux confirms the declared size first; until then ours doesn't fit its window.
        if layout.rect() != window {
            return;
        }
        if layout.panes() == ours.panes() {
            self.sent = None;
            return;
        }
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

    /// The workspace's pane header: "team-lead" or the teammate's name. Marked focused only
    /// while the team holds focus, as the workspace marks only one pane.
    fn header(
        &self,
        pane: &TeamPane,
        team_focused: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let info = self.info.iter().find(|i| i.id == pane.id);
        let lead = self.info.first().is_none_or(|i| i.id == pane.id);
        let name = match info {
            // Claude's own name for the lead.
            _ if lead => "team-lead".to_owned(),
            Some(info) => info.name.clone(),
            None => String::new(),
        };
        let exit = info.and_then(|i| i.exit);
        let focused = team_focused && self.focused == Some(pane.id);
        let status = self.status(pane, window, cx);
        let (dot, id) = (status.dot(cx), pane.id);
        // A long name truncates in a narrow pane.
        let name = div().min_w_0().truncate().child(name);
        header_bar(Agent::ClaudeCode, name, dot, focused, cx)
            .when_some(status.word(), |row, word| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_color(dot)
                        .child(format!("· {word}")),
                )
            })
            // A dead pane stays until closed, as it would in tmux.
            .when(exit.is_some(), |row| {
                row.child(
                    Button::new(("close-pane", id))
                        .icon(IconName::Close)
                        .ghost()
                        .xsmall()
                        .ml_auto()
                        .tooltip("Close pane")
                        .on_click(cx.listener(move |this, _, _, _| {
                            if let Some(client) = &this.client {
                                client.kill_pane(id);
                            }
                        })),
                )
            })
    }
}

/// What a pane header says about its program, besides its name.
#[derive(Debug, PartialEq)]
pub(crate) enum Status {
    Running,
    /// Rang the bell, or a hook said it asks, and the user hasn't typed since.
    NeedsInput,
    Exited,
    /// Exited with a non-zero code, or killed by a signal.
    Failed,
}

impl Status {
    /// An exit outranks a bell; a bell is kept but not shown while the user is in the pane, as
    /// they see what it asks.
    pub(crate) fn of(exit: Option<Option<i32>>, rang: bool, focused: bool) -> Self {
        match exit {
            None if rang && !focused => Status::NeedsInput,
            None => Status::Running,
            Some(Some(0)) => Status::Exited,
            Some(_) => Status::Failed,
        }
    }

    /// The dot's color, as the workspace's pane headers paint it.
    fn dot(&self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            Status::Running => theme.success,
            Status::NeedsInput => theme.warning,
            Status::Exited => theme.muted_foreground,
            Status::Failed => theme.danger,
        }
    }

    fn word(&self) -> Option<&'static str> {
        match self {
            Status::Running => None,
            Status::NeedsInput => Some("needs input"),
            Status::Exited => Some("exited"),
            Status::Failed => Some("error"),
        }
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
        let rem = window.rem_size();
        let cell = cell_size(window, cx);
        let chrome = size(
            PADDING.width.to_pixels(rem),
            HEADER_HEIGHT.to_pixels(rem) + PADDING.height.to_pixels(rem),
        );
        let team_focused = self.focus.contains_focused(window, cx);
        let theme = cx.theme();
        let view = cx.entity();
        // A stale pane list still shows every pane, in layout order.
        let order = self
            .order()
            .unwrap_or_else(|| self.panes.iter().map(|p| p.id).collect());
        let rects = self.metrics.map(|m| plan(&order, m).0).unwrap_or_default();
        let panes = self.panes.iter().filter_map(|pane| {
            let rect = rects.get(order.iter().position(|id| *id == pane.id)?)?;
            let handle = pane.view.focus_handle(cx);
            Some(
                v_flex()
                    .absolute()
                    .left(rect.origin.x)
                    .top(rect.origin.y)
                    .w(rect.size.width)
                    .h(rect.size.height)
                    // Until tmux confirms a resize, a grid may be bigger than its rectangle.
                    .overflow_hidden()
                    .bg(theme.background)
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        window.focus(&handle, cx)
                    })
                    .child(self.header(pane, team_focused, window, cx))
                    .child(div().flex_1().min_h_0().child(pane.view.clone())),
            )
        });
        div()
            .size_full()
            .relative()
            .overflow_hidden()
            // Shows through the 1px gaps between panes as dividers.
            .bg(if rects.len() > 1 {
                theme.border
            } else {
                theme.background
            })
            .track_focus(&self.focus)
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), _, cx| {
                        let metrics = Metrics {
                            size: bounds.size,
                            cell,
                            chrome,
                        };
                        view.update(cx, |this, cx| {
                            if this.metrics != Some(metrics) {
                                this.metrics = Some(metrics);
                                this.settle(cx);
                                cx.notify();
                            }
                        });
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
mod tests;
