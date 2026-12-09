use std::path::Path;

use super::*;
use crate::agent::Session;
use crate::settings::{Appearance, UsageLabel};
use crate::teams::TeamEvent;
use crate::tmux::{self, ControlClient};
use crate::usage::Tokens;
use crate::usage::stats::Total;

pub(super) enum PaneView {
    Terminal(Entity<TerminalView>),
    Team(Entity<TeamsView>),
}

impl PaneView {
    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            PaneView::Terminal(view) => view.focus_handle(cx),
            PaneView::Team(view) => view.focus_handle(cx),
        }
    }

    /// The terminal the user types in: a team's is its lead's, once tmux lists it.
    pub(super) fn terminal(&self, cx: &App) -> Option<Entity<TerminalView>> {
        match self {
            PaneView::Terminal(view) => Some(view.clone()),
            PaneView::Team(team) => team.read(cx).lead(),
        }
    }

    pub(super) fn element(&self) -> AnyElement {
        match self {
            PaneView::Terminal(view) => view.clone().into_any_element(),
            PaneView::Team(view) => view.clone().into_any_element(),
        }
    }
}

pub(super) struct Pane {
    pub(super) view: PaneView,
    /// `launch.path` is its worktree.
    pub(super) launch: Launch,
    /// `Some` once the program exited, with its exit code when it has one.
    pub(super) exited: Option<Option<i32>>,
    /// `None` where no log can be read.
    pub(super) tracker: Option<Arc<Mutex<Tracker>>>,
    /// For a team, the lead's.
    pub(super) usage: Option<Usage>,
    /// The team's tmux session, saved from the start so a restored tab attaches to it.
    pub(super) tmux: Option<String>,
    pub(super) mate: Option<Mate>,
    pub(super) _subscriptions: Vec<Subscription>,
}

/// A teammate's pane: a tmux pane of its lead's team.
pub(super) struct Mate {
    pub(super) team: Entity<TeamsView>,
    pub(super) id: tmux::PaneId,
    client: Arc<ControlClient>,
    /// The team's tmux session.
    session: String,
}

impl Mate {
    /// Whether the team outlives Quay, for a restored tab to take the teammate back.
    pub(super) fn outlives_quay(&self) -> bool {
        self.client.persists()
    }
}

impl Pane {
    /// Where the pane runs, for the usage history; `team` is the session its tracker follows.
    fn usage_source(&self, sidebar: &ProjectsSidebar) -> history::Source {
        let location = &self.launch.location;
        history::Source {
            agent: self.launch.agent,
            host: location.host.clone(),
            project: sidebar
                .project_name(location)
                .map_or_else(|| location.folder_name(), str::to_owned),
            worktree: self.launch.path.clone(),
            team: self
                .tracker
                .as_ref()
                .and_then(|tracker| tracker.lock().ok()?.session().map(String::from)),
        }
    }

    pub(super) fn saved(&self) -> SavedPane {
        if let Some(mate) = &self.mate {
            return SavedPane {
                agent: self.launch.agent,
                session: None,
                tmux: Some(mate.session.clone()),
                mate: Some(mate.id),
                yolo: self.launch.yolo,
            };
        }
        let session = self
            .launch
            .agent
            .resumes()
            .then(|| {
                self.tracker
                    .as_ref()?
                    .lock()
                    .ok()?
                    .session()
                    .map(String::from)
            })
            .flatten();
        SavedPane {
            agent: self.launch.agent,
            session,
            tmux: self.tmux.clone(),
            mate: None,
            yolo: self.launch.yolo,
        }
    }

    /// Ends the pane's team, if it holds one, which quitting Quay would leave running; a
    /// teammate's ends only it.
    pub(super) fn end(&self) {
        if let Some(mate) = &self.mate {
            mate.client.kill_pane(mate.id);
        }
        if let Some(session) = &self.tmux {
            teams::end(&self.launch.location.host, "quay", session);
        }
    }

