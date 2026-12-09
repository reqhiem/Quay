use std::collections::HashMap;
use std::hash::{BuildHasher as _, RandomState};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::{Session, session_title};
use crate::new_tab::Launch;
use crate::project::{self, Host, Location};
use crate::terminal::{TerminalEvent, TerminalView, without_inherited_env};
use crate::tmux::{Change, ControlClient, PaneId, PaneInfo};
use crate::worktree::{self, quote};

/// A team whose tmux server dies this soon starts again, once. Later, Claude would refuse its
/// session id, already logged.
const RESPAWN_WITHIN: Duration = Duration::from_secs(10);

/// tmux 3.4 can leave a dead pane unreaped for minutes (a lead that leaves with Claude's "Move to
/// background", or any pane at times), and tells nothing more until it reaps it.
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

/// What a team tells the workspace about a teammate, by its tmux pane.
#[derive(Clone, Debug, PartialEq)]
pub enum TeamEvent {
    /// A new teammate, whose terminal [`TeamsView::view`] holds.
    Joined(PaneId),
    /// It exited, with its exit code when it had one.
    Exited(PaneId, Option<i32>),
    /// It's gone: stopped by the lead or by Quay, or with the whole team.
    Left(PaneId),
}

/// A team's lead, which it shows, and the tmux client its teammates' terminals run on, each in a
/// tmux window of its own that the workspace sizes.
pub struct TeamsView {
    client: Option<Arc<ControlClient>>,
    error: Option<String>,
    lead: Option<(PaneId, Entity<TerminalView>)>,
    /// In the order they joined.
    mates: Vec<(PaneId, Entity<TerminalView>)>,
    /// Window order, the lead first.
    info: Vec<PaneInfo>,
    /// The teammates whose exit was told.
    told: Vec<PaneId>,
    focus: FocusHandle,
    /// The lead's bell, as last notified.
    waiting: bool,
    ended: bool,
    /// Since when each pane is listed dead with no status.
    unreaped: HashMap<PaneId, Instant>,
    /// Looks again once the newest of them has had its grace.
    _look: Option<Task<()>>,
    /// The tab's worktree, where pasted images go.
    worktree: Option<Location>,
    respawn: Option<Command>,
    started: Instant,
    _changes: Task<()>,
    _focus: Subscription,
    _bell: Option<Subscription>,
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
            if let Some((_, lead)) = &this.lead {
                window.focus(&lead.focus_handle(cx), cx);
            }
        });
        let mut this = Self {
            client: None,
            error: None,
            lead: None,
            mates: Vec::new(),
            info: Vec::new(),
            told: Vec::new(),
            focus,
            waiting: false,
            ended: false,
            unreaped: HashMap::new(),
            _look: None,
            worktree: None,
            respawn: None,
            started: Instant::now(),
            _changes: Task::ready(()),
            _focus: forward,
            _bell: None,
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
        self.lead = None;
        self._bell = None;
        self.leave_all(cx);
        self.info.clear();
        self.told.clear();
        self.unreaped.clear();
        self._look = None;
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

    pub(crate) fn client(&self) -> Option<Arc<ControlClient>> {
        self.client.clone()
    }

    pub(crate) fn lead(&self) -> Option<Entity<TerminalView>> {
        self.lead.as_ref().map(|(_, view)| view.clone())
    }

    /// The terminal of the lead or of teammate `id`.
    pub(crate) fn view(&self, id: PaneId) -> Option<Entity<TerminalView>> {
        let mut panes = self.lead.iter().chain(&self.mates);
        panes.find(|(p, _)| *p == id).map(|(_, view)| view.clone())
    }

    /// The `--agent-name` Claude Code gave teammate `id`, else its title.
    pub(crate) fn name(&self, id: PaneId) -> Option<&str> {
        let info = self.info.iter().find(|i| i.id == id)?;
        (!info.name.is_empty()).then_some(info.name.as_str())
    }

    /// The teammates still running.
    pub(crate) fn live_mates(&self) -> usize {
        self.mates
            .iter()
            .filter(|(id, _)| !self.told.contains(id))
            .count()
    }

    fn leave_all(&mut self, cx: &mut Context<Self>) {
        for (id, _) in std::mem::take(&mut self.mates) {
            cx.emit(TeamEvent::Left(id));
        }
    }

    /// Takes teammate `id` back, as a restored tab had it; it leaves if tmux no longer lists it.
    pub(crate) fn adopt(
        &mut self,
        id: PaneId,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalView>> {
        let client = self.client.clone()?;
        let view = self.terminal(&client, id, (80, 24), cx);
        self.mates.push((id, view.clone()));
        Some(view)
    }

    fn terminal(
        &self,
        client: &ControlClient,
        id: PaneId,
        size: (u16, u16),
        cx: &mut Context<Self>,
    ) -> Entity<TerminalView> {
        let host = self.worktree.as_ref().map(|w| w.host.clone());
        let (keys, sizer) = (client.keys(id), client.sizer(id));
        cx.new(|cx| {
            TerminalView::tmux_pane(client.inbox(id), keys, sizer, size, cx).with_image_host(host)
        })
    }

    /// `true` once the session is gone.
    fn apply(&mut self, changes: Vec<Change>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        for change in changes {
            match change {
                Change::Panes(info) => self.set_panes(info, window, cx),
                Change::Exit(said) => {
                    self.leave_all(cx);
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
                    if self.lead.is_none() {
                        self.error = self.error.take().or(said);
                    }
                    if !std::mem::replace(&mut self.ended, true) {
                        cx.emit(TerminalEvent::Exited(None));
                    }
                    cx.notify();
                    return true;
                }
            }
        }
        cx.notify();
        false
    }

    fn set_panes(&mut self, info: Vec<PaneInfo>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if self.lead.is_none()
            && let Some(first) = info.first()
        {
            let view = self.terminal(&client, first.id, first.size, cx);
            self._bell = Some(cx.observe(&view, |this, view, cx| {
                let waiting = view.read(cx).needs_input();
                if std::mem::replace(&mut this.waiting, waiting) != waiting {
                    cx.notify();
                }
            }));
            if self.focus.is_focused(window) {
                window.focus(&view.focus_handle(cx), cx);
            }
            self.lead = Some((first.id, view));
        }
        let lead = self.lead.as_ref().map(|(id, _)| *id);
        let listed = |id: &PaneId| info.iter().any(|i| i.id == *id);
        // A tmux server started again numbers its panes afresh: a restored teammate can hold
        // the new lead's id.
        let (kept, gone) = std::mem::take(&mut self.mates)
            .into_iter()
            .partition(|(id, _)| listed(id) && Some(*id) != lead);
        self.mates = kept;
        for (id, _) in gone {
            // Claude Code kills a teammate's pane as soon as it ends itself.
            let untold = self.info.iter().any(|i| i.id == id) && !self.told.contains(&id);
            match client.recorded_exit(id).filter(|_| untold) {
                Some(code) => {
                    self.told.push(id);
                    cx.emit(TeamEvent::Exited(id, Some(code)));
                }
                None => cx.emit(TeamEvent::Left(id)),
            }
        }
        for mate in info.iter().filter(|i| Some(i.id) != lead) {
            if self.view(mate.id).is_none() {
                let view = self.terminal(&client, mate.id, mate.size, cx);
                self.mates.push((mate.id, view));
                cx.emit(TeamEvent::Joined(mate.id));
            }
        }
        for pane in &info {
            if let Some(view) = self.view(pane.id) {
                let (cols, rows) = (pane.size.0.into(), pane.size.1.into());
                let resized = view.update(cx, |view, cx| {
                    view.set_asks(pane.asks, cx);
                    view.set_size(cols, rows, cx)
                });
                // The program redraws for its new size before Quay hears of it, into the old
                // grid: one that only grew taller keeps the wreck. A dead pane has no program,
                // and tmux's screen adds its "Pane is dead" line.
                if resized && !pane.dead {
                    client.redraw(pane.id);
                }
            }
        }
        self.info = info;
        if note_unreaped(&mut self.unreaped, &self.info, Instant::now()) {
            self._look = Some(cx.spawn(async |this, cx| {
                cx.background_executor().timer(UNREAPED_GRACE).await;
                let _ = this.update(cx, |this, cx| this.tell_exits(cx));
            }));
        }
        self.tell_exits(cx);
    }

    /// Tells each teammate's exit once, then the lead's.
    fn tell_exits(&mut self, cx: &mut Context<Self>) {
        let Some(lead) = self.lead.as_ref().map(|(id, _)| *id) else {
            return;
        };
        let unreaped_for = |id| self.unreaped.get(&id).map(Instant::elapsed);
        let exits: Vec<_> = (self.info.iter())
            .filter(|i| i.id != lead && !self.told.contains(&i.id))
            .filter_map(|i| Some((i.id, pane_exit(Some(i), unreaped_for(i.id))?)))
            .collect();
        for (id, code) in exits {
            self.told.push(id);
            cx.emit(TeamEvent::Exited(id, code));
        }
        let info = self.info.iter().find(|i| i.id == lead);
        if let Some(code) = pane_exit(info, unreaped_for(lead))
            && !std::mem::replace(&mut self.ended, true)
        {
            cx.emit(TerminalEvent::Exited(code));
        }
    }
}

/// Keeps when tmux first listed each pane dead with no status, while it still does; whether any
/// is new. Listings come about every second while any pane changes.
fn note_unreaped(unreaped: &mut HashMap<PaneId, Instant>, info: &[PaneInfo], now: Instant) -> bool {
    let unreaped_now = |i: &&PaneInfo| i.dead && i.exit.is_none();
    unreaped.retain(|id, _| info.iter().filter(unreaped_now).any(|i| i.id == *id));
    let before = unreaped.len();
    for pane in info.iter().filter(unreaped_now) {
        unreaped.entry(pane.id).or_insert(now);
    }
    unreaped.len() > before
}

/// How a pane exited, if it has: `pane` is how tmux lists it, `None` once it no longer does.
/// A pane dead with no status for [`UNREAPED_GRACE`] left cleanly.
fn pane_exit(pane: Option<&PaneInfo>, unreaped_for: Option<Duration>) -> Option<Option<i32>> {
    let Some(pane) = pane else {
        return Some(None);
    };
    let given_up = pane.dead && unreaped_for.is_some_and(|t| t >= UNREAPED_GRACE);
    pane.exit.or(given_up.then_some(Some(0)))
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
}

impl EventEmitter<TerminalEvent> for TeamsView {}

impl EventEmitter<TeamEvent> for TeamsView {}

impl Focusable for TeamsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TeamsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .size_full()
            .track_focus(&self.focus)
            .when_some(self.lead(), |team, lead| team.child(lead))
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
