use super::*;

pub(super) struct PaneTab {
    /// Stable across reordering and closes, unlike an index; keys the history.
    pub(super) id: usize,
    /// The agent the tab was opened with; names the tab.
    pub(super) agent: Agent,
    pub(super) layout: Layout,
    pub(super) panes: HashMap<PaneId, Pane>,
    /// Divider sizes per split id. Kept here because gpui's keyed state is dropped
    /// whenever the group is not rendered (another tab showing).
    pub(super) splits: HashMap<PaneId, Entity<ResizableState>>,
    /// The pane that last had focus; what a split or close acts on.
    pub(super) focused: PaneId,
}

impl PaneTab {
    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.panes[&self.focused].view.focus_handle(cx)
    }
}

pub(super) struct FileTab {
    pub(super) id: usize,
    pub(super) view: Entity<FileView>,
    pub(super) _subscriptions: Vec<Subscription>,
}

/// Terminal tabs split into panes; a file tab holds one file.
pub(super) enum Tab {
    Panes(PaneTab),
    File(FileTab),
}

impl Tab {
    pub(super) fn id(&self) -> usize {
        match self {
            Tab::Panes(tab) => tab.id,
            Tab::File(tab) => tab.id,
        }
    }

    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            Tab::Panes(tab) => tab.focus_handle(cx),
            Tab::File(tab) => tab.view.focus_handle(cx),
        }
    }

    pub(super) fn panes(&self) -> Option<&PaneTab> {
        match self {
            Tab::Panes(tab) => Some(tab),
            Tab::File(_) => None,
        }
    }

    pub(super) fn panes_mut(&mut self) -> Option<&mut PaneTab> {
        match self {
            Tab::Panes(tab) => Some(tab),
            Tab::File(_) => None,
        }
    }
}

impl Workspace {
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
    pub(super) fn open_file(
        &mut self,
        file: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(super) fn new_tab_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
    pub(super) fn shell_here(&self) -> Launch {
        Launch {
            location: Location {
                host: Host::Local,
                path: self.cwd.clone(),
            },
            path: self.cwd.clone(),
            agent: Agent::Shell,
        }
    }

    pub(super) fn new_shell_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab(self.shell_here(), window, cx);
    }

    pub(super) fn split_shell(&mut self, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        self.split_pane(axis, self.shell_here(), window, cx);
    }

    pub(super) fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        // A hidden terminal that kept focus would keep eating keystrokes.
        window.focus(&self.tabs[self.active].focus_handle(cx), cx);
        if let Tab::File(tab) = &self.tabs[self.active] {
            let file = tab.view.read(cx).file().clone();
            self.files.update(cx, |files, cx| files.reveal(&file, cx));
        }
        cx.notify();
    }

    pub(super) fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.focus_active(window, cx);
    }

    pub(super) fn toggle_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.files_open = !self.files_open;
        self.focus_active(window, cx);
    }

    pub(super) fn select_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() {
            self.activate(ix, cx);
            self.focus_active(window, cx);
        }
    }

    /// Makes tab `ix` the active one: records it in the history and points the files panel
    /// at its worktree, remote or not.
    pub(super) fn activate(&mut self, ix: usize, cx: &mut Context<Self>) {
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
    pub(super) fn navigate(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(super) fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(super) fn close_tab_now(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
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
    pub(super) fn close_pane(
        &mut self,
        closing: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs[self.active].panes() else {
            return self.close_tab(self.active, window, cx);
        };
        let teammates = tab.panes.get(&closing).map_or(0, |p| p.teammates(cx));
        self.end_team_then(teammates, window, cx, move |this, window, cx| {
            this.close_pane_now(closing, window, cx)
        });
    }

    pub(super) fn close_pane_now(
        &mut self,
        closing: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
}