    /// The teammates still running beside a lead, even one that has exited.
    pub(super) fn teammates(&self, cx: &App) -> usize {
        match &self.view {
            PaneView::Team(team) => team.read(cx).live_mates(),
            PaneView::Terminal(_) => 0,
        }
    }

    /// Whether the program waits for the user, who isn't already in it.
    pub(super) fn waiting(&self, window: &Window, cx: &App) -> bool {
        self.view.terminal(cx).is_some_and(|view| {
            let view = view.read(cx);
            Status::of(self.exited, view.needs_input(), view.has_focus(window))
                == Status::NeedsInput
        })
    }

    /// Whether the live program rang or asks, whether the user is in it or not.
    pub(super) fn rang(&self, cx: &App) -> bool {
        self.exited.is_none()
            && (self.view.terminal(cx)).is_some_and(|view| view.read(cx).needs_input())
    }
}

impl Workspace {
    pub(super) fn new_pane(
        &mut self,
        id: PaneId,
        launch: Launch,
        saved: Option<SavedPane>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Pane {
        let (resume, mut tmux) = saved.map_or((None, None), |saved| (saved.session, saved.tmux));
        // A fresh id each new start: Claude refuses one it already has a log for.
        let tracker = resume
            .and_then(|id| Tracker::resume(&launch, &id))
            .or_else(|| Tracker::new(&launch));
        let session = tracker.as_ref().and_then(|tracker| {
            let id = tracker.session_id()?;
            Some(if tracker.logged() {
                Session::Resume(id)
            } else {
                Session::Start(id)
            })
        });
        // The view takes focus itself on creation.
        let view = match launch.agent {
            // ponytail: a remote team needs tmux 3.2+ on the host and isn't checked for it.
            Agent::ClaudeTeams => {
                let worktree = Location {
                    host: launch.location.host.clone(),
                    path: launch.path.clone(),
                };
                self.sweep(&worktree.host);
                let name = tmux.get_or_insert_with(teams::session_name);
                let command = teams::command(&launch, name, session);
                let again = teams::command(&launch, name, session);
                PaneView::Team(cx.new(|cx| {
                    TeamsView::new(command, window, cx)
                        .with_respawn(again)
                        .with_worktree(worktree)
                }))
            }
            _ => PaneView::Terminal(cx.new(|cx| {
                // A shell's Ctrl+V is its own (quoted insert), so images go to agents only.
                let host = (launch.agent != Agent::Shell).then(|| launch.location.host.clone());
                TerminalView::new(launch.cwd(), launch.command(session), window, cx)
                    .with_image_host(host)
            })),
        };
        let mut subscriptions = vec![self.follow_focus(id, &view.focus_handle(cx), window, cx)];
        match &view {
            PaneView::Terminal(view) => subscriptions.extend([
                cx.subscribe_in(view, window, move |this, _, event, window, cx| {
                    this.pane_exited(id, event, window, cx)
                }),
                self.follow_bell(view, cx),
            ]),
            PaneView::Team(view) => subscriptions.extend([
                cx.subscribe_in(view, window, move |this, _, event, window, cx| {
                    this.pane_exited(id, event, window, cx)
                }),
                cx.subscribe_in(view, window, move |this, team, event, window, cx| {
                    if let TeamEvent::Joined(mate) = event {
                        this.mate_joined(id, team.clone(), *mate, window, cx);
                    }
                }),
                cx.observe(view, |this, _, cx| {
                    this.sync_sidebar(cx);
                    cx.notify();
                }),
            ]),
        }
        Pane {
            view,
            launch,
            exited: None,
            tracker: tracker.map(|t| Arc::new(Mutex::new(t))),
            usage: None,
            tmux,
            mate: None,
            _subscriptions: subscriptions,
        }
    }

    /// Teammate `mate` of `team`'s, which runs tmux session `session`, as pane `id`: it exits and
    /// leaves on the team's word, as its terminal has no program of its own. `launch` is its
    /// lead's.
    #[expect(clippy::too_many_arguments, reason = "each is the teammate's own")]
    pub(super) fn mate_pane(
        &mut self,
        id: PaneId,
        launch: Launch,
        team: Entity<TeamsView>,
        mate: tmux::PaneId,
        session: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Pane> {
        let (view, client) = {
            let team = team.read(cx);
            (team.view(mate)?, team.client()?)
        };
        let subscriptions = vec![
            self.follow_focus(id, &view.focus_handle(cx), window, cx),
            self.follow_bell(&view, cx),
            cx.subscribe_in(
                &team,
                window,
                move |this, _, event, window, cx| match event {
                    TeamEvent::Exited(m, code) if *m == mate => {
                        this.pane_exited(id, &TerminalEvent::Exited(*code), window, cx)
                    }
                    TeamEvent::Left(m) if *m == mate => this.mate_left(id, window, cx),
                    _ => {}
                },
            ),
        ];
        Some(Pane {
            view: PaneView::Terminal(view),
            launch,
            exited: None,
            tracker: None,
            usage: None,
            tmux: None,
            mate: Some(Mate {
                team,
                id: mate,
                client,
                session,
            }),
            _subscriptions: subscriptions,
        })
    }

    fn follow_focus(
        &mut self,
        id: PaneId,
        handle: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.on_focus_in(handle, window, move |this, window, cx| {
            if let Some(tab) = this
                .all_tabs_mut()
                .filter_map(Tab::panes_mut)
                .find(|t| t.panes.contains_key(&id))
            {
                tab.focused = id;
                // Focus listeners run during the frame that already rendered the old marker;
                // notify on the next frame, or the border and split buttons wait for input.
                cx.on_next_frame(window, |_, _, cx| cx.notify());
            }
        })
    }

    /// A background tab isn't painted, so its bell must wake the title bar, and the sidebar for
    /// a hidden worktree.
    fn follow_bell(&mut self, view: &Entity<TerminalView>, cx: &mut Context<Self>) -> Subscription {
        let mut shown = (false, None);
        cx.observe(view, move |this, view, cx| {
            let view = view.read(cx);
            let now = (view.needs_input(), view.title());
            if shown != now {
                let rang = shown.0 != now.0;
                shown = now;
                if rang {
                    this.sync_sidebar(cx);
                }
                cx.notify();
            }
        })
    }

    /// Ends the teams `host` runs that no saved tab will attach to, once a run: locally before
    /// any tab is restored, so none resumes a lead still running there; over SSH off the main
    /// thread, once Quay connects there to start a team.
    pub(super) fn sweep(&mut self, host: &Host) {
        if !self.swept.insert(host.clone()) {
            return;
        }
        let keep = saved::teams(&self.written, host);
        match host {
            Host::Local => teams::sweep(host, "quay", &keep),
            Host::Ssh(_) => {
                let host = host.clone();
                std::thread::spawn(move || teams::sweep(&host, "quay", &keep));
            }
        }
    }

    /// Rereads the logs of live agent panes every 2 s, off the main thread, and writes what
    /// changed to the usage history at most every 30 s.
    pub(super) fn watch_usage(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut written = Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let Ok(trackers) = this.update(cx, |this, _| {
                    if written.elapsed() >= Duration::from_secs(30) {
                        this.save_usage(Vec::new(), None);
                        written = Instant::now();
                    }
                    this.all_tabs()
                        .filter_map(Tab::panes)
                        .flat_map(|tab| &tab.panes)
                        .filter(|(_, pane)| pane.exited.is_none())
                        .filter_map(|(id, pane)| Some((*id, pane.tracker.clone()?)))
                        .collect::<Vec<_>>()
                }) else {
                    break;
                };
                if trackers.is_empty() {
                    continue;
                }
                let read = cx
                    .background_executor()
                    .spawn(async move {
                        trackers
                            .into_iter()
                            .filter_map(|(id, tracker)| Some((id, tracker.lock().ok()?.refresh()?)))
                            .collect::<Vec<_>>()
                    })
                    .await;
                let applied = this.update(cx, |this, cx| {
                    let sidebar = this.sidebar.clone();
                    let mut changed = Vec::new();
                    for (id, usage) in read {
                        let pane = this
                            .all_tabs_mut()
                            .filter_map(Tab::panes_mut)
                            .find_map(|tab| tab.panes.get_mut(&id));
                        if let Some(pane) = pane
                            && pane.usage.as_ref() != Some(&usage)
                        {
                            let source = pane.usage_source(sidebar.read(cx));
                            changed.push((id, (source, usage.requests.clone())));
                            pane.usage = Some(usage);
                        }
                    }
                    if !changed.is_empty() {
                        this.unsaved.extend(changed);
                        this.save_tabs(cx);
                        cx.notify();
                    }
                });
                if applied.is_err() {
                    break;
                }
            }
        })
    }

    /// Sends the usage read since the last write to the writer, which reads the `leaving` panes'
    /// logs once more first: what they logged since the last 2 s read. `done` hears once it's
    /// written.
    pub(super) fn save_usage(&mut self, leaving: Vec<Leaving>, done: Option<mpsc::Sender<()>>) {
        let unsaved = std::mem::take(&mut self.unsaved);
        self.usage_writer.send((unsaved, leaving, done)).ok();
    }

    /// Those of `panes` with a log, for [`Self::save_usage`].
    pub(super) fn leaving<'a>(
        &self,
        panes: impl IntoIterator<Item = (&'a PaneId, &'a Pane)>,
        cx: &App,
    ) -> Vec<Leaving> {
        let sidebar = self.sidebar.read(cx);
        panes
            .into_iter()
            .filter_map(|(id, pane)| Some((*id, pane.usage_source(sidebar), pane.tracker.clone()?)))
            .collect()
    }

    pub(super) fn pane_exited(
        &mut self,
        id: PaneId,
        event: &TerminalEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let TerminalEvent::Exited(code) = event;
        let Some(pane) = self
            .all_tabs_mut()
            .filter_map(Tab::panes_mut)
            .find_map(|t| t.panes.get_mut(&id))
        else {
            return;
        };
        if !ends_as_shell(pane.launch.agent, *code) {
            pane.exited = Some(*code);
            self.sync_sidebar(cx);
            return cx.notify();
        }
        let mate = pane.mate.is_some();
        let launch = shell_launch(&pane.launch);
        let had_focus = pane.view.focus_handle(cx).contains_focused(window, cx);
        let focused = window.focused(cx);
        let shell = self.new_pane(id, launch, None, window, cx);
        let mut old = None;
        if let Some(tab) = self
            .all_tabs_mut()
            .filter_map(Tab::panes_mut)
            .find(|t| t.panes.contains_key(&id))
        {
            old = tab.panes.insert(id, shell);
            // Splits are always shells, so the agent that named the tab is gone; a teammate
            // didn't name it.
            if !mate {
                tab.agent = Agent::Shell;
            }
        }
        if let Some(old) = &old {
            old.end();
        }
        let leaving = self.leaving(old.iter().map(|old| (&id, old)), cx);
        self.save_usage(leaving, None);
        // The new terminal takes focus itself; give it back unless the agent had it.
        if !had_focus {
            match focused {
                Some(focused) => window.focus(&focused, cx),
                None => self.focus_active(window, cx),
            }
        }
        self.sync_sidebar(cx);
        self.save_tabs(cx);
        cx.notify();
    }

    /// Runs an exited pane of the active tab again, in place: a team as on restore, attached to
    /// its session if it still runs (a dropped ssh), other agents fresh.
    pub(super) fn restart_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        // Only the lead starts teammates.
        let Some(old) = self
            .active_tab_mut()
            .and_then(Tab::panes_mut)
            .filter(|tab| tab.panes.get(&id).is_some_and(|p| p.mate.is_none()))
            .and_then(|tab| tab.panes.remove(&id))
        else {
            return;
        };
        let saved = old.tmux.is_some().then(|| old.saved());
        let leaving = self.leaving([(&id, &old)], cx);
        self.save_usage(leaving, None);
        let pane = self.new_pane(id, old.launch, saved, window, cx);
        if let Some(tab) = self.active_tab_mut().and_then(Tab::panes_mut) {
            tab.panes.insert(id, pane);
        }
        self.sync_sidebar(cx);
        self.save_tabs(cx);
        cx.notify();
    }

    pub(super) fn live_panes(&self) -> impl Iterator<Item = &Pane> {
        self.all_tabs()
            .filter_map(Tab::panes)
            .flat_map(|tab| tab.panes.values())
            .filter(|pane| pane.exited.is_none())
    }

    pub(super) fn status_usage(&self, cx: &Context<Self>) -> Div {
        let counts = Agent::ALL.into_iter().filter_map(|agent| {
            let n = (self.live_panes())
                .filter(|p| p.launch.agent == agent)
                .count();
            (n > 0).then_some((agent, n))
        });
        h_flex()
            .gap_3()
            .text_xs()
            .children(counts.map(|(agent, n)| {
                h_flex()
                    .id(SharedString::from(format!("running-{}", agent.label())))
                    .gap_1p5()
                    .child(agent_tile(agent, cx))
                    .child(n.to_string())
                    .tooltip(move |window, cx| Tooltip::new(agent.label()).build(window, cx))
            }))
            .child({
                let summary = self.usage_summary();
                div()
                    .id("token-usage")
                    .text_color(cx.theme().muted_foreground)
                    .child(usage_label(&summary, cx.global::<Appearance>().usage))
                    .tooltip(move |window, cx| {
                        let summary = summary.clone();
                        Tooltip::element(move |_, cx| usage_tooltip(&summary, cx))
                            .py_1()
                            .build(window, cx)
                    })
            })
    }

    fn usage_summary(&self) -> UsageSummary {
        let total = |panes: &HashMap<PaneId, Pane>| {
            panes
                .values()
                .filter_map(|pane| Some(pane.usage.as_ref()?.total))
                .reduce(|a, b| a + b)
        };
        let tabs = || self.all_tabs().filter_map(Tab::panes);
        let mut unpriced: Vec<String> = tabs()
            .flat_map(|tab| tab.panes.values())
            .filter_map(|pane| pane.usage.as_ref())
            .flat_map(|usage| usage.unpriced.iter().cloned())
            .collect();
        unpriced.sort();
        unpriced.dedup();
        let shown = self.active_tab().map(Tab::panes);
        let tab = shown.flatten();
        UsageSummary {
            shown: shown.is_some(),
            tab: tab.and_then(|tab| total(&tab.panes)),
            context: tab.and_then(|tab| tab.panes.get(&tab.focused)?.usage.as_ref()?.context),
            all: tabs()
                .filter_map(|tab| total(&tab.panes))
                .reduce(|a, b| a + b),
            unpriced,
        }
    }

    /// Tells the sidebar what runs in each worktree, how many tabs it has, and whether a
    /// hidden one waits for the user; the shown worktree's tabs say that themselves.
    pub(super) fn sync_sidebar(&self, cx: &mut Context<Self>) {
        let status = self
            .sets
            .iter()
            .map(|(key, set)| {
                let panes = || {
                    set.tabs
                        .iter()
                        .filter_map(Tab::panes)
                        .flat_map(|tab| tab.panes.values())
                };
                let agents = panes()
                    .filter(|pane| pane.exited.is_none())
                    .map(|pane| pane.launch.agent)
                    .collect();
                let waiting = self.current.as_ref() != Some(key) && panes().any(|p| p.rang(cx));
                let status = WorktreeStatus {
                    agents,
                    tabs: set.tabs.len(),
                    waiting,
                    asleep: 0,
                };
                (key.clone(), status)
            })
            .chain(self.pending.iter().map(|(key, set)| {
                let status = WorktreeStatus {
                    asleep: set.tabs.len(),
                    ..WorktreeStatus::default()
                };
                (key.clone(), status)
            }))
            .collect();
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_status(status, cx));
    }
}

