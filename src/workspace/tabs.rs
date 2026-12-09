use std::cell::RefCell;
use std::path::PathBuf;

use super::pane::PaneView;
use super::*;
use crate::drag::landing;
use crate::tmux;

pub(super) struct PaneTab {
    /// Stable across reordering and closes, unlike an index; keys the history.
    pub(super) id: usize,
    pub(super) agent: Agent,
    pub(super) layout: Layout,
    pub(super) panes: HashMap<PaneId, Pane>,
    /// Kept here because gpui's keyed state is dropped
    /// whenever the group is not rendered (another tab showing).
    pub(super) splits: HashMap<PaneId, Entity<ResizableState>>,
    pub(super) focused: PaneId,
    pub(super) ratios: RefCell<HashMap<PaneId, f32>>,
}

impl PaneTab {
    fn ratio(&self, id: PaneId, cx: &App) -> f32 {
        if let Some(ratio) = self.ratios.borrow().get(&id) {
            return *ratio;
        }
        let sizes = self.splits[&id].read(cx).sizes();
        let total: f32 = sizes.iter().map(|size| size.as_f32()).sum();
        if total > 0. {
            sizes[0].as_f32() / total
        } else {
            0.5
        }
    }

    /// Teammates are kept only for a team that outlives Quay and isn't `ending`: a restored team
    /// starts without them.
    fn saved(&self, ending: bool, cx: &App) -> SavedTab {
        let mut gone = (self.panes.iter()).filter(|(_, p)| {
            p.mate
                .as_ref()
                .is_some_and(|m| ending || !m.outlives_quay())
        });
        let layout = gone.try_fold(self.layout.clone(), |layout, (id, _)| layout.remove(*id));
        let layout = layout.unwrap_or_else(|| self.layout.clone());
        SavedTab::Panes {
            agent: self.agent,
            layout: SavedLayout::of(&layout, &|id| self.panes[&id].saved(), &|id| {
                self.ratio(id, cx)
            }),
            focused: layout
                .panes()
                .iter()
                .position(|id| *id == self.focused)
                .unwrap_or(0),
        }
    }

    /// The lead pane of `team`, and its teammates' panes oldest first.
    fn team(&self, team: &Entity<TeamsView>) -> Option<(PaneId, Vec<PaneId>)> {
        let lead = self.panes.iter().find_map(|(id, pane)| match &pane.view {
            PaneView::Team(t) if t == team => Some(*id),
            _ => None,
        })?;
        let mut mates: Vec<PaneId> = (self.panes.iter())
            .filter(|(_, p)| p.mate.as_ref().is_some_and(|m| m.team == *team))
            .map(|(id, _)| *id)
            .collect();
        mates.sort_unstable();
        Some((lead, mates))
    }

    /// Lays the team out as Quay first does with `after` as its teammates, if the layout is still
    /// that with `before`.
    /// ponytail: a divider the user dragged counts as untouched and is reset; compare ratios too
    /// if that bothers anyone.
    fn relay_team(
        &mut self,
        lead: PaneId,
        before: &[PaneId],
        after: &[PaneId],
        cx: &mut App,
    ) -> bool {
        if !self.layout.same_shape(&layout::team(lead, before).0) {
            return false;
        }
        let (layout, ratios) = layout::team(lead, after);
        self.layout = layout;
        // A split's id names another split once teammates change, so none keeps its state.
        self.splits = (ratios.iter())
            .map(|(id, _)| (*id, cx.new(|_| ResizableState::default())))
            .collect();
        *self.ratios.borrow_mut() = ratios.into_iter().collect();
        true
    }

    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.panes[&self.focused].view.focus_handle(cx)
    }
}

pub(super) struct FileTab {
    pub(super) id: usize,
    pub(super) view: Entity<FileView>,
    pub(super) _subscriptions: Vec<Subscription>,
}

pub(super) struct DiffTab {
    pub(super) id: usize,
    pub(super) view: Entity<DiffView>,
}

pub(super) enum Tab {
    Panes(PaneTab),
    File(FileTab),
    Diff(DiffTab),
}

