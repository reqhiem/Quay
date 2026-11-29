use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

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
use crate::project::{Host, Location, Project, Worktree};

actions!(sidebar, [ConfirmRemove]);

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("ctrl-enter", ConfirmRemove, None)]);
}
use crate::worktree;

mod forms;
mod remove;
mod state;
mod view;

use state::{Load, LocationState, ProjectState, first_selection, location_status, tabs_phrase};
pub use state::{WorktreeSelected, WorktreeStatus};
use view::host_name;

use forms::{AddSshForm, FormClosed, NewWorktreeForm, SshFormClosed};

pub struct ProjectsSidebar {
    projects: Vec<ProjectState>,
    selected: Option<Location>,
    /// The open "new worktree" form with the location it belongs to.
    creating: Option<(Location, Entity<NewWorktreeForm>)>,
    /// The open "add SSH location" form with the project it belongs to; `None` makes a new one.
    adding_ssh: Option<(Option<usize>, Entity<AddSshForm>)>,
    status: HashMap<Location, WorktreeStatus>,
    /// Takes focus when a form closes, so app shortcuts keep working.
    focus: FocusHandle,
}

impl EventEmitter<WorktreeSelected> for ProjectsSidebar {}

impl ProjectsSidebar {
    pub fn new(projects: Vec<Project>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            focus: cx.focus_handle(),
            projects: Vec::new(),
            selected: None,
            creating: None,
            adding_ssh: None,
            status: HashMap::new(),
        };
        for project in projects {
            // Saved projects start collapsed after the first.
            let expanded = this.projects.is_empty();
            this.push_project(project, expanded, cx);
        }
        this
    }

    fn push_project(&mut self, project: Project, expanded: bool, cx: &mut Context<Self>) {
        let p = self.projects.len();
        self.projects.push(ProjectState {
            name: project.name,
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
    pub fn add_project(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add project".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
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

    /// The loaded worktree `key` names, in any project.
    pub fn worktree(&self, key: &Location) -> Option<&Worktree> {
        self.projects
            .iter()
            .flat_map(|p| &p.locations)
            .filter(|l| l.location.host == key.host)
            .filter_map(|l| match &l.worktrees {
                Load::Loaded(list) => Some(list),
                _ => None,
            })
            .flatten()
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

    /// The only writer of `selected`, so the workspace hears of every change.
    fn select(&mut self, selected: Option<Location>, cx: &mut Context<Self>) {
        if self.selected != selected {
            self.selected = selected.clone();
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
        let listed = location.clone();
        let task =
            cx.background_spawn(async move { worktree::list(&listed).map_err(|e| e.to_string()) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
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
                        Err(e) => Load::Failed(e.clone()),
                    };
                }
                if this.selected.is_none() && this.find_location(&location).is_some() {
                    let first = first_selection(&location, &result);
                    this.select(first, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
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
        let (host, location) = (host_name(&state.location.host), state.location.clone());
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
                        // `~` names no folder; the host does.
                        let name = location.path.file_name().filter(|n| *n != "~").map_or_else(
                            || host_name(&location.host),
                            |n| n.to_string_lossy().into_owned(),
                        );
                        this.push_project(
                            Project {
                                name,
                                locations: vec![location],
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

fn worktree_label(w: &Worktree) -> String {
    w.branch
        .clone()
        .unwrap_or_else(|| w.head.chars().take(7).collect())
}

#[cfg(test)]
mod tests;