/// Each pane's requests to write; a newer read of a pane replaces the older.
#[derive(Clone, Default)]
struct UsageSummary {
    /// Whether a tab is shown; its usage stays `None` until a log is found.
    shown: bool,
    tab: Option<Total>,
    /// The share of context the shown tab's focused pane fills.
    context: Option<f32>,
    all: Option<Total>,
    /// The models in any tab without a price, sorted.
    unpriced: Vec<String>,
}

fn usage_label(summary: &UsageSummary, counts: UsageLabel) -> String {
    let value = |total: &Total| match counts {
        UsageLabel::Tokens => usage::short(total.tokens.total()),
        UsageLabel::Cost => total.cost.to_string(),
    };
    let Some(all) = &summary.all else {
        return match counts {
            UsageLabel::Tokens => "— tok",
            UsageLabel::Cost => "—",
        }
        .into();
    };
    let all = value(all);
    if !summary.shown {
        return format!("Σ {all}");
    }
    let here = summary.tab.as_ref().map_or_else(|| "—".into(), value);
    let context = summary
        .context
        .map_or_else(String::new, |c| format!(" · {:.0}%", c * 100.0));
    format!("{here}{context} · Σ {all}")
}

fn usage_tooltip(summary: &UsageSummary, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let mono = theme.mono_font_family.clone();
    let cell = move |text: String| {
        div()
            .w(rems(4.))
            .text_right()
            .font_family(mono.clone())
            .child(text)
    };
    let label = move |text: &'static str| div().flex_1().text_color(muted).child(text);
    let columns: Vec<_> = summary
        .shown
        .then_some(summary.tab)
        .into_iter()
        .chain([summary.all])
        .collect();
    let line = |text: &'static str, value: &dyn Fn(&Total) -> String| {
        h_flex().child(label(text)).children(
            columns
                .iter()
                .map(|total| cell(total.as_ref().map_or_else(|| "—".into(), value))),
        )
    };
    let kind = |text, kind: fn(&Tokens) -> u64| line(text, &|t| usage::short(kind(&t.tokens)));
    let heading = if summary.shown {
        h_flex().justify_end().text_color(muted).children(
            ["This tab", "All tabs"].map(|title| div().w(rems(4.)).text_right().child(title)),
        )
    } else {
        h_flex().child("All tabs")
    };
    let footer = price_note(
        &summary.unpriced,
        summary.all.is_some_and(|all| all.cost.priced),
    );
    v_flex()
        .w(rems(if summary.shown || !summary.unpriced.is_empty() {
            13.
        } else {
            9.
        }))
        .gap_1()
        .text_xs()
        .line_height(rems(1.))
        .child(heading)
        .child(kind("Input", |t| t.input))
        .child(kind("Output", |t| t.output))
        .child(kind("Cache read", |t| t.cache_read))
        .child(kind("Cache write", |t| t.cache_write))
        .child(div().my_1().h_px().bg(theme.border))
        .child(line("Cost", &|t| t.cost.to_string()))
        .when(summary.shown, |table| {
            let context = summary
                .context
                .map_or_else(|| "—".into(), |c| format!("{:.0}%", c * 100.0));
            table.child(
                h_flex()
                    .child(label("Context used"))
                    .child(cell(context))
                    .child(div().w(rems(4.))),
            )
        })
        .child(div().text_color(muted).child(footer))
}

