use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Selectable as _, Sizable as _, StyledExt as _,
    TitleBar, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    menu::DropdownMenu as _,
    notification::Notification,
    resizable::{ResizableState, h_resizable, resizable_panel},
    status_bar::StatusBar,
    tooltip::{Tooltip, TooltipDefaults},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::Agent;
use crate::editor::{self, Choice, FileEvent, FileView, confirm};
use crate::files::{self, FilesPanel, OpenFile};
use crate::history::History;
use crate::new_tab::{self, Launch};
use crate::project::{self, Host, Location, Project};
use crate::quota::QuotaSummary;
use crate::sidebar::{ProjectsSidebar, WorktreeSelected};
use crate::teams::{self, Status, TeamsView};
use crate::terminal::{TerminalEvent, TerminalView};
use crate::usage::{self, Tracker, Usage};

actions!(
    workspace,
    [
        NewTab,
        SplitRight,
        SplitDown,
        ClosePane,
        ToggleSidebar,
        ToggleFiles,
        EndTeam
    ]
);

pub fn init(cx: &mut App) {
    TooltipDefaults::new()
        .with_show_delay(Duration::from_millis(400))
        .install(cx);
    crate::sidebar::init(cx);
    files::init(cx);
    editor::init(cx);
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-t", NewTab, None),
        KeyBinding::new("ctrl-shift-d", SplitRight, None),
        KeyBinding::new("ctrl-shift-e", SplitDown, None),
        KeyBinding::new("ctrl-shift-w", ClosePane, None),
        KeyBinding::new("ctrl-shift-b", ToggleSidebar, None),
        KeyBinding::new("ctrl-shift-f", ToggleFiles, None),
        KeyBinding::new("ctrl-enter", EndTeam, None),
    ]);
}

type PaneId = usize;

/// Split tree of one tab. A split's id is the id of the pane that created it,
/// so ids never repeat and key the resizable group's state.
#[derive(Clone, Debug)]
enum Layout {
    Pane(PaneId),
    Split {
        id: PaneId,
        axis: Axis,
        a: Box<Layout>,
        b: Box<Layout>,
    },
}

impl Layout {
    /// Replaces pane `target` with a split of itself and the new pane `new`.
    fn split(&mut self, target: PaneId, new: PaneId, axis: Axis) {
        match self {
            Layout::Pane(id) if *id == target => {
                *self = Layout::Split {
                    id: new,
                    axis,
                    a: Box::new(Layout::Pane(target)),
                    b: Box::new(Layout::Pane(new)),
                }
            }
            Layout::Pane(_) => {}
            Layout::Split { a, b, .. } => {
                a.split(target, new, axis);
                b.split(target, new, axis);
            }
        }
    }

    /// Removes pane `target`; a split left with one side becomes that side.
    fn remove(self, target: PaneId) -> Option<Layout> {
        match self {
            Layout::Pane(id) if id == target => None,
            Layout::Split { id, axis, a, b } => match (a.remove(target), b.remove(target)) {
                (Some(a), Some(b)) => Some(Layout::Split {
                    id,
                    axis,
                    a: Box::new(a),
                    b: Box::new(b),
                }),
                (a, b) => a.or(b),
            },
            pane => Some(pane),
        }
    }

    /// Pane ids in visual order.
    fn panes(&self) -> Vec<PaneId> {
        match self {
            Layout::Pane(id) => vec![*id],
            Layout::Split { a, b, .. } => [a.panes(), b.panes()].concat(),
        }
    }
}

/// A pane's content: one terminal, or a whole Claude Code team in tmux.
enum PaneView {
    Terminal(Entity<TerminalView>),
    Team(Entity<TeamsView>),
}

impl PaneView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            PaneView::Terminal(view) => view.focus_handle(cx),
            PaneView::Team(view) => view.focus_handle(cx),
        }
    }

    fn element(&self) -> AnyElement {
        match self {
            PaneView::Terminal(view) => view.clone().into_any_element(),
            PaneView::Team(view) => view.clone().into_any_element(),
        }
    }
}

struct Pane {
    view: PaneView,
    /// What the pane runs and where; `launch.path` is its worktree.
    launch: Launch,
    /// `Some` once the program exited, with its exit code when it has one.
    exited: Option<Option<i32>>,
    /// Follows the agent's log; `None` where none can be read.
    tracker: Option<Arc<Mutex<Tracker>>>,
    /// Token use as last read; for a team, the lead's.
    usage: Option<Usage>,
    _subscriptions: Vec<Subscription>,
}

impl Pane {
    /// Teammates still running in the pane's team, if it holds one.
    fn teammates(&self, cx: &App) -> usize {
        match &self.view {
            PaneView::Team(_) => self.running(cx).saturating_sub(1),
            PaneView::Terminal(_) => 0,
        }
    }

