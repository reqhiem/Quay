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
mod tests {
    use std::cell::{Cell, RefCell};
    use std::process::Command;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use gpui_kit::{AppContext as _, WindowOptions, WindowingRequest};

    // Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
    use gpui_kit::{px, size};

    use super::{Metrics, Status, TeamsView, plan};
    use crate::terminal::TerminalEvent;
    use crate::tmux::{Layout, PaneId, Rect};

    /// Whether every container's children tile it as tmux needs: side by side (or stacked) with
    /// 1-cell borders, each as tall (or wide) as the container.
    fn adds_up(layout: &Layout) -> bool {
        let (rect, children, row) = match layout {
            Layout::Pane(..) => return true,
            Layout::Row(rect, children) => (rect, children, true),
            Layout::Column(rect, children) => (rect, children, false),
        };
        let (mut at, end) = match row {
            true => (rect.x, rect.x + rect.width + 1),
            false => (rect.y, rect.y + rect.height + 1),
        };
        let tiled = children.iter().all(|child| {
            let c = child.rect();
            let (start, len, across) = match row {
                true => (c.x, c.width, (c.y, c.height) == (rect.y, rect.height)),
                false => (c.y, c.height, (c.x, c.width) == (rect.x, rect.width)),
            };
            let ok = start == at && across && adds_up(child);
            at += len + 1;
            ok
        });
        tiled && at == end
    }

    #[test]
    fn status_should_say_exited_only_for_a_clean_exit() {
        assert_eq!(Status::of(None, false, false), Status::Running);
        assert_eq!(Status::of(None, true, false), Status::NeedsInput);
        assert_eq!(Status::of(Some(Some(0)), true, false), Status::Exited);
        assert_eq!(Status::of(Some(Some(3)), false, false), Status::Failed);
        assert_eq!(
            Status::of(Some(None), true, false),
            Status::Failed,
            "a signal"
        );
    }

    /// The bell is kept but hidden while the user is in the pane.
    #[test]
    fn status_should_hide_a_bell_only_while_the_pane_is_focused() {
        assert_eq!(Status::of(None, true, true), Status::Running);
        assert_eq!(Status::of(None, false, true), Status::Running);
        assert_eq!(Status::of(Some(Some(3)), true, true), Status::Failed);
    }

    #[test]
    fn plan_should_fit_every_pane_in_its_rectangle_with_a_layout_tmux_takes() {
        let metrics = Metrics {
            size: size(px(1400.), px(900.)),
            cell: size(px(7.3), px(17.)),
            chrome: size(px(16.), px(42.)),
        };
        for n in 1..=7 {
            let order: Vec<PaneId> = (10..10 + n).collect();
            let (rects, layout) = plan(&order, metrics);
            let layout = layout.expect("fits");
            assert_eq!(Layout::parse(&layout.to_tmux()).as_ref(), Some(&layout));
            assert!(adds_up(&layout), "{n} panes: {}", layout.to_tmux());
            let panes = layout.panes();
            assert_eq!(panes.iter().map(|(id, _)| *id).collect::<Vec<_>>(), order);
            for ((_, cells), rect) in panes.iter().zip(&rects) {
                let room = rect.size - metrics.chrome;
                assert!(
                    metrics.cell.width * f32::from(cells.width) <= room.width
                        && metrics.cell.height * f32::from(cells.height) <= room.height,
                    "{n} panes: {cells:?} in {rect:?}"
                );
                assert!(rect.right() <= px(1400.) && rect.bottom() <= px(900.));
            }
        }
        let (rects, layout) = plan(&[1, 2, 3, 4], metrics);
        // The lead keeps every column that fits; the grid loses only what the shared rows cost.
        let lead = layout.expect("fits").panes()[0].1;
        assert_eq!(
            lead.width,
            ((rects[0].size.width - px(16.)) / px(7.3)) as u16
        );
        assert_eq!(rects[0].size.width, px(560.));
    }

    /// A throwaway tmux server on a socket of its own, killed with its socket on drop.
    struct Server {
        name: String,
        socket: Option<String>,
        pid: Option<String>,
    }

