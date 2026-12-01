use super::*;
use crate::agent::Session;

/// A pane's content: one terminal, or a whole Claude Code team in tmux.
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

    pub(super) fn element(&self) -> AnyElement {
        match self {
            PaneView::Terminal(view) => view.clone().into_any_element(),
            PaneView::Team(view) => view.clone().into_any_element(),
        }
    }
}

pub(super) struct Pane {
    pub(super) view: PaneView,
    /// What the pane runs and where; `launch.path` is its worktree.
    pub(super) launch: Launch,
    /// `Some` once the program exited, with its exit code when it has one.
    pub(super) exited: Option<Option<i32>>,
    /// Follows the agent's log; `None` where none can be read.
    pub(super) tracker: Option<Arc<Mutex<Tracker>>>,
    /// Token use as last read; for a team, the lead's.
    pub(super) usage: Option<Usage>,
    pub(super) _subscriptions: Vec<Subscription>,
}

impl Pane {
    pub(super) fn saved(&self) -> SavedPane {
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
            yolo: self.launch.yolo,
        }
    }

    /// Teammates still running in the pane's team, if it holds one.
    pub(super) fn teammates(&self, cx: &App) -> usize {
        match &self.view {
            PaneView::Team(_) => self.running(cx).saturating_sub(1),
            PaneView::Terminal(_) => 0,
        }
    }

    /// Whether the program, or a teammate, waits for the user, who isn't already in it.
    pub(super) fn waiting(&self, window: &Window, cx: &App) -> bool {
        match &self.view {
            PaneView::Terminal(view) => {
                let view = view.read(cx);
                Status::of(self.exited, view.needs_input(), view.has_focus(window))
                    == Status::NeedsInput
            }
            PaneView::Team(team) => self.exited.is_none() && team.read(cx).needs_input(window, cx),
        }
    }

    /// Whether the live program, or a teammate, rang or asks, whether the user is in it or not.
    pub(super) fn rang(&self, cx: &App) -> bool {
        self.exited.is_none()
            && match &self.view {
                PaneView::Terminal(view) => view.read(cx).needs_input(),
                PaneView::Team(team) => team.read(cx).rang(cx),
            }
    }

    /// How many programs the pane runs: a team counts each of its panes.
    pub(super) fn running(&self, cx: &App) -> usize {
        match (&self.view, self.exited) {
            (_, Some(_)) => 0,
            (PaneView::Terminal(_), None) => 1,
            (PaneView::Team(team), None) => team.read(cx).live_panes(),
        }
    }
}