    /// Whether the program, or a teammate, waits for the user, who isn't already in it.
    fn waiting(&self, window: &Window, cx: &App) -> bool {
        match &self.view {
            PaneView::Terminal(view) => {
                let view = view.read(cx);
                Status::of(self.exited, view.needs_input(), view.has_focus(window))
                    == Status::NeedsInput
            }
            PaneView::Team(team) => self.exited.is_none() && team.read(cx).needs_input(window, cx),
        }
    }

    /// How many programs the pane runs: a team counts each of its panes.
    fn running(&self, cx: &App) -> usize {
        match (&self.view, self.exited) {
            (_, Some(_)) => 0,
            (PaneView::Terminal(_), None) => 1,
            (PaneView::Team(team), None) => team.read(cx).live_panes(),
        }
    }
}

struct PaneTab {
    /// Stable across reordering and closes, unlike an index; keys the history.
    id: usize,
    /// The agent the tab was opened with; names the tab.
    agent: Agent,
    layout: Layout,
    panes: HashMap<PaneId, Pane>,
    /// Divider sizes per split id. Kept here because gpui's keyed state is dropped
    /// whenever the group is not rendered (another tab showing).
    splits: HashMap<PaneId, Entity<ResizableState>>,
    /// The pane that last had focus; what a split or close acts on.
    focused: PaneId,
}

impl PaneTab {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.panes[&self.focused].view.focus_handle(cx)
    }
}

struct FileTab {
    id: usize,
    view: Entity<FileView>,
    _subscriptions: Vec<Subscription>,
}

/// Terminal tabs split into panes; a file tab holds one file.
enum Tab {
    Panes(PaneTab),
    File(FileTab),
}

impl Tab {
    fn id(&self) -> usize {
        match self {
            Tab::Panes(tab) => tab.id,
            Tab::File(tab) => tab.id,
        }
    }

    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            Tab::Panes(tab) => tab.focus_handle(cx),
            Tab::File(tab) => tab.view.focus_handle(cx),
        }
    }

    fn panes(&self) -> Option<&PaneTab> {
        match self {
            Tab::Panes(tab) => Some(tab),
            Tab::File(_) => None,
        }
    }

    fn panes_mut(&mut self) -> Option<&mut PaneTab> {
        match self {
            Tab::Panes(tab) => Some(tab),
            Tab::File(_) => None,
        }
    }
}

