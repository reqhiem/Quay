use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    alert::Alert,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Escape, Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, PopupMenuItem},
    notification::Notification,
    skeleton::Skeleton,
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::Agent;
use crate::drag::landing;
use crate::project::{Host, Location, Project, Selection, Worktree};

actions!(sidebar, [ConfirmRemove, MoveProjectUp, MoveProjectDown]);

/// Set on a project card that isn't being renamed, so its keys take no terminal key.
const PROJECT_CARD: &str = "ProjectCard";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-enter", ConfirmRemove, None),
        KeyBinding::new("alt-up", MoveProjectUp, Some(PROJECT_CARD)),
        KeyBinding::new("alt-down", MoveProjectDown, Some(PROJECT_CARD)),
    ]);
    ssh_dialog::init(cx);
}
use crate::worktree;

/// Shared with the title bar so the tabs start at the sidebar's right edge.
pub const WIDTH: Rems = rems(17.5);

mod avatar;
mod forms;
mod host;
mod remove;
mod rename;
mod ssh_dialog;
mod state;
mod view;

use avatar::Avatar;
use host::{HostStatus, MAX_PROBES, TICK};
pub use state::{Disconnect, SleepFolder, WorktreeSelected, WorktreeStatus};
use state::{
    Load, LocationState, ProjectState, clicked_selection, connected, due_hosts, host_key,
    listing_selects, location_status, reorder, start_selection, tabs_phrase,
};

use forms::{FormClosed, NewWorktreeForm, SshFormClosed};
use rename::{Rename, Renaming};
use ssh_dialog::SshBrowser;
use view::ProjectGhost;

pub struct ProjectsSidebar {
    projects: Vec<ProjectState>,
    /// The id of the next project added; ids are never reused in a run.
    next_project: usize,
    dragging: Option<WeakEntity<ProjectGhost>>,
    selected: Option<Location>,
    /// The selection saved at the last run, until the first selection of this one.
    restore: Option<Selection>,
    /// The location a click opened, selected once listed unless another selection comes first.
    opening: Option<Location>,
    /// Set by the run's first selection: from then on a listing never selects, so it can't wake
    /// a folder put to sleep.
    chosen: bool,
    creating: Option<(Location, Entity<NewWorktreeForm>)>,
    status: HashMap<Location, WorktreeStatus>,
    /// Reachability by ssh destination, shared by every location on it.
    hosts: HashMap<String, HostStatus>,
    renaming: Option<Renaming>,
    /// Takes focus when a form closes, so app shortcuts keep working.
    focus: FocusHandle,
    _probes: Task<()>,
}

impl EventEmitter<WorktreeSelected> for ProjectsSidebar {}
impl EventEmitter<SleepFolder> for ProjectsSidebar {}
impl EventEmitter<Disconnect> for ProjectsSidebar {}