impl Workspace {
    /// Starts `launch` in a new terminal for pane `id`.
    pub(super) fn new_pane(
        &mut self,
        id: PaneId,
        launch: Launch,
        resume: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Pane {
        let resumed = resume.and_then(|id| Tracker::resume(&launch, &id));
        let resuming = resumed.is_some();
        // A fresh id each new start: Claude refuses one it already has a log for.
        let tracker = resumed.or_else(|| Tracker::new(&launch));
        let session = tracker.as_ref().and_then(Tracker::session_id).map(|id| {
            if resuming {
                Session::Resume(id)
            } else {
                Session::Start(id)
            }
        });
        // The view takes focus itself on creation.
        let view = match launch.agent {
            // ponytail: a remote team needs tmux 3.2+ on the host and isn't checked for it.
            Agent::ClaudeTeams => {
                let command = teams::command(&launch, session);
                let again = teams::command(&launch, session);
                let host = launch.location.host.clone();
                PaneView::Team(cx.new(|cx| {
                    TeamsView::new(command, window, cx)
                        .with_respawn(again)
                        .with_image_host(host)
                }))
            }
            _ => PaneView::Terminal(cx.new(|cx| {
                // A shell's Ctrl+V is its own (quoted insert), so images go to agents only.
                let host = (launch.agent != Agent::Shell).then(|| launch.location.host.clone());
                TerminalView::new(launch.cwd(), launch.command(session), window, cx)
                    .with_image_host(host)
            })),
        };
        let handle = view.focus_handle(cx);
        let focus = cx.on_focus_in(&handle, window, move |this, window, cx| {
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
        });
        let mut subscriptions = vec![focus];
        match &view {
            PaneView::Terminal(view) => {
                let mut rang = false;
                subscriptions.extend([
                    cx.subscribe(view, move |this, _, event, cx| {
                        this.pane_exited(id, event, cx)
                    }),
                    // A background tab isn't painted, so its bell must wake the title bar, and
                    // the sidebar for a hidden worktree.
                    cx.observe(view, move |this, view, cx| {
                        let now = view.read(cx).needs_input();
                        if std::mem::replace(&mut rang, now) != now {
                            this.sync_sidebar(cx);
                            cx.notify();
                        }
                    }),
                ]);
            }
            PaneView::Team(view) => subscriptions.extend([
                cx.subscribe(view, move |this, _, event, cx| {
                    this.pane_exited(id, event, cx)
                }),
                // Teammates come and go.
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
            _subscriptions: subscriptions,
        }
    }

    /// Rereads the logs of live agent panes every 2 s, off the main thread.
    pub(super) fn watch_usage(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let Ok(trackers) = this.update(cx, |this, _| {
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
                    let mut changed = false;
                    for (id, usage) in read {
                        let pane = this
                            .all_tabs_mut()
                            .filter_map(Tab::panes_mut)
                            .find_map(|tab| tab.panes.get_mut(&id));
                        if let Some(pane) = pane
                            && pane.usage != Some(usage)
                        {
                            pane.usage = Some(usage);
                            changed = true;
                        }
                    }
                    if changed {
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

    pub(super) fn pane_exited(
        &mut self,
        id: PaneId,
        event: &TerminalEvent,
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
        pane.exited = Some(*code);
        self.sync_sidebar(cx);
        cx.notify();
    }

    /// Runs an exited pane of the active tab again, in place.
    pub(super) fn restart_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(old) = self
            .active_tab_mut()
            .and_then(Tab::panes_mut)
            .and_then(|tab| tab.panes.remove(&id))
        else {
            return;
        };
        let pane = self.new_pane(id, old.launch, None, window, cx);
        if let Some(tab) = self.active_tab_mut().and_then(Tab::panes_mut) {
            tab.panes.insert(id, pane);
        }
        self.sync_sidebar(cx);
        cx.notify();
    }

    /// Every pane with a program still running, with how many it runs.
    pub(super) fn live_panes<'a>(&'a self, cx: &'a App) -> impl Iterator<Item = (&'a Pane, usize)> {
        self.all_tabs()
            .filter_map(Tab::panes)
            .flat_map(|tab| tab.panes.values())
            .map(|pane| (pane, pane.running(cx)))
            .filter(|(_, n)| *n > 0)
    }

    /// Each running agent with how many panes run it, then token use: the active tab's, the
    /// share of context its focused pane fills, and all tabs' together.
    pub(super) fn status_usage(&self, cx: &Context<Self>) -> Div {
        let counts = Agent::ALL.into_iter().filter_map(|agent| {
            let n: usize = self
                .live_panes(cx)
                .filter(|(p, _)| p.launch.agent == agent)
                .map(|(_, n)| n)
                .sum();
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
            .child(
                div()
                    .id("token-usage")
                    .text_color(cx.theme().muted_foreground)
                    .child(self.usage_label())
                    .tooltip(|window, cx| {
                        Tooltip::new("Tokens in this tab · context used · tokens in all tabs")
                            .build(window, cx)
                    }),
            )
    }

    /// `45k · 23% · Σ 210k`; "—" for what no log tells, and only the sum with no tab shown.
    pub(super) fn usage_label(&self) -> String {
        let tokens = |panes: &HashMap<PaneId, Pane>| {
            panes
                .values()
                .filter_map(|pane| pane.usage.map(|u| u.tokens))
                .reduce(|a, b| a + b)
        };
        let all = self.all_tabs().filter_map(Tab::panes);
        let Some(total) = all
            .filter_map(|tab| tokens(&tab.panes))
            .reduce(|a, b| a + b)
        else {
            return "— tok".into();
        };
        let Some(tab) = self.active_tab() else {
            return format!("Σ {}", usage::short(total));
        };
        let tab = tab.panes();
        let here = tab.and_then(|tab| tokens(&tab.panes));
        let context = tab.and_then(|tab| tab.panes.get(&tab.focused)?.usage?.context);
        let here = here.map_or_else(|| "—".into(), usage::short);
        let context = context.map_or_else(String::new, |c| format!(" · {:.0}%", c * 100.0));
        format!("{here}{context} · Σ {}", usage::short(total))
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
                    .flat_map(|pane| std::iter::repeat_n(pane.launch.agent, pane.running(cx)))
                    .collect();
                let waiting = self.current.as_ref() != Some(key) && panes().any(|p| p.rang(cx));
                let status = WorktreeStatus {
                    agents,
                    tabs: set.tabs.len(),
                    waiting,
                };
                (key.clone(), status)
            })
            .collect();
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_status(status, cx));
    }
}