fn price_note(unpriced: &[String], priced: bool) -> String {
    let (models, verb) = match unpriced {
        [] => return "Costs at API prices.".into(),
        [model] => (model.clone(), "has"),
        [rest @ .., last] => (format!("{} and {last}", rest.join(", ")), "have"),
    };
    if priced {
        format!("~ leaves out {models}, which {verb} no price.")
    } else {
        format!("{models} {verb} no price.")
    }
}

pub(super) type Unsaved = HashMap<PaneId, (history::Source, Vec<Request>)>;

/// A pane that leaves: where its usage goes, and its log to read once more.
pub(super) type Leaving = (PaneId, history::Source, Arc<Mutex<Tracker>>);

/// Requests to write, the panes leaving, and who waits for them.
pub(super) type UsageWrite = (Unsaved, Vec<Leaving>, Option<mpsc::Sender<()>>);

/// Writes the usage history in the order sent, on a thread of its own: writes never hold up
/// the main thread, never land out of order, and quit can wait for them.
pub(super) fn usage_writer() -> mpsc::Sender<UsageWrite> {
    let (writer, writes) = mpsc::channel::<UsageWrite>();
    std::thread::spawn(move || {
        let Some(dir) = history::dir() else {
            return;
        };
        let mut batch = Unsaved::new();
        for (unsaved, leaving, done) in writes {
            batch.extend(unsaved);
            for (id, source, tracker) in leaving {
                if let Ok(mut tracker) = tracker.lock() {
                    batch.insert(id, (source, tracker.usage().requests));
                }
            }
            write_usage(&dir, &mut batch);
            if let Some(done) = done {
                done.send(()).ok();
            }
        }
    });
    writer
}

