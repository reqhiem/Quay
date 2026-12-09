//! Quay lays the panes out in pixels, the lead in a full-height column on the left and teammates
//! in a grid on the right, then has tmux give each pane the cells that fit in it.

use std::hash::{BuildHasher as _, RandomState};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::{Agent, Session, named, session_title};
use crate::new_tab::Launch;
use crate::path_drop::{self, DraggedPath, path_text};
use crate::project::{self, Host, Location};
use crate::terminal::{PADDING, TerminalEvent, TerminalView, cell_size, without_inherited_env};
use crate::tmux::{Change, ControlClient, Layout, PaneId, PaneInfo};
use crate::workspace::{HEADER_HEIGHT, header_bar, header_title};
use crate::worktree::{self, quote};

/// Claude rearranges panes as it spawns teammates: wait for it to settle before imposing ours.
const SETTLE: Duration = Duration::from_millis(150);

/// A team whose tmux server dies this soon starts again, once. Later, Claude would refuse its
/// session id, already logged.
const RESPAWN_WITHIN: Duration = Duration::from_secs(10);

/// A lead that leaves with Claude's "Move to background" can stay dead and unreaped on tmux 3.4
/// for minutes, and tmux tells nothing more until it reaps it.
const UNREAPED_GRACE: Duration = Duration::from_secs(2);

pub fn command(launch: &Launch, session: &str, claude: Option<Session>) -> Command {
    let argv =
        launch
            .agent
            .tmux_control(&launch.location, &launch.path, session, claude, launch.yolo);
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    command
}

pub fn session_name() -> String {
    format!("{}{:016x}", prefix(), RandomState::new().hash_one(0u8))
}

/// Keyed to the saved tabs: a Quay with other tabs on the same tmux server never sweeps them, nor
/// the sessions earlier Quays named otherwise.
fn prefix() -> String {
    let tabs = project::config_file("tabs.json").unwrap_or_default();
    let bytes = tabs.as_os_str().as_encoded_bytes();
    // FNV-1a: the key must stay the same across builds.
    let key = bytes.iter().fold(0x811c_9dc5_u32, |h, b| {
        (h ^ u32::from(*b)).wrapping_mul(0x0100_0193)
    });
    format!("quay-{key:08x}-")
}

/// Ends the teams no tab will attach to: shown by no client, and not in `keep`, the saved tabs'
/// sessions, or with a dead lead, which the tab resumes instead. Blocks on `host`.
pub fn sweep(host: &Host, server: &str, keep: &[String]) {
    let list = format!(
        "tmux -L {server} list-panes -a -F '#{{session_attached}} #{{pane_dead}} #{{session_name}}'"
    );
    let Ok(listed) = on(host, &list).output() else {
        return;
    };
    let listed = String::from_utf8_lossy(&listed.stdout);
    let names: Vec<String> = stale(&listed, &prefix(), keep)
        .into_iter()
        .map(quote)
        .collect();
    if !names.is_empty() {
        let kill = format!(
            "for s in {}; do tmux -L {server} kill-session -t \"=$s\"; done",
            names.join(" ")
        );
        let _ = on(host, &kill).output();
    }
}

/// `panes` is `list-panes -a` lines: clients, dead, then the session name, each session's lead
/// first.
fn stale<'a>(panes: &'a str, prefix: &str, keep: &[String]) -> Vec<&'a str> {
    let mut seen = Vec::new();
    panes
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, ' ');
            let (clients, dead, name) = (fields.next()?, fields.next()?, fields.next()?);
            if seen.contains(&name) {
                return None;
            }
            seen.push(name);
            let saved = keep.iter().any(|k| k == name);
            (clients == "0" && name.starts_with(prefix) && (dead == "1" || !saved)).then_some(name)
        })
        .collect()
}

/// By name, as its control client may be gone (a dropped ssh); a host Quay can't reach keeps it
/// until the next sweep.
pub fn end(host: &Host, server: &str, session: &str) -> std::thread::JoinHandle<()> {
    let kill = format!(
        "tmux -L {server} kill-session -t {}",
        quote(&format!("={session}"))
    );
    let host = host.clone();
    std::thread::spawn(move || drop(on(&host, &kill).output()))
}

/// A shell line ending the team if its lead has exited, so the client attaching next starts it
/// again with the lead resumed instead of showing it dead.
pub fn end_if_lead_exited(server: &str, session: &str) -> String {
    let session = quote(&format!("={session}"));
    format!(
        "tmux -L {server} list-panes -s -t {session} -F '#{{pane_dead}}' 2>/dev/null | head -n 1 | grep -qx 1 && tmux -L {server} kill-session -t {session}"
    )
}

