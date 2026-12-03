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
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::Agent;
use crate::project::{Host, Location, Project, Selection, Worktree};

actions!(sidebar, [ConfirmRemove]);

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("ctrl-enter", ConfirmRemove, None)]);
}
use crate::worktree;

/// Shared with the title bar so the tabs start at the sidebar's right edge.
pub const WIDTH: Rems = rems(17.5);

mod avatar;
mod forms;
mod host;
mod remove;
mod rename;
mod state;
mod view;

use avatar::Avatar;
use host::{HostStatus, MAX_PROBES, TICK};
use state::{
    Load, LocationState, ProjectState, host_key, location_status, start_selection, tabs_phrase,
};
pub use state::{WorktreeSelected, WorktreeStatus};

use forms::{AddSshForm, FormClosed, NewWorktreeForm, SshFormClosed};
use rename::{Rename, Renaming};

pub struct ProjectsSidebar {
    projects: Vec<ProjectState>,
    selected: Option<Location>,
    /// The selection saved at the last run, until the first selection of this one.
    restore: Option<Selection>,
    /// The open "new worktree" form with the location it belongs to.
    creating: Option<(Location, Entity<NewWorktreeForm>)>,
    /// The open "add SSH location" form with the project it belongs to; `None` makes a new one.
    adding_ssh: Option<(Option<usize>, Entity<AddSshForm>)>,
    status: HashMap<Location, WorktreeStatus>,
    /// Reachability by ssh destination, shared by every location on it.
    hosts: HashMap<String, HostStatus>,
    /// The open inline name editor.
    renaming: Option<Renaming>,
    /// Takes focus when a form closes, so app shortcuts keep working.
    focus: FocusHandle,
    _probes: Task<()>,
}

impl EventEmitter<WorktreeSelected> for ProjectsSidebar {}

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
            selected: None,
            restore: crate::project::load_selection(),
            creating: None,
            adding_ssh: None,
            renaming: None,
            status: HashMap::new(),
            hosts: HashMap::new(),
            _probes: probes,
        };
        // Saved projects start collapsed but the one holding the saved selection, else the first.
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
            this.push_project(project, i == expanded, cx);
        }
        this
    }

    fn push_project(&mut self, project: Project, expanded: bool, cx: &mut Context<Self>) {
        let p = self.projects.len();
        self.projects.push(ProjectState {
            name: project.name,
            aliases: project.aliases,
            expanded,
            locations: project
                .locations
                .into_iter()
                .map(LocationState::new)
                .collect(),
        });
        for l in 0..self.projects[p].locations.len() {
            self.load(self.projects[p].locations[l].location.clone(), cx);
        }
    }

    pub fn has_projects(&self) -> bool {
        !self.projects.is_empty()
    }

    /// Asks for a folder and adds it as a project with one local location.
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
                    this.push_project(Project::local(path), true, cx);
                    this.save(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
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
        cx.background_spawn(async move {
            if let Err(err) = crate::project::save(&projects) {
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

    fn load(&self, location: Location, cx: &mut Context<Self>) {
        let host = location.host.clone();
        // Resolved apart from the listing, so the host's tooltip names it while ssh still waits.
        let target = cx.background_spawn(async move {
            match &host {
                Host::Ssh(dest) => crate::project::ssh_target(dest),
                Host::Local => None,
            }
        });
        let listed = location.clone();
        let task = cx.background_spawn(async move {
            let listing = worktree::list(&listed);
            let evidence = host::evidence(&listing);
            (listing.map_err(|e| e.to_string()), evidence)
        });
        cx.spawn(async move |this, cx| {
            let target = target.await;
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
            let (result, evidence) = task.await;
            let ssh = matches!(evidence, Some(Err(_)));
            this.update(cx, |this, cx| {
                // Match by value: a removal meanwhile may have moved the location to another slot,
                // or taken it away.
                for state in this
                    .projects
                    .iter_mut()
                    .flat_map(|p| &mut p.locations)
                    .filter(|state| state.location == location)
                {
                    state.worktrees = match &result {
                        Ok(list) => {
                            state.known = list.clone();
                            Load::Loaded(list.clone())
                        }
                        Err(e) => Load::Failed {
                            error: e.clone(),
                            ssh,
                        },
                    };
                }
                // A faster listing must not take the start selection while the saved one loads.
                let waiting = this.restore.as_ref().is_some_and(|r| {
                    r.location != location && this.find_location(&r.location).is_some()
                });
                if this.selected.is_none() && !waiting && this.find_location(&location).is_some() {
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

    /// Probes the ssh hosts whose last answer is too old, a few at a time. A host still being
    /// listed is skipped: the listing answers for it.
    fn probe_due(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        let running = self.hosts.values().filter(|h| h.probing()).count();
        let mut due: Vec<String> = Vec::new();
        let mut listing: Vec<&str> = Vec::new();
        for state in self.projects.iter().flat_map(|p| &p.locations) {
            if let Host::Ssh(dest) = &state.location.host {
                if matches!(state.worktrees, Load::Loading) {
                    listing.push(dest);
                } else if !due.contains(dest) && self.hosts.get(dest).is_none_or(|h| h.due(now)) {
                    due.push(dest.clone());
                }
            }
        }
        due.retain(|dest| !listing.contains(&dest.as_str()));
        for dest in due.into_iter().take(MAX_PROBES.saturating_sub(running)) {
            self.probe(dest, false, cx);
        }
    }

    /// Runs `ssh <dest> true` unless a probe of `dest` already runs; `asked` shows it as checking.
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

    /// What an ssh run on `dest` found, from a probe or not. A host that answers after a failure
    /// lists again the locations ssh couldn't reach, so its dot and their cards agree.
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

    /// Lists `location` again, showing it as loading meanwhile.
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

    /// Opens the SSH form for project `p`, or for a new project named after the remote folder.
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
        let form = cx.new(|cx| AddSshForm::new(title, existing, window, cx));
        cx.subscribe_in(
            &form,
            window,
            move |this, _, event: &SshFormClosed, window, cx| {
                this.adding_ssh = None;
                this.keep_focus(window, cx);
                match (event.added.clone(), p) {
                    (Some(location), Some(p)) => {
                        this.projects[p]
                            .locations
                            .push(LocationState::new(location.clone()));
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
        self.adding_ssh = Some((p, form));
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