/// Writes `batch` to `dir` and empties it; a failed write keeps it for the next.
fn write_usage(dir: &Path, batch: &mut Unsaved) {
    if batch.is_empty() {
        return;
    }
    match history::save(dir, batch.values()) {
        Ok(()) => batch.clear(),
        Err(err) => eprintln!("quay: can't save usage: {err}"),
    }
}

/// Every agent exits 0 when the user ends it (Ctrl+C, Ctrl+D, `/exit`), and non-zero when it
/// can't start (127 not installed, 1 for an unknown `--resume`), which keeps its error. `None`
/// is a signal, or a team whose tmux died.
fn ends_as_shell(agent: Agent, code: Option<i32>) -> bool {
    agent != Agent::Shell && code == Some(0)
}

fn shell_launch(launch: &Launch) -> Launch {
    Launch {
        location: launch.location.clone(),
        path: launch.path.clone(),
        agent: Agent::Shell,
        yolo: launch.yolo,
    }
}

#[cfg(test)]
mod tests {
    // Not a glob: gpui_kit's `test` macro would shadow the std one.
    use chrono::NaiveDate;

    use super::{
        Agent, Host, Launch, Location, Request, Total, Unsaved, UsageLabel, UsageSummary,
        ends_as_shell, history, price_note, shell_launch, usage_label, write_usage,
    };
    use crate::usage::Tokens;