fn on(host: &Host, script: &str) -> Command {
    match host {
        Host::Local => {
            let mut command = Command::new("sh");
            without_inherited_env(command.args(["-c", script]));
            command
        }
        Host::Ssh(dest) => worktree::ssh(dest, script),
    }
}

struct TeamPane {
    id: PaneId,
    view: Entity<TerminalView>,
    _focus: Subscription,
    /// Tells the workspace, which sees only the team, when a bell flips [`TeamsView::rang`].
    _bell: Subscription,
}

pub struct TeamsView {
    client: Option<Arc<ControlClient>>,
    error: Option<String>,
    /// In layout order.
    panes: Vec<TeamPane>,
    /// Window order, the lead first.
    info: Vec<PaneInfo>,
    layout: Option<Layout>,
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
    /// Since when the lead is listed dead with no status, and the timer that looks again.
    unreaped: Option<(Instant, Task<()>)>,
    /// The tab's worktree: where pasted images go, and what dropped paths are relative to.
    worktree: Option<Location>,
    settle: Option<Task<()>>,
    respawn: Option<Command>,
    started: Instant,
    _changes: Task<()>,
    _focus: Subscription,
}

impl TeamsView {
    pub fn with_worktree(mut self, worktree: Location) -> Self {
        self.worktree = Some(worktree);
        self
    }

    pub fn new(command: Command, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let forward = cx.on_focus(&focus, window, |this, window, cx| {
            this.focus_pane(window, cx)
        });
        let mut this = Self {
            client: None,
            error: None,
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
            unreaped: None,
            worktree: None,
            settle: None,
            respawn: None,
            started: Instant::now(),
            _changes: Task::ready(()),
            _focus: forward,
        };
        this.start(command, window, cx);
        this
    }

    /// Starts `command` if the tmux server dies within [`RESPAWN_WITHIN`].
    pub fn with_respawn(mut self, command: Command) -> Self {
        self.respawn = Some(command);
        self
    }

    fn start(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        self.started = Instant::now();
        self.panes.clear();
        self.info.clear();
        self.layout = None;
        self.declared = None;
        self.sent = None;
        self.unreaped = None;
        match ControlClient::spawn(command) {
            Ok(client) => {
                let client = Arc::new(client);
                self.client = Some(Arc::clone(&client));
                self._changes = cx.spawn_in(window, async move |this, cx| {
                    loop {
                        let changes = client.changes().await;
                        let ended =
                            this.update_in(cx, |this, window, cx| this.apply(changes, window, cx));
                        if !matches!(ended, Ok(false)) {
                            break;
                        }
                    }
                });
            }
            Err(err) => {
                self.client = None;
                self.error = Some(format!("quay: cannot start tmux: {err}"));
                self._changes = cx.spawn(async |this, cx| {
                    let _ = this.update(cx, |_, cx| cx.emit(TerminalEvent::Exited(None)));
                });
            }
        }
    }

    /// The lead's session title, once it has one.
    pub fn lead_title(&self) -> Option<String> {
        self.info.first().and_then(|lead| session_title(&lead.name))
    }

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

    /// Not a dead pane's, nor any once the team has ended.
    fn takes_drops(&self, id: PaneId) -> bool {
        !self.ended
            && self
                .info
                .iter()
                .find(|i| i.id == id)
                .is_none_or(|i| i.exit.is_none())
    }