impl ProjectsSidebar {
    pub fn new(projects: Vec<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let probes = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let ticked = this.update_in(cx, |this, window, cx| {
                    if window.is_window_active() {
                        this.probe_due(cx);
                    }
                });
                if ticked.is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            focus: cx.focus_handle(),
            projects: Vec::new(),
            next_project: 0,
            dragging: None,
            selected: None,
            restore: crate::project::load_selection(),
            opening: None,
            chosen: false,
            creating: None,
            renaming: None,
            status: HashMap::new(),
            hosts: HashMap::new(),
            _probes: probes,
        };
        let expanded = this
            .restore
            .as_ref()
            .and_then(|r| {
                projects
                    .iter()
                    .position(|p| p.locations.contains(&r.location))
            })
            .unwrap_or(0);
        for (i, project) in projects.into_iter().enumerate() {
            this.push_project(project, i == expanded, false, cx);
        }
        this
    }

    /// `open` lists its SSH locations now, as for a project just added; else only local ones and
    /// the saved selection's are.
    fn push_project(
        &mut self,
        project: Project,
        expanded: bool,
        open: bool,
        cx: &mut Context<Self>,
    ) {
        if open {
            self.select_once_listed(&project.locations[0]);
        }
        let p = self.projects.len();
        self.next_project += 1;
        let locations = project
            .locations
            .into_iter()
            .map(|location| match open {
                true => LocationState::new(location),
                false => LocationState::at_start(location, self.restore.as_ref()),
            })
            .collect();
        self.projects.push(ProjectState {
            id: self.next_project,
            name: project.name,
            aliases: project.aliases,
            expanded,
            locations,
        });
        for l in 0..self.projects[p].locations.len() {
            let state = &self.projects[p].locations[l];
            let location = state.location.clone();
            if state.opened() {
                self.load(location, cx);
            } else {
                self.resolve_target(location, cx);
            }
        }
    }

    pub fn has_projects(&self) -> bool {
        !self.projects.is_empty()
    }

    pub fn add_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add project".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match picked.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) => return,
                Ok(Err(e)) => return notify_picker_failed(&this, e.to_string(), cx),
                Err(e) => return notify_picker_failed(&this, e.to_string(), cx),
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update(cx, |this, cx| {
                let known = this.projects.iter().any(|p| {
                    p.locations
                        .iter()
                        .any(|l| l.location.host == Host::Local && l.location.path == path)
                });
                if !known {
                    this.push_project(Project::local(path), true, true, cx);
                    this.save(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Moves project `id` to `slot`, the gap before project `slot` (the project count is after
    /// the last), and saves the order.
    fn move_project(
        &mut self,
        id: usize,
        slot: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !reorder(&mut self.projects, id, slot) {
            return;
        }
        // The name editor addresses its project by position, which this shifts.
        if self.renaming.take().is_some() {
            self.keep_focus(window, cx);
        }
        self.save(cx);
        cx.notify();
    }

    /// One place up, or down.
    fn shift_project(
        &mut self,
        id: usize,
        down: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let slot = self
            .projects
            .iter()
            .position(|p| p.id == id)
            .and_then(|from| {
                if down {
                    Some(from + 2)
                } else {
                    from.checked_sub(1)
                }
            });
        if let Some(slot) = slot {
            self.move_project(id, slot, window, cx);
        }
    }

    fn save(&self, cx: &mut Context<Self>) {
        let projects: Vec<Project> = self
            .projects
            .iter()
            .map(|p| Project {
                name: p.name.clone(),
                locations: p.locations.iter().map(|l| l.location.clone()).collect(),
                aliases: p.aliases.clone(),
            })
            .collect();
        let ticket = crate::project::save_ticket();
        cx.background_spawn(async move {
            if let Err(err) = crate::project::save(ticket, &projects) {
                eprintln!("quay: can't save projects: {err}");
            }
        })
        .detach();
    }

    pub fn set_status(
        &mut self,
        status: HashMap<Location, WorktreeStatus>,
        cx: &mut Context<Self>,
    ) {
        if self.status != status {
            self.status = status;
            cx.notify();
        }
    }

    /// Open tabs in location `l` of project `p`, its worktrees' included.
    fn location_tabs(&self, p: usize, l: usize) -> usize {
        let state = &self.projects[p].locations[l];
        location_status(&self.status, &state.location, &state.known)
            .map(|s| s.tabs)
            .sum()
    }

    /// The last listed worktree `key` names, in any project.
    pub fn worktree(&self, key: &Location) -> Option<&Worktree> {
        self.projects
            .iter()
            .flat_map(|p| &p.locations)
            .filter(|l| l.location.host == key.host)
            .flat_map(|l| &l.known)
            .find(|w| w.path == key.path)
    }

    /// The name of the project that lists worktree `key`.
    pub fn project_name(&self, key: &Location) -> Option<&str> {
        let lists = |l: &LocationState| {
            l.location.host == key.host
                && (l.location.path == key.path || l.known.iter().any(|w| w.path == key.path))
        };
        self.projects
            .iter()
            .find(|p| p.locations.iter().any(lists))
            .map(|p| p.name.as_str())
    }

    /// Holds focus on the sidebar when a closing form had it, or shortcuts go dead once the
    /// form's input is gone. A form that finishes in the background must not take focus
    /// from wherever the user went meanwhile.
    fn keep_focus(&self, window: &mut Window, cx: &mut App) {
        if self.focus.contains_focused(window, cx) || window.focused(cx).is_none() {
            self.focus.focus(window, cx);
        }
    }

    /// The only writer of `selected`, so the workspace hears of every change and the next run
    /// starts on it.
    fn select(&mut self, selected: Option<Location>, cx: &mut Context<Self>) {
        // Any pick, even of the current worktree, beats a location still being opened.
        self.opening = None;
        self.chosen |= selected.is_some();
        if self.selected != selected {
            self.renaming = None;
            self.restore = None;
            self.selected = selected.clone();
            let saved = selected.clone().and_then(|worktree| {
                let owner = self
                    .projects
                    .iter()
                    .flat_map(|p| &p.locations)
                    .find(|s| s.owns(&worktree))?;
                Some(Selection {
                    location: owner.location.clone(),
                    worktree,
                })
            });
            cx.background_spawn(async move {
                if let Err(err) = crate::project::save_selection(saved.as_ref()) {
                    eprintln!("quay: can't save the selection: {err}");
                }
            })
            .detach();
            cx.emit(WorktreeSelected(selected));
            cx.notify();
        }
    }

    /// Selects a location just added once it is listed, if nothing else is selected: listings
    /// select on their own only before the run's first selection.
    fn select_once_listed(&mut self, location: &Location) {
        if self.selected.is_none() && self.opening.is_none() {
            self.opening = Some(location.clone());
        }
    }

    /// Leaves nothing selected: the selected worktree went to sleep.
    pub fn deselect(&mut self, cx: &mut Context<Self>) {
        self.select(None, cx);
    }

    /// Returns `location` to not connected once its folders sleep. Its host keeps its status
    /// and probes while another opened location is on it.
    pub fn disconnected(&mut self, location: &Location, cx: &mut Context<Self>) {
        let mut owned = false;
        for state in self
            .projects
            .iter_mut()
            .flat_map(|p| &mut p.locations)
            .filter(|state| state.location == *location)
        {
            state.disconnect();
            owned |= self.selected.as_ref().is_some_and(|sel| state.owns(sel));
        }
        if self.opening.as_ref() == Some(location) {
            self.opening = None;
        }
        let projects = &self.projects;
        self.hosts.retain(|dest, _| connected(projects, dest));
        if owned {
            self.select(None, cx);
        }
        cx.notify();
    }

    /// Asks to put `location`'s worktrees to sleep, which then disconnects it.
    fn disconnect(&self, location: &Location, name: String, cx: &mut Context<Self>) {
        cx.emit(Disconnect {
            location: location.clone(),
            worktrees: self.worktrees_of(location),
            name,
        });
    }

    /// The location and its listed worktrees.
    fn worktrees_of(&self, location: &Location) -> Vec<Location> {
        let known = self
            .projects
            .iter()
            .flat_map(|p| &p.locations)
            .filter(|state| state.location == *location)
            .flat_map(|state| &state.known);
        std::iter::once(location.clone())
            .chain(known.map(|w| Location {
                host: location.host.clone(),
                path: w.path.clone(),
            }))
            .collect()
    }

    /// Where `location` is now: a removal shifts the positions of those after it.
    fn find_location(&self, location: &Location) -> Option<(usize, usize)> {
        self.projects.iter().enumerate().find_map(|(p, project)| {
            let l = project
                .locations
                .iter()
                .position(|state| state.location == *location)?;
            Some((p, l))
        })
    }

    /// Asks ssh what `location`'s host resolves to, which reads only local config, so the host's
    /// tooltip names it before any connection.
    fn resolve_target(&self, location: Location, cx: &mut Context<Self>) {
        let Host::Ssh(dest) = location.host.clone() else {
            return;
        };
        let task = cx.background_spawn(async move { crate::project::ssh_target(&dest) });
        cx.spawn(async move |this, cx| {
            let target = task.await;
            this.update(cx, |this, cx| {
                for state in this
                    .projects
                    .iter_mut()
                    .flat_map(|p| &mut p.locations)
                    .filter(|state| state.location == location)
                {
                    state.target.clone_from(&target);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn load(&self, location: Location, cx: &mut Context<Self>) {
        self.resolve_target(location.clone(), cx);
        let listed = location.clone();
        let task = cx.background_spawn(async move {
            let listing = worktree::list(&listed);
            let evidence = host::evidence(&listing);
            (listing.map_err(|e| e.to_string()), evidence)
        });
        cx.spawn(async move |this, cx| {
            let (result, evidence) = task.await;
            let ssh = matches!(evidence, Some(Err(_)));
            this.update(cx, |this, cx| {
                // Match by value: a removal meanwhile may have moved the location to another slot,
                // or taken it away.
                let mut listed = false;
                for state in this
                    .projects
                    .iter_mut()
                    .flat_map(|p| &mut p.locations)
                    .filter(|state| state.location == location)
                {
                    listed |= state.listed(&result, ssh);
                }
                // A faster listing must not take the start selection while the saved one loads.
                let waiting = this.restore.as_ref().is_some_and(|r| {
                    r.location != location && this.find_location(&r.location).is_some()
                });
                if let Some(picked) = clicked_selection(this.opening.as_ref(), &location, &result) {
                    this.opening = None;
                    if picked.is_some() && listed {
                        this.select(picked, cx);
                    }
                } else if listed
                    && listing_selects(
                        this.chosen,
                        this.selected.as_ref(),
                        this.opening.as_ref(),
                        waiting,
                    )
                {
                    let first = start_selection(this.restore.as_ref(), &location, &result);
                    this.select(first, cx);
                }
                if let (Host::Ssh(dest), Some(evidence)) = (&location.host, evidence) {
                    this.answered(dest, evidence, false, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Another ssh run on `dest` worked, so it needn't be probed for a while.
    pub fn host_answered(&mut self, dest: &str, cx: &mut Context<Self>) {
        self.answered(dest, Ok(()), false, cx);
    }

    fn probe_due(&mut self, cx: &mut Context<Self>) {
        let running = self.hosts.values().filter(|h| h.probing()).count();
        let due = due_hosts(&self.projects, &self.hosts, Instant::now());
        for dest in due.into_iter().take(MAX_PROBES.saturating_sub(running)) {
            self.probe(dest, false, cx);
        }
    }

    /// `asked` shows it as checking.
    fn probe(&mut self, dest: String, asked: bool, cx: &mut Context<Self>) {
        let status = self.hosts.entry(dest.clone()).or_default();
        let started = status.start(Instant::now(), asked);
        cx.notify();
        if !started {
            return;
        }
        let probed = dest.clone();
        let task = cx.background_spawn(async move { worktree::probe(&probed) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| this.answered(&dest, result, true, cx))
                .ok();
        })
        .detach();
    }

    /// A host that answers after a failure lists again the locations ssh couldn't reach, so its
    /// dot and their cards agree.
    fn answered(
        &mut self,
        dest: &str,
        result: Result<(), worktree::SshError>,
        probe: bool,
        cx: &mut Context<Self>,
    ) {
        let status = self.hosts.entry(dest.to_owned()).or_default();
        let back = if probe {
            status.finish(result, Instant::now())
        } else {
            status.record(result, Instant::now())
        };
        if back {
            let unreached: Vec<Location> = self
                .projects
                .iter()
                .flat_map(|p| &p.locations)
                .filter(|s| {
                    s.location.host == Host::Ssh(dest.to_owned())
                        && matches!(s.worktrees, Load::Failed { ssh: true, .. })
                })
                .map(|s| s.location.clone())
                .collect();
            for location in unreached {
                self.load(location, cx);
            }
        }
        cx.notify();
    }

    fn open(&mut self, location: &Location, cx: &mut Context<Self>) {
        let mut opened = false;
        for state in self
            .projects
            .iter_mut()
            .flat_map(|p| &mut p.locations)
            .filter(|state| state.location == *location)
        {
            opened |= state.open();
        }
        if opened {
            self.opening = Some(location.clone());
            self.load(location.clone(), cx);
            cx.notify();
        }
    }

    fn retry(&mut self, location: &Location, cx: &mut Context<Self>) {
        for state in self
            .projects
            .iter_mut()
            .flat_map(|p| &mut p.locations)
            .filter(|state| state.location == *location)
        {
            state.worktrees = Load::Loading;
        }
        self.load(location.clone(), cx);
        cx.notify();
    }

    fn new_worktree(&mut self, p: usize, l: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.creating.as_ref().is_some_and(|c| c.1.read(cx).busy) {
            return;
        }
        let state = &self.projects[p].locations[l];
        // The first listed worktree is the main checkout; the location itself may be a linked one.
        let repo = match &state.worktrees {
            Load::Loaded(list) if !list.is_empty() => list[0].path.clone(),
            _ => state.location.path.clone(),
        };
        let (host, location) = (state.location.host.label(), state.location.clone());
        let (listed, owner) = (location.clone(), location.clone());
        let form = cx.new(|cx| NewWorktreeForm::new(host, location, repo, window, cx));
        cx.subscribe_in(
            &form,
            window,
            move |this, _, event: &FormClosed, window, cx| {
                this.creating = None;
                this.keep_focus(window, cx);
                if event.created {
                    this.load(listed.clone(), cx);
                }
                cx.notify();
            },
        )
        .detach();
        self.creating = Some((owner, form));
        cx.notify();
    }

    /// Opens the "add SSH location" dialog for project `p`, or for a new project named after the
    /// remote folder.
    pub fn add_ssh_location(
        &mut self,
        p: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (title, existing) = match p.map(|p| &mut self.projects[p]) {
            Some(project) => {
                project.expanded = true;
                let existing = project
                    .locations
                    .iter()
                    .map(|l| l.location.clone())
                    .collect();
                (format!("Add SSH location to {}", project.name), existing)
            }
            None => ("Add SSH location".to_owned(), Vec::new()),
        };
        let browser = cx.new(|cx| SshBrowser::new(existing, window, cx));
        cx.subscribe_in(
            &browser,
            window,
            move |this, _, event: &SshFormClosed, window, cx| {
                this.keep_focus(window, cx);
                match (event.added.clone(), p) {
                    (Some(location), Some(p)) => {
                        this.projects[p]
                            .locations
                            .push(LocationState::new(location.clone()));
                        this.select_once_listed(&location);
                        this.load(location, cx);
                        this.save(cx);
                    }
                    (Some(location), None) => {
                        this.push_project(
                            Project {
                                name: location.folder_name(),
                                locations: vec![location],
                                aliases: Vec::new(),
                            },
                            true,
                            true,
                            cx,
                        );
                        this.save(cx);
                    }
                    (None, _) => {}
                }
                cx.notify();
            },
        )
        .detach();
        // The dialog hands focus back to whatever held it when it opened; hold it on the sidebar
        // so shortcuts keep working once it closes.
        self.focus.focus(window, cx);
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                let handle = browser.read(cx).host_focus(cx);
                handle.focus(window, cx);
            }
            modal
                .title(title.clone())
                .w(rems(30.).to_pixels(window.rem_size()))
                // Enter opens a folder here; only a focused button or Ctrl+Enter adds.
                .on_ok({
                    let browser = browser.clone();
                    move |_, window, cx| {
                        browser.update(cx, |browser, cx| browser.press_enter(window, cx));
                        false
                    }
                })
                .child(browser.clone())
        });
        cx.notify();
    }
}

fn notify_picker_failed(
    this: &WeakEntity<ProjectsSidebar>,
    error: String,
    cx: &mut AsyncWindowContext,
) {
    let message = format!("Couldn't open the folder picker: {error}");
    this.update_in(cx, |_, window, cx| {
        window.push_notification(Notification::error(message), cx);
    })
    .ok();
}

fn worktree_label(w: &Worktree) -> String {
    w.branch
        .clone()
        .unwrap_or_else(|| w.head.chars().take(7).collect())
}

#[cfg(test)]
mod tests;