impl Tab {
    pub(super) fn id(&self) -> usize {
        match self {
            Tab::Panes(tab) => tab.id,
            Tab::File(tab) => tab.id,
            Tab::Diff(tab) => tab.id,
        }
    }

    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            Tab::Panes(tab) => tab.focus_handle(cx),
            Tab::File(tab) => tab.view.focus_handle(cx),
            Tab::Diff(tab) => tab.view.focus_handle(cx),
        }
    }

    pub(super) fn panes(&self) -> Option<&PaneTab> {
        match self {
            Tab::Panes(tab) => Some(tab),
            _ => None,
        }
    }

    pub(super) fn panes_mut(&mut self) -> Option<&mut PaneTab> {
        match self {
            Tab::Panes(tab) => Some(tab),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct TabSet {
    pub(super) tabs: Vec<Tab>,
    pub(super) active: usize,
    pub(super) history: History<usize>,
    /// The file tab a click replaces; it isn't kept until it is edited, saved or double-clicked.
    pub(super) preview: Option<usize>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Place {
    Show(usize),
    Replace(usize),
    New,
}

impl TabSet {
    /// `ending` when its tabs end with this save.
    fn saved(&self, worktree: &Location, ending: bool, cx: &App) -> SavedSet {
        let kept = |tab: &&Tab| !matches!(tab, Tab::Diff(_));
        SavedSet {
            worktree: worktree.clone(),
            // Diff tabs aren't kept, so the active one counts only the tabs that are.
            active: self.tabs[..self.active.min(self.tabs.len())]
                .iter()
                .filter(kept)
                .count()
                .min(self.tabs.iter().filter(kept).count().saturating_sub(1)),
            tabs: self
                .tabs
                .iter()
                .filter_map(|tab| match tab {
                    Tab::Panes(tab) => Some(tab.saved(ending, cx)),
                    Tab::File(tab) => Some(SavedTab::File {
                        file: tab.view.read(cx).file().clone(),
                    }),
                    Tab::Diff(_) => None,
                })
                .collect(),
        }
    }

    pub(super) fn active(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub(super) fn activate(&mut self, ix: usize) {
        self.active = ix;
        self.history.visit(self.tabs[ix].id());
    }

    pub(super) fn remove(&mut self, ix: usize) -> Tab {
        let tab = self.tabs.remove(ix);
        self.history.remove(tab.id());
        if self.preview == Some(tab.id()) {
            self.preview = None;
        }
        if ix < self.active {
            self.active -= 1;
        }
        if self.tabs.is_empty() {
            self.active = 0;
        } else {
            self.activate(self.active.min(self.tabs.len() - 1));
        }
        tab
    }

    pub(super) fn place(&self, shows: impl Fn(&Tab) -> bool) -> Place {
        if let Some(ix) = self.tabs.iter().position(shows) {
            Place::Show(ix)
        } else if let Some(ix) = self.tabs.iter().position(|t| Some(t.id()) == self.preview) {
            Place::Replace(ix)
        } else {
            Place::New
        }
    }

    /// Keeps tab `id` open if it is the preview; whether it was.
    pub(super) fn keep(&mut self, id: usize) -> bool {
        let was = self.preview == Some(id);
        if was {
            self.preview = None;
        }
        was
    }

    /// The same tab stays active. Whether it moved.
    pub(super) fn reorder(&mut self, from: usize, slot: usize) -> bool {
        let Some(to) = landing(self.tabs.len(), from, slot) else {
            return false;
        };
        let active = self.tabs[self.active].id();
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = self.tabs.iter().position(|t| t.id() == active).unwrap_or(0);
        true
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum TabDrop {
    /// Back on its own tab: the click that a small slip of the pointer turned into a drag.
    Select,
    Move(usize),
}

/// What dropping tab `from` of `len` in `slot` does, on a half of tab `on` (`None` off the tabs).
pub(super) fn tab_drop(len: usize, from: usize, on: Option<usize>, slot: usize) -> Option<TabDrop> {
    if len > 1 && from < len && on == Some(from) {
        return Some(TabDrop::Select);
    }
    landing(len, from, slot).map(TabDrop::Move)
}

pub(super) fn find_tab(sets: &HashMap<Location, TabSet>, id: usize) -> Option<(Location, usize)> {
    sets.iter().find_map(|(key, set)| {
        let ix = set.tabs.iter().position(|tab| tab.id() == id)?;
        Some((key.clone(), ix))
    })
}

impl Workspace {
    /// The selected worktree's tabs; `None` until it has had one.
    pub(super) fn set(&self) -> Option<&TabSet> {
        self.sets.get(self.current.as_ref()?)
    }

    pub(super) fn set_mut(&mut self) -> Option<&mut TabSet> {
        self.sets.get_mut(self.current.as_ref()?)
    }

    pub(super) fn active_tab(&self) -> Option<&Tab> {
        self.set()?.active()
    }

    pub(super) fn all_tabs(&self) -> impl Iterator<Item = &Tab> {
        self.sets.values().flat_map(|set| &set.tabs)
    }

    pub(super) fn all_tabs_mut(&mut self) -> impl Iterator<Item = &mut Tab> {
        self.sets.values_mut().flat_map(|set| &mut set.tabs)
    }

    pub fn open_tab(&mut self, launch: Launch, window: &mut Window, cx: &mut Context<Self>) {
        let key = Location {
            host: launch.location.host.clone(),
            path: launch.path.clone(),
        };
        let agent = launch.agent;
        let id = self.next_pane_id();
        let pane = self.new_pane(id, launch, None, window, cx);
        let tab_id = self.next_pane_id();
        let set = self.sets.entry(key).or_default();
        set.tabs.push(Tab::Panes(PaneTab {
            id: tab_id,
            agent,
            layout: Layout::Pane(id),
            panes: HashMap::from([(id, pane)]),
            splits: HashMap::new(),
            focused: id,
            ratios: RefCell::default(),
        }));
        set.activate(set.tabs.len() - 1);
        self.sync_sidebar(cx);
        self.save_tabs(cx);
        // The new view takes focus itself; a hidden one would keep eating keystrokes.
        self.focus_active(window, cx);
    }

    /// `axis` is the direction the panes line up in.
    pub fn split_pane(
        &mut self,
        axis: Axis,
        launch: Launch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab().and_then(Tab::panes).is_none() {
            return;
        }
        let id = self.next_pane_id();
        let pane = self.new_pane(id, launch, None, window, cx);
        let Some(tab) = self.active_tab_mut().and_then(Tab::panes_mut) else {
            return;
        };
        tab.layout.split(tab.focused, id, axis);
        tab.panes.insert(id, pane);
        tab.splits.insert(id, cx.new(|_| ResizableState::default()));
        tab.focused = id;
        self.sync_sidebar(cx);
        self.save_tabs(cx);
        cx.notify();
    }

    /// Puts teammate `mate` of the team led by pane `lead` in a pane of its own: where Quay
    /// first lays a team out while its layout is still that, else beside the newest teammate.
    pub(super) fn mate_joined(
        &mut self,
        lead: PaneId,
        team: Entity<TeamsView>,
        mate: tmux::PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((launch, session)) = (self.all_tabs().filter_map(Tab::panes)).find_map(|tab| {
            let lead = tab.panes.get(&lead)?;
            let launch = Launch {
                agent: Agent::ClaudeCode,
                ..lead.launch.clone()
            };
            Some((launch, lead.tmux.clone()?))
        }) else {
            return;
        };
        let id = self.next_pane_id();
        let Some(pane) = self.mate_pane(id, launch, team.clone(), mate, session, window, cx) else {
            return;
        };
        let Some(tab) = (self.all_tabs_mut().filter_map(Tab::panes_mut))
            .find(|tab| tab.panes.contains_key(&lead))
        else {
            return;
        };
        let Some((lead, mates)) = tab.team(&team) else {
            return;
        };
        let after = [mates.as_slice(), &[id]].concat();
        if !tab.relay_team(lead, &mates, &after, cx) {
            let (target, axis) = match mates.last() {
                Some(newest) => (*newest, Axis::Vertical),
                None => (lead, Axis::Horizontal),
            };
            tab.layout.split(target, id, axis);
            tab.splits.insert(id, cx.new(|_| ResizableState::default()));
        }
        tab.panes.insert(id, pane);
        self.sync_sidebar(cx);
        self.save_tabs(cx);
        cx.notify();
    }

    /// Closes teammate pane `id`, gone from tmux, laying the team out again if Quay's layout
    /// still holds. Focus stays where the user is unless it was in the teammate.
    pub(super) fn mate_left(&mut self, id: PaneId, window: &mut Window, cx: &mut Context<Self>) {
        let focused = window.focused(cx);
        let mut had_focus = false;
        let tab = (self.all_tabs_mut().filter_map(Tab::panes_mut))
            .find(|tab| tab.panes.contains_key(&id));
        if let Some(tab) = tab
            && let Some(team) = tab.panes[&id].mate.as_ref().map(|m| m.team.clone())
            && let Some((lead, mates)) = tab.team(&team)
        {
            had_focus = tab.panes[&id]
                .view
                .focus_handle(cx)
                .contains_focused(window, cx);
            // The new layout no longer holds the teammate to pick a neighbour by.
            if tab.focused == id {
                tab.focused = lead;
            }
            let after: Vec<PaneId> = mates.iter().copied().filter(|m| *m != id).collect();
            tab.relay_team(lead, &mates, &after, cx);
        }
        // Gone from tmux, so nothing to kill, and its id may be another pane's on a server
        // started again.
        if let Some(pane) =
            (self.all_tabs_mut().filter_map(Tab::panes_mut)).find_map(|tab| tab.panes.get_mut(&id))
        {
            pane.mate = None;
        }
        self.close_pane_now(id, window, cx);
        if !had_focus && let Some(focused) = focused {
            window.focus(&focused, cx);
        }
    }

    pub(super) fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        let set = self.set_mut()?;
        set.tabs.get_mut(set.active)
    }

    pub(super) fn open_file(
        &mut self,
        file: Location,
        keep: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = self.current.clone() else {
            return;
        };
        let place = self.set().map_or(Place::New, |set| {
            set.place(|tab| matches!(tab, Tab::File(tab) if *tab.view.read(cx).file() == file))
        });
        let root = self.files.read(cx).worktree().path.clone();
        match place {
            Place::Show(ix) => {
                if keep && let Some(id) = self.set().map(|set| set.tabs[ix].id()) {
                    self.keep_tab(id, cx);
                }
                return self.select_tab(ix, window, cx);
            }
            Place::Replace(ix) => {
                let id = self.sets[&key].tabs[ix].id();
                let tab = self.file_tab(id, file, root, window, cx);
                let set = self.sets.entry(key).or_default();
                set.tabs[ix] = tab;
                set.activate(ix);
                if keep {
                    set.keep(id);
                }
            }
            Place::New => {
                let id = self.add_file_tab(key.clone(), file, root, window, cx);
                if !keep {
                    self.sets.entry(key).or_default().preview = Some(id);
                }
            }
        }
        self.focus_active(window, cx);
        // File tabs count too: they block removing the worktree under an unsaved editor.
        self.sync_sidebar(cx);
        self.save_tabs(cx);
    }

    pub(super) fn keep_tab(&mut self, id: usize, cx: &mut Context<Self>) {
        if self.sets.values_mut().any(|set| set.keep(id)) {
            cx.notify();
        }
    }

    pub(super) fn open_diff(&mut self, path: String, staged: bool, cx: &mut Context<Self>) {
        let Some(key) = self.current.clone() else {
            return;
        };
        let open = self.set().and_then(|set| {
            set.tabs.iter().position(
                |tab| matches!(tab, Tab::Diff(tab) if tab.view.read(cx).shows(&key, &path, staged)),
            )
        });
        // Focus stays in the list that asked, so the next key can stage what was just reviewed.
        if let Some(ix) = open {
            if let Some(set) = self.set_mut() {
                set.activate(ix);
            }
        } else {
            let files = self.files.clone();
            let view = cx.new(|cx| DiffView::new(key.clone(), path, staged, files, cx));
            let id = self.next_pane_id();
            let set = self.sets.entry(key).or_default();
            set.tabs.push(Tab::Diff(DiffTab { id, view }));
            set.activate(set.tabs.len() - 1);
            self.sync_sidebar(cx);
        }
        self.save_tabs(cx);
        cx.notify();
    }

    fn add_file_tab(
        &mut self,
        key: Location,
        file: Location,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let id = self.next_pane_id();
        let tab = self.file_tab(id, file, root, window, cx);
        let set = self.sets.entry(key).or_default();
        set.tabs.push(tab);
        set.activate(set.tabs.len() - 1);
        id
    }

    fn file_tab(
        &mut self,
        id: usize,
        file: Location,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Tab {
        let files = self.files.clone();
        let view = cx.new(|cx| FileView::new(file, root, files, window, cx));
        // An edit keeps a preview tab open for good, so an undo back to the saved text doesn't
        // make it one again.
        let dirty = cx.observe(&view, move |this, view, cx| {
            if view.read(cx).is_dirty() {
                this.keep_tab(id, cx);
            }
            cx.notify()
        });
        let saved = cx.subscribe(&view, move |this, _, FileEvent::Saved, cx| {
            this.keep_tab(id, cx);
            this.files.update(cx, |files, cx| files.refresh(cx))
        });
        Tab::File(FileTab {
            id,
            view,
            _subscriptions: vec![dirty, saved],
        })
    }

    pub(super) fn new_tab_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.current.clone() else {
            return;
        };
        let name = self.worktree_name(&key, cx).into();
        let host = match &key.host {
            Host::Local => None,
            Host::Ssh(dest) => Some(dest.clone().into()),
        };
        let workspace = cx.weak_entity();
        new_tab::open(
            window,
            cx,
            name,
            host,
            key,
            crate::agent::look_up,
            move |launch, window, cx| {
                workspace
                    .update(cx, |this, cx| {
                        // The worktree may have been switched away from, or removed, meanwhile.
                        if this.current.as_ref() == Some(&launch.location) {
                            this.open_tab(launch, window, cx)
                        } else {
                            // Closing the dialog handed focus back to the old worktree's pane.
                            this.focus_active(window, cx)
                        }
                    })
                    .ok();
            },
        );
    }

    pub(super) fn shell_here(&self) -> Option<Launch> {
        let key = self.current.clone()?;
        Some(Launch {
            path: key.path.clone(),
            location: key,
            agent: Agent::Shell,
            yolo: false,
        })
    }

    pub(super) fn split_shell(&mut self, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(launch) = self.shell_here() {
            self.split_pane(axis, launch, window, cx);
        }
    }

    pub(super) fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        // A hidden terminal that kept focus would keep eating keystrokes; with no tab, the
        // workspace holds focus so its shortcuts still work.
        match self.active_tab() {
            Some(tab) => {
                window.focus(&tab.focus_handle(cx), cx);
                if let Tab::File(tab) = tab {
                    let file = tab.view.read(cx).file().clone();
                    self.files.update(cx, |files, cx| files.reveal(&file, cx));
                }
            }
            None => window.focus(&self.focus, cx),
        }
        cx.notify();
    }

    pub(super) fn switch_worktree(
        &mut self,
        worktree: Option<Location>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.files
            .update(cx, |files, cx| files.set_worktree(worktree.clone(), cx));
        self.ports.update(cx, |ports, cx| {
            ports.set_host(worktree.as_ref().map(|w| w.host.clone()), cx)
        });
        self.quota.update(cx, |quota, cx| {
            quota.set_host(
                worktree
                    .as_ref()
                    .map_or(Host::Local, |loc| loc.host.clone()),
                cx,
            )
        });
        self.current = worktree;
        let saved = self
            .current
            .as_ref()
            .and_then(|key| self.pending.remove(key));
        if let Some(saved) = saved {
            self.restore(saved, window, cx);
        }
        self.focus_active(window, cx);
        self.sync_sidebar(cx);
    }

    pub(super) fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        self.focus_active(window, cx);
    }

    pub(super) fn toggle_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Like its disabled button: with nothing selected there is no panel to toggle.
        if self.current.is_none() {
            return;
        }
        self.files_open = !self.files_open;
        self.focus_active(window, cx);
    }

    pub(super) fn select_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(set) = self.set_mut()
            && ix < set.tabs.len()
        {
            set.activate(ix);
            self.focus_active(window, cx);
            self.save_tabs(cx);
        }
    }

    pub(super) fn move_tab(&mut self, id: usize, slot: usize, cx: &mut Context<Self>) {
        let Some(set) = self.set_mut() else {
            return;
        };
        if let Some(from) = set.tabs.iter().position(|tab| tab.id() == id)
            && set.reorder(from, slot)
        {
            self.save_tabs(cx);
            cx.notify();
        }
    }

    pub(super) fn drop_tab(
        &mut self,
        id: usize,
        on: Option<usize>,
        slot: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(set) = self.set() else {
            return;
        };
        let Some(from) = set.tabs.iter().position(|tab| tab.id() == id) else {
            return;
        };
        match tab_drop(set.tabs.len(), from, on, slot) {
            Some(TabDrop::Select) => self.select_tab(from, window, cx),
            Some(TabDrop::Move(_)) => self.move_tab(id, slot, cx),
            None => {}
        }
    }

    pub(super) fn shift_tab(&mut self, right: bool, cx: &mut Context<Self>) {
        let Some(set) = self.set() else {
            return;
        };
        let slot = if right {
            Some(set.active + 2)
        } else {
            set.active.checked_sub(1)
        };
        if let Some((id, slot)) = set.active().map(Tab::id).zip(slot) {
            self.move_tab(id, slot, cx);
        }
    }

    pub(super) fn navigate(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(set) = self.set_mut() else {
            return;
        };
        let id = if back {
            set.history.back()
        } else {
            set.history.forward()
        };
        if let Some(ix) = id.and_then(|id| set.tabs.iter().position(|t| t.id() == id)) {
            set.activate(ix);
            self.focus_active(window, cx);
            self.save_tabs(cx);
        }
    }

    pub(super) fn close_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.set().and_then(|set| set.tabs.get(ix)) else {
            return;
        };
        let id = tab.id();
        let teammates = match tab {
            Tab::File(tab) if tab.view.read(cx).is_dirty() => {
                return self.save_then_close(tab.view.clone(), window, cx);
            }
            tab => tab
                .panes()
                .map_or(0, |tab| tab.panes.values().map(|p| p.teammates(cx)).sum()),
        };
        self.end_team_then(teammates, window, cx, move |this, window, cx| {
            this.close_tab_now(id, window, cx)
        });
    }

    /// Closes tab `id` in whichever worktree holds it: a confirmation may outlive a switch.
    pub(super) fn close_tab_now(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((key, ix)) = find_tab(&self.sets, id) else {
            return;
        };
        let mut leaving = Vec::new();
        if let Some(set) = self.sets.get_mut(&key)
            && let Tab::Panes(tab) = set.remove(ix)
        {
            tab.panes.values().for_each(|pane| pane.end());
            leaving = self.leaving(&tab.panes, cx);
        }
        self.save_usage(leaving, None);
        self.sync_sidebar(cx);
        self.save_tabs(cx);
        if self.current.as_ref() == Some(&key) {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    pub(super) fn close_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(set) = self.set() else {
            return;
        };
        match set.active().map(Tab::panes) {
            Some(Some(tab)) => self.close_pane(tab.focused, window, cx),
            Some(None) => self.close_tab(set.active, window, cx),
            None => {}
        }
    }

    pub(super) fn close_pane(
        &mut self,
        closing: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.active_tab().and_then(Tab::panes) else {
            return;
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
        let Some((key, tab)) = self.sets.iter_mut().find_map(|(key, set)| {
            let tab = set
                .tabs
                .iter_mut()
                .filter_map(Tab::panes_mut)
                .find(|tab| tab.panes.contains_key(&closing))?;
            Some((key.clone(), tab))
        }) else {
            return;
        };
        let order = tab.layout.panes();
        let Some(layout) = tab.layout.clone().remove(closing) else {
            let id = tab.id;
            return self.close_tab_now(id, window, cx);
        };
        if tab.focused == closing {
            let ix = order.iter().position(|&p| p == closing).unwrap_or(0);
            tab.focused = order[if ix == 0 { 1 } else { ix - 1 }];
        }
        tab.layout = layout;
        let mut leaving = Vec::new();
        if let Some(pane) = tab.panes.remove(&closing) {
            pane.end();
            leaving = self.leaving([(&closing, &pane)], cx);
            self.header_widths.remove(&closing);
        }
        self.save_usage(leaving, None);
        self.sync_sidebar(cx);
        self.save_tabs(cx);
        if self.current.as_ref() == Some(&key) {
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    /// Puts `worktrees` to sleep once their unsaved files are saved or discarded and their teams
    /// may end: their tabs end, and come back the next time each is selected. `doing` opens the
    /// confirmations ("Sleeping app"). `disconnect` then returns that SSH location to not
    /// connected; Cancel leaves everything as it was.
    pub(super) fn sleep(
        &mut self,
        worktrees: Vec<Location>,
        doing: String,
        disconnect: Option<Location>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs = worktrees
            .iter()
            .filter_map(|w| self.sets.get(w))
            .flat_map(|set| &set.tabs);
        let dirty = dialogs::dirty(tabs, cx);
        if dirty.is_empty() {
            return self.sleep_teams(worktrees, doing, disconnect, window, cx);
        }
        let note =
            format!("{doing} closes them. Your changes will be lost if you don't save them.");
        let workspace = cx.weak_entity();
        dialogs::save_all_then(dirty, note, window, cx, move |window, cx| {
            workspace
                .update(cx, |this, cx| {
                    let (worktrees, doing) = (worktrees.clone(), doing.clone());
                    this.sleep_teams(worktrees, doing, disconnect.clone(), window, cx)
                })
                .ok();
        });
    }

    fn sleep_teams(
        &mut self,
        worktrees: Vec<Location>,
        doing: String,
        disconnect: Option<Location>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs = worktrees
            .iter()
            .filter_map(|w| self.sets.get(w))
            .flat_map(|set| &set.tabs);
        let teams = dialogs::teams(tabs, cx);
        let resume = match (teams.len(), disconnect.is_some()) {
            (1, false) => "The lead resumes without them when it wakes.",
            (_, false) => "The leads resume without them when it wakes.",
            (1, true) => "The lead resumes without them when its folder wakes.",
            (_, true) => "The leads resume without them when their folders wake.",
        };
        let teammates = dialogs::teammates_phrase(teams.iter().sum());
        let body = format!("{doing} stops {teammates}. {resume}");
        self.end_teams_then(teams.len(), body, window, cx, move |this, _, cx| {
            for worktree in &worktrees {
                this.sleep_now(worktree, cx);
            }
            if let Some(location) = &disconnect {
                this.sidebar
                    .update(cx, |sidebar, cx| sidebar.disconnected(location, cx));
            }
        });
    }

    /// Ends `worktree`'s tabs and keeps them in `pending`, which its next selection restores.
    pub(super) fn sleep_now(&mut self, worktree: &Location, cx: &mut Context<Self>) {
        let Some(set) = self.sets.remove(worktree) else {
            return;
        };
        let saved = set.saved(worktree, true, cx);
        if !saved.tabs.is_empty() {
            self.pending.insert(worktree.clone(), saved);
        }
        set.tabs
            .iter()
            .filter_map(Tab::panes)
            .flat_map(|tab| tab.panes.values())
            .for_each(Pane::end);
        let panes = set.tabs.iter().filter_map(Tab::panes);
        let leaving = self.leaving(panes.flat_map(|tab| &tab.panes), cx);
        self.save_usage(leaving, None);
        if self.current.as_ref() == Some(worktree) {
            self.sidebar.update(cx, |sidebar, cx| sidebar.deselect(cx));
        }
        self.sync_sidebar(cx);
        self.save_tabs(cx);
        cx.notify();
    }

    pub(super) fn apply_ratios(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.active_tab().and_then(Tab::panes) else {
            return;
        };
        // A split a closed pane took with it is never laid out.
        let splits = tab.layout.splits();
        tab.ratios.borrow_mut().retain(|id, _| splits.contains(id));
        let pending: Vec<_> = tab
            .ratios
            .borrow()
            .iter()
            .map(|(id, r)| (*id, *r))
            .collect();
        for (id, ratio) in pending {
            let state = tab.splits[&id].clone();
            if state.read(cx).container_size() > px(0.) {
                tab.ratios.borrow_mut().remove(&id);
                window.defer(cx, move |window, cx| {
                    state.update(cx, |state, cx| {
                        let size = state.container_size() * ratio;
                        state.resize_panel(0, size, window, cx)
                    })
                });
            } else {
                cx.on_next_frame(window, |_, _, cx| cx.notify());
            }
        }
    }

    fn restore(&mut self, saved: SavedSet, window: &mut Window, cx: &mut Context<Self>) {
        let key = saved.worktree;
        for tab in saved.tabs {
            match tab {
                SavedTab::File { file } => {
                    self.add_file_tab(key.clone(), file, key.path.clone(), window, cx);
                }
                SavedTab::Panes {
                    agent,
                    layout,
                    focused,
                } => {
                    let (mut ids, mut ratios) = (Vec::new(), Vec::new());
                    let mut layout = layout.build(&mut self.next_pane, &mut ids, &mut ratios);
                    let mut panes = HashMap::new();
                    let launch = |saved: &SavedPane| Launch {
                        location: key.clone(),
                        path: key.path.clone(),
                        agent: saved.agent,
                        yolo: saved.yolo,
                    };
                    let mut gone = Vec::new();
                    for (id, saved, lead) in saved::leads_first(ids) {
                        let launch = launch(&saved);
                        let pane = match (saved.mate, lead) {
                            (None, _) => Some(self.new_pane(id, launch, Some(saved), window, cx)),
                            (Some(mate), Some(lead)) => {
                                self.rejoin(id, launch, &panes[&lead], mate, window, cx)
                            }
                            (Some(_), None) => None,
                        };
                        match pane {
                            Some(pane) => {
                                panes.insert(id, pane);
                            }
                            None => gone.push(id),
                        }
                    }
                    for id in gone {
                        layout = layout.clone().remove(id).unwrap_or(layout);
                    }
                    if panes.is_empty() {
                        continue;
                    }
                    let order = layout.panes();
                    let tab_id = self.next_pane_id();
                    let set = self.sets.entry(key.clone()).or_default();
                    set.tabs.push(Tab::Panes(PaneTab {
                        id: tab_id,
                        agent,
                        focused: order[focused.min(order.len() - 1)],
                        layout,
                        panes,
                        splits: ratios
                            .iter()
                            .map(|(id, _)| (*id, cx.new(|_| ResizableState::default())))
                            .collect(),
                        ratios: RefCell::new(ratios.into_iter().collect()),
                    }));
                    set.activate(set.tabs.len() - 1);
                }
            }
        }
        if let Some(set) = self.sets.get_mut(&key)
            && !set.tabs.is_empty()
        {
            set.activate(saved.active.min(set.tabs.len() - 1));
        }
        self.sync_sidebar(cx);
        // A team saved without a tmux session got one.
        self.save_tabs(cx);
    }

    /// Teammate `mate` of the team `lead` runs, as pane `id`, if the team still has it.
    fn rejoin(
        &mut self,
        id: PaneId,
        launch: Launch,
        lead: &Pane,
        mate: tmux::PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Pane> {
        let (PaneView::Team(team), Some(session)) = (&lead.view, lead.tmux.clone()) else {
            return None;
        };
        let team = team.clone();
        team.update(cx, |team, cx| team.adopt(mate, cx))?;
        self.mate_pane(id, launch, team, mate, session, window, cx)
    }

    pub(super) fn save_tabs(&mut self, cx: &App) {
        let live = self
            .sets
            .iter()
            .map(|(key, set)| set.saved(key, false, cx))
            .collect();
        let sets = saved::merge(live, self.pending.values());
        if sets != self.written {
            if let Err(err) = saved::save(&sets) {
                eprintln!("quay: can't save tabs: {err}");
            }
            self.written = sets;
        }
    }
}

#[cfg(test)]
mod tests {
    // Not a glob: gpui_kit's `test` macro would shadow the std one.
    use super::{
        Agent, HashMap, Host, Layout, Location, PaneTab, Place, Tab, TabDrop, TabSet, find_tab,
        tab_drop,
    };

    fn tab(id: usize) -> Tab {
        Tab::Panes(PaneTab {
            id,
            agent: Agent::Shell,
            layout: Layout::Pane(id),
            panes: HashMap::new(),
            splits: HashMap::new(),
            focused: id,
            ratios: Default::default(),
        })
    }

    fn set(ids: &[usize], active: usize) -> TabSet {
        let mut set = TabSet {
            tabs: ids.iter().copied().map(tab).collect(),
            ..TabSet::default()
        };
        set.activate(active);
        set
    }

    fn at(path: &str) -> Location {
        Location {
            host: Host::Local,
            path: path.into(),
        }
    }

    #[test]
    fn find_tab_should_search_every_worktree() {
        let sets = HashMap::from([(at("/a"), set(&[1, 2], 0)), (at("/b"), set(&[3, 4], 0))]);
        assert_eq!(find_tab(&sets, 4), Some((at("/b"), 1)));
        assert_eq!(find_tab(&sets, 5), None);
    }

    #[test]
    fn remove_should_keep_the_active_tab_when_an_earlier_one_closes() {
        let mut set = set(&[1, 2, 3], 2);
        set.remove(0);
        assert_eq!(set.active().map(Tab::id), Some(3));
    }

    #[test]
    fn remove_should_fall_back_to_the_previous_tab_when_the_last_active_one_closes() {
        let mut set = set(&[1, 2, 3], 2);
        set.remove(2);
        assert_eq!(set.active().map(Tab::id), Some(2));
    }

    #[test]
    fn remove_should_leave_no_active_tab_when_the_set_empties() {
        let mut set = set(&[1], 0);
        set.remove(0);
        assert!(set.active().is_none() && !set.history.can_go_back());
    }

    #[test]
    fn place_should_show_an_open_file_else_replace_the_preview_else_open_a_tab() {
        let mut set = set(&[1, 2, 3], 0);
        assert_eq!(set.place(|tab| tab.id() == 3), Place::Show(2));
        assert_eq!(set.place(|_| false), Place::New);
        set.preview = Some(2);
        assert_eq!(set.place(|tab| tab.id() == 3), Place::Show(2));
        assert_eq!(set.place(|_| false), Place::Replace(1));
    }

    #[test]
    fn keep_should_end_the_preview_only_for_its_tab() {
        let mut set = set(&[1, 2], 0);
        set.preview = Some(2);
        assert!(!set.keep(1));
        assert!(set.keep(2));
        assert_eq!(set.place(|_| false), Place::New);
    }

    #[test]
    fn remove_should_end_the_preview_with_its_tab() {
        let mut set = set(&[1, 2], 0);
        set.preview = Some(2);
        set.remove(1);
        assert_eq!(set.preview, None);
    }

    fn ids(set: &TabSet) -> Vec<usize> {
        set.tabs.iter().map(Tab::id).collect()
    }

    #[test]
    fn tab_drop_should_select_on_either_half_of_the_dragged_tab() {
        let drops = (tab_drop(4, 2, Some(2), 2), tab_drop(4, 2, Some(2), 3));
        assert_eq!(drops, (Some(TabDrop::Select), Some(TabDrop::Select)));
    }

    #[test]
    fn tab_drop_should_not_select_on_the_neighbours_halves_of_the_same_slots() {
        assert_eq!(
            (tab_drop(4, 2, Some(1), 2), tab_drop(4, 2, Some(3), 3)),
            (None, None)
        );
    }

    #[test]
    fn tab_drop_should_move_elsewhere_as_landing_does() {
        let moves = [
            tab_drop(4, 2, Some(0), 0),
            tab_drop(4, 0, Some(2), 3),
            tab_drop(4, 0, None, 4),
        ];
        assert_eq!(moves, [0, 2, 3].map(|to| Some(TabDrop::Move(to))));
    }

    #[test]
    fn tab_drop_should_do_nothing_for_a_single_tab_or_a_slot_past_the_end() {
        let drops = (
            tab_drop(1, 0, Some(0), 0),
            tab_drop(1, 0, Some(0), 1),
            tab_drop(4, 2, None, 5),
        );
        assert_eq!(drops, (None, None, None));
    }

    #[test]
    fn reorder_should_move_the_tab_by_the_drop_rule() {
        let mut set = set(&[1, 2, 3, 4], 0);
        assert!(set.reorder(0, 4) && ids(&set) == [2, 3, 4, 1]);
        assert!(set.reorder(3, 1) && ids(&set) == [2, 1, 3, 4]);
        assert!(!set.reorder(1, 2) && ids(&set) == [2, 1, 3, 4]);
    }

    #[test]
    fn reorder_should_keep_the_active_tab_when_it_moves() {
        let mut set = set(&[1, 2, 3], 1);
        set.reorder(1, 0);
        assert_eq!(set.active().map(Tab::id), Some(2));
    }

    #[test]
    fn reorder_should_keep_the_active_tab_when_one_moves_past_it_from_before() {
        let mut set = set(&[1, 2, 3], 1);
        set.reorder(0, 3);
        assert_eq!(set.active().map(Tab::id), Some(2));
    }

    #[test]
    fn reorder_should_keep_the_active_tab_when_one_moves_past_it_from_after() {
        let mut set = set(&[1, 2, 3], 1);
        set.reorder(2, 0);
        assert_eq!(set.active().map(Tab::id), Some(2));
    }

    #[test]
    fn reorder_should_leave_the_preview_and_history_alone() {
        let mut set = set(&[1, 2, 3], 0);
        set.activate(2);
        set.preview = Some(2);
        set.reorder(1, 0);
        assert_eq!(set.preview, Some(2));
        assert_eq!(set.history.back(), Some(1));
        assert!(!set.history.can_go_back());
    }
}