    fn total(input: u64, usd: Option<f64>) -> Option<Total> {
        Some(Total {
            tokens: Tokens {
                input,
                ..Tokens::default()
            },
            cost: usd.into(),
        })
    }

    fn summary() -> UsageSummary {
        UsageSummary {
            shown: true,
            tab: total(45_000, Some(1.84)),
            context: Some(0.23),
            all: total(210_000, Some(12.4)),
            unpriced: Vec::new(),
        }
    }

    #[test]
    fn usage_label_should_count_tokens_or_cost() {
        let summary = summary();
        assert_eq!(
            [UsageLabel::Tokens, UsageLabel::Cost].map(|counts| usage_label(&summary, counts)),
            ["45k · 23% · Σ 210k", "$1.84 · 23% · Σ $12.40"]
        );
    }

    #[test]
    fn usage_label_should_mark_a_partial_cost() {
        let partial = |t: Option<Total>| Some(t.unwrap() + total(10, None).unwrap());
        let summary = summary();
        let summary = UsageSummary {
            tab: partial(summary.tab),
            all: partial(summary.all),
            ..summary
        };
        assert_eq!(
            usage_label(&summary, UsageLabel::Cost),
            "~$1.84 · 23% · Σ ~$12.40"
        );
    }

    #[test]
    fn price_note_should_list_the_models_without_a_price() {
        let models = |n: usize| ["m1", "m2", "m3"].map(String::from)[..n].to_vec();
        assert_eq!(
            [(0, true), (1, true), (2, true), (3, false)]
                .map(|(n, priced)| price_note(&models(n), priced)),
            [
                "Costs at API prices.",
                "~ leaves out m1, which has no price.",
                "~ leaves out m1 and m2, which have no price.",
                "m1, m2 and m3 have no price.",
            ]
        );
    }