pub struct Workspace {
    sidebar: Entity<ProjectsSidebar>,
    files: Entity<FilesPanel>,
    tabs: Vec<Tab>,
    active: usize,
    history: History<usize>,
    next_pane: PaneId,
    /// The worktree selected in the sidebar; new tabs and splits open here.
    // ponytail: local worktrees only; a remote selection keeps the last local one.
    cwd: PathBuf,
    sidebar_open: bool,
    files_open: bool,
    quota: Entity<QuotaSummary>,
    _usage: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let launch_dir = std::env::current_dir().unwrap_or_else(|_| "/".into());
        let mut projects = project::load();
        if projects.is_empty() {
            projects.push(Project::local(launch_dir.clone()));
        }
        // Start where the sidebar starts: the first project's first local location.
        let cwd = projects
            .iter()
            .flat_map(|p| &p.locations)
            .find(|l| l.host == Host::Local)
            .map_or(launch_dir, |l| l.path.clone());
        let sidebar = cx.new(|cx| ProjectsSidebar::new(projects, window, cx));
        let local = Location {
            host: Host::Local,
            path: cwd.clone(),
        };
        let files = cx.new(|cx| FilesPanel::new(local, window, cx));
        // Pane headers show the sidebar's branch names.
        let refresh = cx.observe(&sidebar, |_, _, cx| cx.notify());
        let retarget = cx.subscribe(&sidebar, |this, _, event: &WorktreeSelected, cx| {
            if event.host() == &Host::Local {
                this.cwd = event.path().to_path_buf();
            }
            let worktree = Location {
                host: event.host().clone(),
                path: event.path().to_path_buf(),
            };
            this.files
                .update(cx, |files, cx| files.set_worktree(worktree, cx));
        });
        let open = cx.subscribe_in(&files, window, |this, _, event: &OpenFile, window, cx| {
            this.open_file(event.0.clone(), window, cx)
        });
        // Alt+F4 and the window manager's close; the title bar's own button asks the same.
        let workspace = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            workspace
                .update(cx, |this, cx| this.request_close(window, cx))
                .unwrap_or(true)
        });
        let mut this = Self {
            sidebar,
            files,
            tabs: Vec::new(),
            active: 0,
            history: History::default(),
            next_pane: 0,
            cwd,
            sidebar_open: true,
            files_open: true,
            quota: cx.new(QuotaSummary::new),
            _usage: Self::watch_usage(cx),
            _subscriptions: vec![refresh, retarget, open],
        };
        this.new_shell_tab(window, cx);
        this
    }

    fn next_pane_id(&mut self) -> PaneId {
        self.next_pane += 1;
        self.next_pane - 1
    }

    /// Starts `launch` in a new terminal for pane `id`.
    fn new_pane(
        &mut self,
        id: PaneId,
        launch: Launch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Pane {
        // A fresh one each start: Claude refuses a session id it already has a log for.
        let tracker = Tracker::new(&launch);
        let session_id = tracker.as_ref().and_then(Tracker::session_id);
        // The view takes focus itself on creation.
        let view =
            match launch.agent {
                // ponytail: a remote team needs tmux 3.2+ on the host and isn't checked for it.
                Agent::ClaudeTeams => {
                    let command = teams::command(&launch, session_id);
                    PaneView::Team(cx.new(|cx| TeamsView::new(command, window, cx)))
                }
                _ => PaneView::Terminal(cx.new(|cx| {
                    TerminalView::new(launch.cwd(), launch.command(session_id), window, cx)
                })),
            };
        let handle = view.focus_handle(cx);
        let focus = cx.on_focus_in(&handle, window, move |this, window, cx| {
            if let Some(tab) = this
                .tabs
                .iter_mut()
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
                    // A background tab isn't painted, so its bell must wake the title bar.
                    cx.observe(view, move |_, view, cx| {
                        let now = view.read(cx).needs_input();
                        if std::mem::replace(&mut rang, now) != now {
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
                    this.sync_agents(cx);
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
    fn watch_usage(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let Ok(trackers) = this.update(cx, |this, _| {
                    this.tabs
                        .iter()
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
                            .tabs
                            .iter_mut()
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
                        cx.notify();
                    }
                });
                if applied.is_err() {
                    break;
                }
            }
        })
    }

    fn pane_exited(&mut self, id: PaneId, event: &TerminalEvent, cx: &mut Context<Self>) {
        let TerminalEvent::Exited(code) = event;
        let Some(pane) = self
            .tabs
            .iter_mut()
            .filter_map(Tab::panes_mut)
            .find_map(|t| t.panes.get_mut(&id))
        else {
            return;
        };
        pane.exited = Some(*code);
        self.sync_agents(cx);
        cx.notify();
    }

    /// Runs an exited pane of the active tab again, in place.
    fn restart_pane(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(old) = self.tabs[self.active]
            .panes_mut()
            .and_then(|tab| tab.panes.remove(&id))
        else {
            return;
        };
        let pane = self.new_pane(id, old.launch, window, cx);
        if let Some(tab) = self.tabs[self.active].panes_mut() {
            tab.panes.insert(id, pane);
        }
        self.sync_agents(cx);
        cx.notify();
    }

    /// Every pane with a program still running, with how many it runs.
    fn live_panes<'a>(&'a self, cx: &'a App) -> impl Iterator<Item = (&'a Pane, usize)> {
        self.tabs
            .iter()
            .filter_map(Tab::panes)
            .flat_map(|tab| tab.panes.values())
            .map(|pane| (pane, pane.running(cx)))
            .filter(|(_, n)| *n > 0)
    }

    /// Each running agent with how many panes run it, then token use: the active tab's, the
    /// share of context its focused pane fills, and all tabs' together.
    fn status_usage(&self, cx: &Context<Self>) -> Div {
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

    /// `45k · 23% · Σ 210k`; "—" for what no log tells.
    fn usage_label(&self) -> String {
        let tokens = |panes: &HashMap<PaneId, Pane>| {
            panes
                .values()
                .filter_map(|pane| pane.usage.map(|u| u.tokens))
                .reduce(|a, b| a + b)
        };
        let all = self.tabs.iter().filter_map(Tab::panes);
        let Some(total) = all
            .filter_map(|tab| tokens(&tab.panes))
            .reduce(|a, b| a + b)
        else {
            return "— tok".into();
        };
        let tab = self.tabs.get(self.active).and_then(Tab::panes);
        let here = tab.and_then(|tab| tokens(&tab.panes));
        let context = tab.and_then(|tab| tab.panes.get(&tab.focused)?.usage?.context);
        let here = here.map_or_else(|| "—".into(), usage::short);
        let context = context.map_or_else(String::new, |c| format!(" · {:.0}%", c * 100.0));
        format!("{here}{context} · Σ {}", usage::short(total))
    }

    /// Tells the sidebar which agents run in which worktree.
    // ponytail: paths only, so a remote worktree at the same path as a local one shares its agents.
    fn sync_agents(&self, cx: &mut Context<Self>) {
        let agents = self
            .live_panes(cx)
            .flat_map(|(pane, n)| {
                std::iter::repeat_n((pane.launch.path.clone(), pane.launch.agent), n)
            })
            .collect();
        self.sidebar
            .update(cx, |sidebar, cx| sidebar.set_agents(agents, cx));
    }

    /// Opens a tab running `launch` and activates it.
    pub fn open_tab(&mut self, launch: Launch, window: &mut Window, cx: &mut Context<Self>) {
        let agent = launch.agent;
        let id = self.next_pane_id();
        let pane = self.new_pane(id, launch, window, cx);
        let tab_id = self.next_pane_id();
        self.tabs.push(Tab::Panes(PaneTab {
            id: tab_id,
            agent,
            layout: Layout::Pane(id),
            panes: HashMap::from([(id, pane)]),
            splits: HashMap::new(),
            focused: id,
        }));
        self.activate(self.tabs.len() - 1, cx);
        self.sync_agents(cx);
        cx.notify();
    }

    /// Splits the focused pane of the active tab; `axis` is the direction the panes line up in.
    /// A file tab doesn't split.
    pub fn split_pane(
        &mut self,
        axis: Axis,
        launch: Launch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs[self.active].panes().is_none() {
            return;
        }
        let id = self.next_pane_id();
        let pane = self.new_pane(id, launch, window, cx);
        let Some(tab) = self.tabs[self.active].panes_mut() else {
            return;
        };
        tab.layout.split(tab.focused, id, axis);
        tab.panes.insert(id, pane);
        tab.splits.insert(id, cx.new(|_| ResizableState::default()));
        tab.focused = id;
        self.sync_agents(cx);
        cx.notify();
    }

    /// Opens `path` in a file tab, or focuses the tab that already shows it.
    fn open_file(&mut self, file: Location, window: &mut Window, cx: &mut Context<Self>) {
        let open = self
            .tabs
            .iter()
            .position(|tab| matches!(tab, Tab::File(tab) if *tab.view.read(cx).file() == file));
        if let Some(ix) = open {
            return self.select_tab(ix, window, cx);
        }
        let files = self.files.clone();
        let root = files.read(cx).worktree().path.clone();
        let view = cx.new(|cx| FileView::new(file, root, files, window, cx));
        // The tab shows the file's unsaved state.
        let dirty = cx.observe(&view, |_, _, cx| cx.notify());
        let saved = cx.subscribe(&view, |this, _, FileEvent::Saved, cx| {
            this.files.update(cx, |files, cx| files.refresh(cx))
        });
        let id = self.next_pane_id();
        self.tabs.push(Tab::File(FileTab {
            id,
            view,
            _subscriptions: vec![dirty, saved],
        }));
        self.activate(self.tabs.len() - 1, cx);
        self.focus_active(window, cx);
    }

    fn new_tab_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (project, choices) = self.sidebar.read(cx).choices();
        let workspace = cx.weak_entity();
        new_tab::open(
            window,
            cx,
            &project,
            choices,
            &self.cwd,
            |_, _| None,
            move |launch, window, cx| {
                workspace
                    .update(cx, |this, cx| this.open_tab(launch, window, cx))
                    .ok();
            },
        );
    }

    /// A local shell in the selected worktree.
    fn shell_here(&self) -> Launch {
        Launch {
            location: Location {
                host: Host::Local,
                path: self.cwd.clone(),
            },
            path: self.cwd.clone(),
            agent: Agent::Shell,
        }
    }

    fn new_shell_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab(self.shell_here(), window, cx);
    }

    fn split_shell(&mut self, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        self.split_pane(axis, self.shell_here(), window, cx);
    }

    fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        // A hidden terminal that kept focus would keep eating keystrokes.
        window.focus(&self.tabs[self.active].focus_handle(cx), cx);
        if let Tab::File(tab) = &self.tabs[self.active] {
            let file = tab.view.read(cx).file().clone();
            self.files.update(cx, |files, cx| files.reveal(&file, cx));
        }
        cx.notify();
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.focus_active(window, cx);
    }

    fn toggle_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.files_open = !self.files_open;
        self.focus_active(window, cx);
    }

    fn select_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() {
            self.activate(ix, cx);
            self.focus_active(window, cx);
        }
    }

    /// Makes tab `ix` the active one: records it in the history and points the files panel
    /// at its worktree, remote or not.
    fn activate(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.active = ix;
        self.history.visit(self.tabs[ix].id());
        if let Some(tab) = self.tabs[ix].panes() {
            let launch = &tab.panes[&tab.focused].launch;
            let worktree = Location {
                host: launch.location.host.clone(),
                path: launch.path.clone(),
            };
            self.files
                .update(cx, |files, cx| files.set_worktree(worktree, cx));
        }
    }

    /// Back or forward to the previous or next active tab.
    fn navigate(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let id = if back {
            self.history.back()
        } else {
            self.history.forward()
        };
        if let Some(ix) = id.and_then(|id| self.tabs.iter().position(|t| t.id() == id)) {
            self.activate(ix, cx);
            self.focus_active(window, cx);
        }
    }

    fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let teammates = match self.tabs.get(ix) {
            None => return,
            Some(Tab::File(tab)) if tab.view.read(cx).is_dirty() => {
                return self.save_then_close(tab.view.clone(), window, cx);
            }
            Some(tab) => tab
                .panes()
                .map_or(0, |tab| tab.panes.values().map(|p| p.teammates(cx)).sum()),
        };
        self.end_team_then(teammates, window, cx, move |this, window, cx| {
            this.close_tab_now(ix, window, cx)
        });
    }

    /// Asks whether to save a file tab's changes before closing it; Enter never discards.
    fn save_then_close(
        &mut self,
        view: Entity<FileView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = view
            .read(cx)
            .file()
            .path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let title: SharedString = format!("Save changes to \"{name}\"?").into();
        let workspace = cx.weak_entity();
        let close = Rc::new(move |save: bool, window: &mut Window, cx: &mut App| {
            if save && let Err(e) = view.update(cx, |view, cx| view.write(false, cx)) {
                // Keep the tab, and the changes, when they couldn't be written.
                let message = format!("Couldn't save {name}: {e}");
                return window.push_notification(Notification::error(message), cx);
            }
            window.close_dialog(cx);
            workspace
                .update(cx, |this, cx| {
                    let ix = this
                        .tabs
                        .iter()
                        .position(|tab| matches!(tab, Tab::File(file) if file.view == view));
                    if let Some(ix) = ix {
                        this.close_tab_now(ix, window, cx);
                    }
                })
                .ok();
        });
        let focus = cx.focus_handle();
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                focus.focus(window, cx);
            }
            let (discard, save) = (Rc::clone(&close), Rc::clone(&close));
            modal
                .title(title.clone())
                .close_button(false)
                .w(rems(26.).to_pixels(window.rem_size()))
                .child(
                    div()
                        .track_focus(&focus)
                        .text_color(cx.theme().muted_foreground)
                        .child("Your changes will be lost if you don't save them."),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("discard")
                                .danger()
                                .label("Discard")
                                .on_click(move |_, window, cx| discard(false, window, cx)),
                        )
                        .child(
                            Button::new("save")
                                .primary()
                                .label("Save")
                                .on_click(move |_, window, cx| save(true, window, cx)),
                        ),
                )
        });
    }

    /// Whether the window may close now. With unsaved file tabs it asks first, and its
    /// Save all and Discard buttons close the window themselves.
    fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let dirty: Vec<_> = self
            .tabs
            .iter()
            .filter_map(|tab| match tab {
                Tab::File(tab) if tab.view.read(cx).is_dirty() => Some(tab.view.clone()),
                _ => None,
            })
            .collect();
        if dirty.is_empty() {
            return true;
        }
        let mut lines: Vec<SharedString> = dirty
            .iter()
            .map(|view| view.read(cx).relative_path().into())
            .collect();
        let title = match dirty.as_slice() {
            [view] => format!("Save changes to \"{}\"?", view.read(cx).name()),
            views => format!("Save changes to {} files?", views.len()),
        };
        lines.push("Your changes will be lost if you don't save them.".into());
        let discard = Rc::new(|window: &mut Window, _: &mut App| window.remove_window());
        let save_all = Rc::new(move |window: &mut Window, cx: &mut App| {
            for view in &dirty {
                if let Err(e) = view.update(cx, |view, cx| view.write(false, cx)) {
                    // Keep the window, and the files' changes, when one couldn't be written.
                    let name = view.read(cx).relative_path();
                    let message = format!("Couldn't save {name}: {e}");
                    return window.push_notification(Notification::error(message), cx);
                }
            }
            window.remove_window()
        });
        let choices: Vec<Choice> = vec![("Discard", true, discard), ("Save all", false, save_all)];
        confirm(window, cx, title.into(), lines, choices);
        false
    }

    fn close_tab_now(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        let closed = self.tabs.remove(ix).id();
        self.history.remove(closed);
        // ponytail: closing the last tab opens a fresh shell instead of an empty state.
        if self.tabs.is_empty() {
            self.new_shell_tab(window, cx);
        }
        if ix < self.active {
            self.active -= 1;
        }
        self.activate(self.active.min(self.tabs.len() - 1), cx);
        self.sync_agents(cx);
        self.focus_active(window, cx);
    }

    /// Closes pane `closing` of the active tab; the last pane of a tab closes the tab.
    fn close_pane(&mut self, closing: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs[self.active].panes() else {
            return self.close_tab(self.active, window, cx);
        };
        let teammates = tab.panes.get(&closing).map_or(0, |p| p.teammates(cx));
        self.end_team_then(teammates, window, cx, move |this, window, cx| {
            this.close_pane_now(closing, window, cx)
        });
    }

    fn close_pane_now(&mut self, closing: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs[self.active].panes_mut() else {
            return;
        };
        let order = tab.layout.panes();
        let Some(layout) = tab.layout.clone().remove(closing) else {
            return self.close_tab_now(self.active, window, cx);
        };
        if tab.focused == closing {
            // Focus falls to the pane before the closed one, or the next if it was first.
            let ix = order.iter().position(|&p| p == closing).unwrap_or(0);
            tab.focused = order[if ix == 0 { 1 } else { ix - 1 }];
        }
        tab.layout = layout;
        tab.panes.remove(&closing);
        self.sync_agents(cx);
        self.focus_active(window, cx);
    }

    /// Runs `close` at once when no teammates run, otherwise once the user confirms that
    /// ending the team stops them. Closing a team's pane ends its tmux session.
    fn end_team_then(
        &mut self,
        teammates: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
        close: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if teammates == 0 {
            return close(self, window, cx);
        }
        let workspace = cx.weak_entity();
        let end = Rc::new(move |window: &mut Window, cx: &mut App| {
            window.close_dialog(cx);
            workspace
                .update(cx, |this, cx| close(this, window, cx))
                .ok();
        });
        let body = match teammates {
            1 => "1 teammate will stop.".to_owned(),
            n => format!("{n} teammates will stop."),
        };
        let focus = cx.focus_handle();
        // Enter must never end the team: it cancels, and only the button or Ctrl+Enter ends it.
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                focus.focus(window, cx);
            }
            let (on_action, on_click) = (Rc::clone(&end), Rc::clone(&end));
            modal
                .title("End team session?")
                .close_button(false)
                .w(rems(26.).to_pixels(window.rem_size()))
                .child(
                    div()
                        .track_focus(&focus)
                        .on_action(move |_: &EndTeam, window, cx| on_action(window, cx))
                        .text_color(cx.theme().muted_foreground)
                        .child(body.clone()),
                )
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("end-team")
                                .danger()
                                .label("End team session")
                                .on_click(move |_, window, cx| on_click(window, cx)),
                        ),
                )
        });
    }

    /// Agent, status, worktree and the pane's actions; splits only on the focused pane.
    fn pane_header(
        &self,
        id: PaneId,
        pane: &Pane,
        focused: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let agent = pane.launch.agent;
        let path = &pane.launch.path;
        // The branch as the sidebar last loaded it; the directory name until then.
        let worktree = match self.sidebar.read(cx).worktree(path) {
            Some(w) => w
                .branch
                .clone()
                .unwrap_or_else(|| w.head.chars().take(7).collect()),
            None => path
                .file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned(),
        };
        let action = |id: (&'static str, PaneId), icon: IconName| {
            Button::new(id).icon(icon).ghost().xsmall()
        };
        let waiting = pane.waiting(window, cx);
        let status = match pane.exited {
            None if waiting => theme.warning,
            None => theme.success,
            Some(Some(0)) => theme.muted_foreground,
            Some(_) => theme.danger,
        };
        header_bar(agent, agent.label(), status, focused, cx)
            .when(waiting, |row| {
                row.child(div().text_color(status).child("· needs input"))
            })
            .when(pane.exited.is_some(), |row| {
                row.child(div().text_color(status).child("· exited"))
            })
            .child(
                Icon::new(IconName::GitBranch)
                    .size_3p5()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child(worktree),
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

    /// Figma's error callout for an exited pane; Enter-to-restart is a button here because
    /// the dead terminal still takes the keys.
    fn exit_callout(&self, id: PaneId, code: Option<i32>, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        let message = match code {
            Some(code) => format!("Process exited with code {code}. Ctrl+Shift+W closes the pane."),
            None => "Process exited. Ctrl+Shift+W closes the pane.".into(),
        };
        h_flex()
            .flex_shrink_0()
            .m_3()
            .px_2p5()
            .py_2()
            .gap_2()
            .rounded(theme.radius)
            .bg(theme.danger.opacity(0.12))
            .text_size(rems(0.8125))
            .child(
                Icon::new(IconName::TriangleAlert)
                    .size_4()
                    .text_color(theme.danger),
            )
            .child(div().flex_1().min_w_0().child(message))
            .child(
                Button::new(("restart-pane", id))
                    .label("Restart")
                    .outline()
                    .small()
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.restart_pane(id, window, cx)),
                    ),
            )
    }

    fn render_layout(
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
                // The terminal has no click handling of its own, so clicking a pane focuses it here,
                // unless a team inside already focused the teammate under the click.
                v_flex()
                    .size_full()
                    .border_1()
                    .border_color(if marked {
                        cx.theme().primary
                    } else {
                        transparent_black()
                    })
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        if !handle.contains_focused(window, cx) {
                            window.focus(&handle, cx)
                        }
                    })
                    .child(self.pane_header(*id, pane, tab.focused == *id, window, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .when(pane.exited.is_some(), |term| term.opacity(0.6))
                            .child(pane.view.element()),
                    )
                    .when_some(pane.exited, |pane, code| {
                        pane.child(self.exit_callout(*id, code, cx))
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

    fn tab(&self, ix: usize, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let active = ix == self.active;
        // The tab in front shows its own panes' headers.
        let waiting = !active
            && self.tabs[ix]
                .panes()
                .is_some_and(|tab| tab.panes.values().any(|p| p.waiting(window, cx)));
        h_flex()
            .id(("tab", ix))
            .h_full()
            .min_w_0()
            .gap_2()
            .pl_3()
            .pr_2()
            .border_r_1()
            .border_color(theme.border)
            .group("tab")
            .text_size(rems(0.8125))
            .map(|tab| {
                if active {
                    tab.bg(theme.background).font_medium()
                } else {
                    let hover = theme.list_hover;
                    tab.text_color(theme.muted_foreground)
                        .hover(move |tab| tab.bg(hover))
                }
            })
            // Keeps the title bar from turning a click into a window move.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.select_tab(ix, window, cx);
            }))
            .map(|row| match &self.tabs[ix] {
                Tab::Panes(tab) => row
                    .child(agent_tile(tab.agent, cx))
                    .child(div().min_w_0().truncate().child(tab.agent.label()))
                    .when(waiting, |row| {
                        row.child(
                            div()
                                .size(rems(0.4375))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(theme.warning),
                        )
                    }),
                Tab::File(tab) => {
                    let view = tab.view.read(cx);
                    let file = view.file();
                    let name = file
                        .path
                        .file_name()
                        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                    // Figma: a remote file is read-only and says where it lives.
                    let (icon, label) = match &file.host {
                        Host::Ssh(dest) => (IconName::Lock, format!("{name} · {dest}")),
                        Host::Local if view.is_dirty() => (IconName::File, format!("{name} ●")),
                        Host::Local => (IconName::File, name),
                    };
                    row.child(
                        Icon::new(icon)
                            .size_4()
                            .flex_shrink_0()
                            .text_color(theme.muted_foreground),
                    )
                    .child(div().min_w_0().truncate().child(label))
                }
            })
            .child(
                div()
                    .id(("close-tab", ix))
                    .flex_shrink_0()
                    .when(!active, |close| {
                        close
                            .invisible()
                            .group_hover("tab", |close| close.visible())
                    })
                    .child(
                        Icon::new(IconName::Close)
                            .size_3p5()
                            .text_color(theme.muted_foreground),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.close_tab(ix, window, cx);
                    })),
            )
    }

    /// One 32px row per Figma: logo, menu, sidebar toggle, tabs, new tab, drag space,
    /// files toggle, then the window controls TitleBar adds.
    fn title_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let pane = self.tabs[self.active].focus_handle(cx);
        let tabs: Vec<_> = (0..self.tabs.len())
            .map(|ix| self.tab(ix, window, cx))
            .collect();
        let (can_back, can_forward) = (self.history.can_go_back(), self.history.can_go_forward());
        let theme = cx.theme();
        // Figma's toggled fill is the selection colour, not gpui-kit's pressed grey.
        let toggled = theme.list_active;
        let icon_button =
            |id: &'static str, icon: IconName| Button::new(id).icon(icon).ghost().small().size_7();
        TitleBar::new()
            .on_close_window(cx.listener(|this, _, window, cx| {
                if this.request_close(window, cx) {
                    window.remove_window();
                }
            }))
            // gpui-kit's bar is 34px with a gradient and 12px inset; Figma's is a flat 32px with 8px.
            .h_8()
            .pl_2()
            .bg(theme.title_bar)
            .child(
                // Absolute so the tabs' width can't push TitleBar's non-shrinking bar, and the
                // window controls with it, off screen; tabs shrink, then clip.
                // ponytail: no tab scrolling, so with very many tabs the last ones are cut off.
                h_flex()
                    .absolute()
                    .size_full()
                    .gap_0p5()
                    .child(
                        div()
                            .size(rems(1.125))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius)
                            .bg(theme.primary)
                            .text_color(theme.primary_foreground)
                            .text_xs()
                            .font_medium()
                            .child("Q"),
                    )
                    .child(
                        icon_button("menu", IconName::Ellipsis)
                            .ml_2()
                            .tooltip("More actions")
                            .dropdown_menu(move |menu, _, _| {
                                menu.action_context(pane.clone())
                                    .menu("New tab", Box::new(NewTab))
                                    .menu("Split right", Box::new(SplitRight))
                                    .menu("Split down", Box::new(SplitDown))
                                    .separator()
                                    .menu("Close pane", Box::new(ClosePane))
                            }),
                    )
                    .child(
                        icon_button("toggle-sidebar", IconName::PanelLeft)
                            .tooltip_with_action(
                                if self.sidebar_open {
                                    "Hide sidebar"
                                } else {
                                    "Show sidebar"
                                },
                                &ToggleSidebar,
                                None,
                            )
                            .selected(self.sidebar_open)
                            .when(self.sidebar_open, |button| button.bg(toggled))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_sidebar(window, cx)),
                            ),
                    )
                    .child(
                        icon_button("go-back", IconName::ArrowLeft)
                            .ml_2()
                            .tooltip("Back")
                            .disabled(!can_back)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.navigate(true, window, cx)),
                            ),
                    )
                    .child(
                        icon_button("go-forward", IconName::ArrowRight)
                            .tooltip("Forward")
                            .disabled(!can_forward)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.navigate(false, window, cx)),
                            ),
                    )
                    .child(
                        h_flex()
                            .ml_2()
                            .h_full()
                            .min_w_0()
                            .overflow_hidden()
                            .children(tabs),
                    )
                    .child(
                        icon_button("new-tab", IconName::Plus)
                            .tooltip_with_action("New tab", &NewTab, None)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.new_tab_dialog(window, cx)),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        icon_button("toggle-files", IconName::PanelRight)
                            .mr_2()
                            .tooltip_with_action(
                                if self.files_open {
                                    "Hide files panel"
                                } else {
                                    "Show files panel"
                                },
                                &ToggleFiles,
                                None,
                            )
                            .selected(self.files_open)
                            .when(self.files_open, |button| button.bg(toggled))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_files(window, cx)),
                            ),
                    ),
            )
    }
}