    fn drop_paths<'a>(
        &self,
        id: PaneId,
        paths: impl IntoIterator<Item = &'a Path>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane = self.panes.iter().find(|p| p.id == id);
        let (Some(worktree), Some(pane)) = (&self.worktree, pane) else {
            return;
        };
        let text = path_text(paths, &worktree.path);
        if self.takes_drops(id) && !text.is_empty() {
            window.focus(&pane.view.focus_handle(cx), cx);
            pane.view.update(cx, |term, cx| term.paste_text(&text, cx));
        }
    }

    /// `true` once the session is gone.
    fn apply(&mut self, changes: Vec<Change>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        for change in changes {
            match change {
                Change::Layout(layout) => self.set_layout(layout, window, cx),
                Change::Panes(info) => {
                    self.info = info;
                    let unreaped = self
                        .info
                        .first()
                        .is_some_and(|l| l.dead && l.exit.is_none());
                    if !unreaped {
                        self.unreaped = None;
                    } else if self.unreaped.is_none() {
                        let look = cx.spawn(async |this, cx| {
                            cx.background_executor().timer(UNREAPED_GRACE).await;
                            let _ = this.update(cx, |this, cx| this.end_if_exited(cx));
                        });
                        self.unreaped = Some((Instant::now(), look));
                    }
                    self.end_if_exited(cx);
                    self.settle(cx);
                }
                Change::Exit => {
                    // tmux 3.4 segfaults on the next client after a Quay died with pane output
                    // pending; a reopened Quay's first team is that client.
                    let respawn = (!self.ended && self.started.elapsed() < RESPAWN_WITHIN)
                        .then(|| self.respawn.take())
                        .flatten();
                    if let Some(command) = respawn {
                        cx.defer_in(window, move |this, window, cx| {
                            this.start(command, window, cx)
                        });
                        return true;
                    }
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

    fn end_if_exited(&mut self, cx: &mut Context<Self>) {
        let unreaped_for = self.unreaped.as_ref().map(|(since, _)| since.elapsed());
        if let Some(code) = team_exit(&self.info, unreaped_for)
            && !std::mem::replace(&mut self.ended, true)
        {
            cx.emit(TerminalEvent::Exited(code));
        }
    }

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
                    let host = self.worktree.as_ref().map(|w| w.host.clone());
                    let view = cx.new(|cx| {
                        TerminalView::tmux_pane(client.inbox(id), client.keys(id), cols, rows, cx)
                            .with_image_host(host)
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

    /// Marked focused only while the team holds focus, as the workspace marks only one pane.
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
            // Claude's own name for the lead until the session has one.
            _ if lead => info
                .and_then(|i| named(&i.name))
                .unwrap_or("team-lead")
                .to_owned(),
            Some(info) => info.name.clone(),
            None => String::new(),
        };
        let exit = info.and_then(|i| i.exit);
        let focused = team_focused && self.focused == Some(pane.id);
        let status = self.status(pane, window, cx);
        let (dot, id) = (status.dot(cx), pane.id);
        let name = header_title(("pane-title", id), name);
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

/// How the team exited, as its lead did, once no pane runs: dead panes stay in the session. A
/// lead dead with no status for [`UNREAPED_GRACE`] left cleanly; a teammate's status is awaited.
fn team_exit(info: &[PaneInfo], lead_unreaped_for: Option<Duration>) -> Option<Option<i32>> {
    let (lead, mates) = info.split_first()?;
    let given_up = lead.dead && lead_unreaped_for.is_some_and(|t| t >= UNREAPED_GRACE);
    let code = lead.exit.or(given_up.then_some(Some(0)))?;
    mates.iter().all(|m| m.exit.is_some()).then_some(code)
}

#[derive(Debug, PartialEq)]
pub(crate) enum Status {
    Running,
    NeedsInput,
    Exited,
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
        let primary = theme.primary;
        let view = cx.entity();
        // A stale pane list still shows every pane, in layout order.
        let order = self
            .order()
            .unwrap_or_else(|| self.panes.iter().map(|p| p.id).collect());
        let rects = self.metrics.map(|m| plan(&order, m).0).unwrap_or_default();
        let panes = self.panes.iter().filter_map(|pane| {
            let rect = rects.get(order.iter().position(|id| *id == pane.id)?)?;
            let handle = pane.view.focus_handle(cx);
            let (id, drops) = (pane.id, self.worktree.as_ref());
            let drops = drops
                .filter(|_| self.takes_drops(id))
                .map(|w| w.host.clone());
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
                    .child(div().flex_1().min_h_0().child(pane.view.clone()))
                    // On top, so highlighting a pane doesn't shift the cells tmux was given.
                    .when_some(drops, |pane, host| {
                        pane.child(
                            div()
                                .absolute()
                                .inset_0()
                                .border_1()
                                .border_color(transparent_black())
                                .can_drop(move |dragged, _, _| path_drop::accepts(dragged, &host))
                                .drag_over::<DraggedPath>(move |s, _, _, _| {
                                    s.border_color(primary).bg(primary.opacity(0.16))
                                })
                                .drag_over::<ExternalPaths>(move |s, _, _, _| {
                                    s.border_color(primary).bg(primary.opacity(0.16))
                                })
                                .on_drop(cx.listener(
                                    move |this, dragged: &DraggedPath, window, cx| {
                                        this.drop_paths(id, [dragged.0.path.as_path()], window, cx)
                                    },
                                ))
                                .on_drop(cx.listener(
                                    move |this, dropped: &ExternalPaths, window, cx| {
                                        let paths = dropped.paths().iter().map(PathBuf::as_path);
                                        this.drop_paths(id, paths, window, cx)
                                    },
                                )),
                        )
                    }),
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

mod plan;
use plan::{Metrics, plan};

#[cfg(test)]
mod tests;