    #[test]
    fn usage_label_should_dash_what_no_log_tells() {
        let label = |summary: &UsageSummary| {
            [UsageLabel::Tokens, UsageLabel::Cost].map(|counts| usage_label(summary, counts))
        };
        let no_tab = UsageSummary {
            shown: false,
            ..summary()
        };
        assert_eq!(label(&no_tab), ["Σ 210k", "Σ $12.40"]);
        let no_log = UsageSummary {
            tab: None,
            context: None,
            ..summary()
        };
        assert_eq!(label(&no_log), ["— · Σ 210k", "— · Σ $12.40"]);
        assert_eq!(label(&UsageSummary::default()), ["— tok", "—"]);
    }

    fn agent_at(host: Host) -> Launch {
        Launch {
            location: Location {
                host,
                path: "/repo".into(),
            },
            path: "/repo/wt".into(),
            agent: Agent::Codex,
            yolo: true,
        }
    }

    #[test]
    fn shell_launch_should_open_a_local_shell_in_the_worktree() {
        let shell = shell_launch(&agent_at(Host::Local));
        assert_eq!(
            (shell.command(None), shell.cwd()),
            (None, "/repo/wt".into())
        );
    }

    #[test]
    fn shell_launch_should_open_a_remote_shell_over_ssh() {
        let shell = shell_launch(&agent_at(Host::Ssh("me@box".into())));
        let argv = shell.command(None).unwrap();
        assert_eq!(argv.last().unwrap(), r#"cd '/repo/wt' && exec "$SHELL" -l"#);
    }

    const AGENTS: [Agent; 4] = [
        Agent::ClaudeCode,
        Agent::ClaudeTeams,
        Agent::Codex,
        Agent::Antigravity,
    ];

    #[test]
    fn ends_as_shell_should_turn_an_agent_the_user_ended_into_a_shell() {
        assert!(
            AGENTS
                .into_iter()
                .all(|agent| ends_as_shell(agent, Some(0)))
        );
    }

    #[test]
    fn ends_as_shell_should_keep_the_error_of_an_agent_that_failed() {
        for code in [Some(1), Some(127), Some(130), None] {
            assert!(AGENTS.into_iter().all(|agent| !ends_as_shell(agent, code)));
        }
    }

    #[test]
    fn ends_as_shell_should_never_respawn_a_shell() {
        assert!(!ends_as_shell(Agent::Shell, Some(0)));
    }

    #[test]
    fn a_failed_usage_write_should_be_retried_with_the_newest_read() {
        let read = |input| {
            let source = history::Source {
                agent: Agent::Codex,
                host: Host::Local,
                project: "Quay".into(),
                worktree: "/repo/wt".into(),
                team: None,
            };
            let request = Request {
                session: "s".into(),
                model: "gpt-6.1-sol".into(),
                at: "2026-12-03T10:00:00Z".into(),
                tokens: Tokens {
                    input,
                    ..Tokens::default()
                },
            };
            (source, vec![request])
        };
        let dir = std::env::temp_dir().join(format!("quay-usage-retry-{}", std::process::id()));
        std::fs::write(&dir, "").unwrap();
        let mut batch = Unsaved::from([(0, read(1))]);
        write_usage(&dir, &mut batch);
        assert_eq!(batch.len(), 1);
        std::fs::remove_file(&dir).unwrap();
        batch.extend([(0, read(2))]);
        write_usage(&dir, &mut batch);
        let records = history::load(&dir, NaiveDate::MIN..=NaiveDate::MAX);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(batch.is_empty());
        assert_eq!(records[0].days[0].tokens.input, 2);
    }
}