pub(crate) const HEADER_HEIGHT: Rems = rems(1.875);

/// The start of every pane header, a team's panes included: agent, status dot and name.
pub(crate) fn header_bar(
    agent: Agent,
    name: impl IntoElement,
    status: Hsla,
    focused: bool,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    h_flex()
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
        .child(agent_tile(agent, cx))
        .child(
            div()
                .size(rems(0.4375))
                .flex_shrink_0()
                .rounded_full()
                .bg(status),
        )
        .child(name)
}

/// The agent's 12px glyph on a 16px tile.
fn agent_tile(agent: Agent, cx: &App) -> Div {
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

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title_bar = self.title_bar(window, cx);
        let content = match &self.tabs[self.active] {
            Tab::Panes(tab) => self.render_layout(tab, &tab.layout, window, cx),
            Tab::File(tab) => tab.view.clone().into_any_element(),
        };
        let theme = cx.theme();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_action(cx.listener(|this, _: &NewTab, window, cx| this.new_tab_dialog(window, cx)))
            .on_action(cx.listener(|this, _: &SplitRight, window, cx| {
                this.split_shell(Axis::Horizontal, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SplitDown, window, cx| {
                this.split_shell(Axis::Vertical, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ClosePane, window, cx| {
                match this.tabs[this.active].panes() {
                    Some(tab) => this.close_pane(tab.focused, window, cx),
                    None => this.close_tab(this.active, window, cx),
                }
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSidebar, window, cx| this.toggle_sidebar(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ToggleFiles, window, cx| this.toggle_files(window, cx)),
            )
            .child(title_bar)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .when(self.sidebar_open, |row| row.child(self.sidebar.clone()))
                    .child(div().flex_1().min_w_0().child(content))
                    .when(self.files_open, |row| row.child(self.files.clone())),
            )
            .child(
                StatusBar::new()
                    .left(self.quota.clone())
                    .right(self.status_usage(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
    use super::Layout;
    use gpui_kit::Axis;

    #[test]
    fn split_then_close_collapses() {
        let mut layout = Layout::Pane(0);
        layout.split(0, 1, Axis::Horizontal);
        layout.split(1, 2, Axis::Vertical);
        assert_eq!(layout.panes(), [0, 1, 2]);

        let layout = layout.remove(1).unwrap();
        assert_eq!(layout.panes(), [0, 2]);
        assert!(matches!(&layout, Layout::Split { b, .. } if matches!(**b, Layout::Pane(2))));

        let layout = layout.remove(0).unwrap();
        assert!(matches!(layout, Layout::Pane(2)));
        assert!(layout.remove(2).is_none());
    }
}