    impl Server {
        /// `None` without tmux.
        fn new(name: &str) -> Option<Server> {
            // A name of its own each time: a server still shutting down would unlink the socket
            // of a successor with the same name.
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let mut server = Server {
                name: format!("quay-test-{}-{n}-{name}", std::process::id()),
                socket: None,
                pid: None,
            };
            server.run(&["-V"]).ok()?;
            // A detached session keeps the server up and tells us its socket.
            let _ = server.run(&["new-session", "-d", "-s", "keep"]);
            let show = |format: &str| {
                let out = server.run(&["display", "-p", format]).ok()?;
                Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
            };
            let (socket, pid) = (show("#{socket_path}"), show("#{pid}"));
            (server.socket, server.pid) = (socket, pid);
            Some(server)
        }

        fn run(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
            Command::new("tmux")
                .args(["-L", &self.name, "-f", "/dev/null"])
                .args(args)
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .output()
        }

        /// A control client on a new session running `script`, which may drive the session with
        /// `tmux` itself ($TMUX is this server).
        fn client(&self, script: &str) -> Command {
            let mut command = Command::new("tmux");
            command.args(["-L", &self.name, "-f", "/dev/null", "-C", "new-session"]);
            command.args(["-s", "t", "--", "sh", "-c", script]);
            command
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.run(&["kill-server"]);
            // Even a server kill-server couldn't reach must not outlive the test.
            if let Some(pid) = self.pid.as_deref().filter(|p| !p.is_empty()) {
                let _ = Command::new("kill").arg(pid).status();
            }
            if let Some(path) = self.socket.as_deref().filter(|p| !p.is_empty()) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// A program that splits itself, as Claude does, ends up in our layout.
    #[test]
    fn team_panes_take_our_layout_after_the_program_splits() {
        let _app = crate::terminal::tests::one_app_at_a_time();
        let Some(server) = Server::new("teams") else {
            eprintln!("tmux not installed; skipping");
            return;
        };
        let command = server.client("tmux split-window -h; tmux split-window -v; exec sh");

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
                            let order: Vec<PaneId> = team.info.iter().map(|i| i.id).collect();
                            let layout = team.layout.as_ref()?;
                            let ours = plan(&order, team.metrics?).1?;
                            (order.len() == 3 && layout.panes() == ours.panes())
                                .then(|| (order, layout.panes()))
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

    /// A teammate that rings the bell needs input; one that exits has its exit code.
    #[test]
    fn team_follows_a_bell_and_an_exit() {
        let _app = crate::terminal::tests::one_app_at_a_time();
        let Some(server) = Server::new("status") else {
            eprintln!("tmux not installed; skipping");
            return;
        };
        // Splits once the client has asked for remain-on-exit, or the dead pane would vanish.
        let command = server.client(
            "sleep 1; tmux split-window 'printf \"\\a\"; exec sleep 30'; \
             tmux split-window 'exit 3'; exec sleep 30",
        );
        type Seen = Vec<(Option<Option<i32>>, bool)>;
        let seen: Rc<RefCell<Seen>> = Rc::default();
        let shown = Rc::clone(&seen);
        // What the workspace, which only observes the team, is told.
        let told: Rc<Cell<bool>> = Rc::default();
        let told_in = Rc::clone(&told);
        gpui_kit::application()
            .with_windowing(WindowingRequest::Headless)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (_, team) =
                    gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                        cx.new(|cx| TeamsView::new(command, window, cx))
                    })
                    .expect("headless window");
                cx.observe(&team, move |team, cx| {
                    told_in.set(told_in.get() || team.read(cx).rang(cx));
                })
                .detach();
                cx.spawn(async move |cx| {
                    for _ in 0..100 {
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                        let state = cx.update(|cx| {
                            let team = team.read(cx);
                            let state: Seen = team
                                .info
                                .iter()
                                .map(|i| {
                                    let pane = team.panes.iter().find(|p| p.id == i.id);
                                    let waiting =
                                        pane.is_some_and(|p| p.view.read(cx).needs_input());
                                    (i.exit, waiting)
                                })
                                .collect();
                            (state.len() == 3 && state[1].1 && state[2].0.is_some())
                                .then_some(state)
                        });
                        if let Some(state) = state {
                            *shown.borrow_mut() = state;
                            break;
                        }
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        assert_eq!(
            *seen.borrow(),
            [(None, false), (None, true), (Some(Some(3)), false)]
        );
        assert!(told.get(), "the team notified once a teammate needed input");
    }

    /// A teammate running `script` dies in a team; asserts its screen shows `boom` once.
    fn assert_dead_teammate_keeps_its_output(script: &str) {
        let _app = crate::terminal::tests::one_app_at_a_time();
        let Some(server) = Server::new("dead") else {
            eprintln!("tmux not installed; skipping");
            return;
        };
        let command = server.client(&format!(
            "sleep 1; tmux split-window '{script}'; exec sleep 30"
        ));
        let seen: Rc<RefCell<Option<String>>> = Rc::default();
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
                let screen = move |cx: &gpui_kit::App, dead: bool| {
                    let team = team.read(cx);
                    let info = team.info.get(1)?;
                    let pane = team.panes.iter().find(|p| p.id == info.id)?;
                    (info.exit == Some(Some(3)) || !dead).then(|| pane.view.read(cx).text())
                };
                cx.spawn(async move |cx| {
                    for _ in 0..100 {
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                        if cx.update(|cx| screen(cx, true)).is_some() {
                            // Let any late output or repaint arrive.
                            cx.background_executor()
                                .timer(Duration::from_millis(500))
                                .await;
                            *shown.borrow_mut() = cx.update(|cx| screen(cx, true));
                            break;
                        }
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        let text = seen.take().expect("teammate exited with 3");
        assert_eq!(text.matches("boom").count(), 1, "{text:?}");
        assert!(!text.contains("Pane is dead"), "{text:?}");
    }

    #[test]
    fn dead_teammate_keeps_what_it_printed_after_a_pause() {
        assert_dead_teammate_keeps_its_output("echo boom; sleep 0.3; exit 3");
    }

    #[test]
    fn dead_teammate_keeps_what_it_printed_when_it_exits_at_once() {
        assert_dead_teammate_keeps_its_output("echo boom; exit 3");
    }

    /// A bell rung long after everything settled still reaches the team's observers, as the
    /// workspace is one: nothing else notifies then.
    #[test]
    fn team_notifies_its_observers_when_a_late_bell_rings() {
        let _app = crate::terminal::tests::one_app_at_a_time();
        let Some(server) = Server::new("late") else {
            eprintln!("tmux not installed; skipping");
            return;
        };
        let command = server.client(
            "sleep 1; tmux split-window 'sleep 2; printf \"\\a\"; exec sleep 30'; exec sleep 30",
        );
        let told: Rc<Cell<bool>> = Rc::default();
        let told_in = Rc::clone(&told);
        gpui_kit::application()
            .with_windowing(WindowingRequest::Headless)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (_, team) =
                    gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                        cx.new(|cx| TeamsView::new(command, window, cx))
                    })
                    .expect("headless window");
                let seen = Rc::clone(&told_in);
                cx.observe(&team, move |team, cx| {
                    seen.set(seen.get() || team.read(cx).rang(cx));
                })
                .detach();
                cx.spawn(async move |cx| {
                    for _ in 0..160 {
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                        if told_in.get() {
                            break;
                        }
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        assert!(told.get());
    }

    /// The dead lead stays in its pane, and the team reports the exit as a normal pane does.
    #[test]
    fn team_whose_panes_all_exited_reports_the_leads_exit_code() {
        let _app = crate::terminal::tests::one_app_at_a_time();
        let Some(server) = Server::new("exit") else {
            eprintln!("tmux not installed; skipping");
            return;
        };
        let command = server.client("sleep 1; exit 3");
        type Exit = (Option<i32>, usize);
        let seen: Rc<Cell<Option<Exit>>> = Rc::default();
        let log = Rc::clone(&seen);
        gpui_kit::application()
            .with_windowing(WindowingRequest::Headless)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (_, team) =
                    gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                        cx.new(|cx| TeamsView::new(command, window, cx))
                    })
                    .expect("headless window");
                cx.subscribe(&team, move |team, TerminalEvent::Exited(code), cx| {
                    log.set(Some((*code, team.read(cx).live_panes())));
                    cx.quit();
                })
                .detach();
                // Generous: the test quits as soon as the exit arrives, and a loaded machine
                // can take several seconds to notice the dead pane.
                cx.spawn(async |cx| {
                    cx.background_executor()
                        .timer(Duration::from_secs(15))
                        .await;
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        assert_eq!(seen.get(), Some((Some(3), 0)));
    }
}
