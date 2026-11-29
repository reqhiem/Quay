use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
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
mod view;

use view::host_name;

use forms::{AddSshForm, FormClosed, NewWorktreeForm, SshFormClosed};
use remove::{Confirmed, LocationDialog, RemoveDialog, Removed};

/// Emitted when the user picks a worktree. Only local worktrees can be browsed for now,
/// so subscribers should check [`host`](Self::host).
pub struct WorktreeSelected {
    host: Host,
    path: PathBuf,
}

impl WorktreeSelected {
    pub fn host(&self) -> &Host {
        &self.host
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

enum Load {
    Loading,
    Loaded(Vec<Worktree>),
    Failed(String),
}

struct LocationState {
    location: Location,
    worktrees: Load,
}

struct ProjectState {
    name: String,
    expanded: bool,
    locations: Vec<LocationState>,
}

pub struct ProjectsSidebar {
    projects: Vec<ProjectState>,
    selected: Option<(Host, PathBuf)>,
    /// The open "new worktree" form with the (project, location) it belongs to.
    creating: Option<(usize, usize, Entity<NewWorktreeForm>)>,
    /// The open "add SSH location" form with the project it belongs to.
    adding_ssh: Option<(usize, Entity<AddSshForm>)>,
    agents: Vec<(PathBuf, Agent)>,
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
            agents: Vec::new(),
        };
        for project in projects {
            this.push_project(project, cx);
        }
        this
    }

    fn push_project(&mut self, project: Project, cx: &mut Context<Self>) {
        let p = self.projects.len();
        self.projects.push(ProjectState {
            name: project.name,
            expanded: p == 0,
            locations: project
                .locations
                .into_iter()
                .map(|location| LocationState {
                    location,
                    worktrees: Load::Loading,
                })
                .collect(),
        });
        for l in 0..self.projects[p].locations.len() {
            self.load(p, l, cx);
        }
    }

    /// Asks for a folder and adds it as a project with one local location.
    fn add_project(&mut self, cx: &mut Context<Self>) {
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
                    this.push_project(Project::local(path), cx);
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

    /// The agents running in each worktree, one entry per pane.
    pub fn set_agents(&mut self, agents: Vec<(PathBuf, Agent)>, cx: &mut Context<Self>) {
        self.agents = agents;
        cx.notify();
    }

    /// The loaded worktree at `path`, in any project.
    pub fn worktree(&self, path: &Path) -> Option<&Worktree> {
        self.projects
            .iter()
            .flat_map(|p| &p.locations)
            .filter_map(|l| match &l.worktrees {
                Load::Loaded(list) => Some(list),
                _ => None,
            })
            .flatten()
            .find(|w| w.path == path)
    }

    /// The first project's name and its locations with their loaded worktrees.
    // ponytail: one project until projects are persisted.
    pub fn choices(&self) -> (String, Vec<(Location, Vec<Worktree>)>) {
        let Some(project) = self.projects.first() else {
            return (String::new(), Vec::new());
        };
        let locations = project
            .locations
            .iter()
            .map(|state| {
                let worktrees = match &state.worktrees {
                    Load::Loaded(list) => list.clone(),
                    _ => Vec::new(),
                };
                (state.location.clone(), worktrees)
            })
            .collect();
        (project.name.clone(), locations)
    }

    fn load(&self, p: usize, l: usize, cx: &mut Context<Self>) {
        let location = self.projects[p].locations[l].location.clone();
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
                        Ok(list) => Load::Loaded(list.clone()),
                        Err(e) => Load::Failed(e.clone()),
                    };
                }
                // Start on the worktree the project was opened at.
                if let Ok(list) = &result
                    && this.selected.is_none()
                    && location.host == Host::Local
                    && list.iter().any(|w| w.path == location.path)
                {
                    this.selected = Some((Host::Local, location.path.clone()));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn new_worktree(&mut self, p: usize, l: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.creating.as_ref().is_some_and(|c| c.2.read(cx).busy) {
            return;
        }
        let state = &self.projects[p].locations[l];
        // The first listed worktree is the main checkout; the location itself may be a linked one.
        let repo = match &state.worktrees {
            Load::Loaded(list) if !list.is_empty() => list[0].path.clone(),
            _ => state.location.path.clone(),
        };
        let (host, location) = (host_name(&state.location.host), state.location.clone());
        let form = cx.new(|cx| NewWorktreeForm::new(host, location, repo, window, cx));
        cx.subscribe_in(
            &form,
            window,
            move |this, _, event: &FormClosed, window, cx| {
                this.creating = None;
                // Same as the SSH form: refocus or shortcuts go dead once the form's input is gone.
                this.focus.focus(window, cx);
                if event.created {
                    this.load(p, l, cx);
                }
                cx.notify();
            },
        )
        .detach();
        self.creating = Some((p, l, form));
        cx.notify();
    }

    fn add_ssh_location(&mut self, p: usize, window: &mut Window, cx: &mut Context<Self>) {
        let project = &mut self.projects[p];
        project.expanded = true;
        let existing = project
            .locations
            .iter()
            .map(|l| l.location.clone())
            .collect();
        let form = cx.new(|cx| AddSshForm::new(project.name.clone(), existing, window, cx));
        cx.subscribe_in(
            &form,
            window,
            move |this, _, event: &SshFormClosed, window, cx| {
                this.adding_ssh = None;
                // The form's input is gone; without this nothing holds focus and shortcuts go dead.
                this.focus.focus(window, cx);
                if let Some(location) = event.added.clone() {
                    let project = &mut this.projects[p];
                    project.locations.push(LocationState {
                        location,
                        worktrees: Load::Loading,
                    });
                    this.load(p, this.projects[p].locations.len() - 1, cx);
                    this.save(cx);
                }
                cx.notify();
            },
        )
        .detach();
        self.adding_ssh = Some((p, form));
        cx.notify();
    }

    /// Asks before taking a location out of its project; the project's last one takes the project too.
    fn remove_location(&mut self, p: usize, l: usize, window: &mut Window, cx: &mut Context<Self>) {
        let project = &self.projects[p];
        let location = &project.locations[l].location;
        let (host, path, name) = (
            host_name(&location.host),
            location.path.display(),
            &project.name,
        );
        let last = project.locations.len() == 1;
        let (title, action, body): (SharedString, _, _) = if last {
            (
                format!("Remove project {name}?").into(),
                "Remove project",
                format!(
                    "{path} on {host} is the project's last location, so the project goes too. Nothing on {host} is deleted."
                ),
            )
        } else {
            (
                format!("Remove location {host} from {name}?").into(),
                "Remove location",
                format!("{path} on {host} leaves the project. Nothing on {host} is deleted."),
            )
        };
        let dialog = cx.new(|cx| LocationDialog {
            focus: cx.focus_handle(),
            body: body.into(),
        });
        cx.subscribe(&dialog, move |this, _, _: &Confirmed, cx| {
            this.drop_location(p, l, cx)
        })
        .detach();
        // The dialog hands focus back to whatever held it when it opened; the menu that opened
        // it is gone by then, so hold it on the sidebar or shortcuts go dead after Cancel.
        self.focus.focus(window, cx);
        // Enter must never remove: it cancels, and only the button or Ctrl+Enter removes.
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                let focus = dialog.read(cx).focus.clone();
                focus.focus(window, cx);
            }
            let confirm = dialog.clone();
            modal
                .title(title.clone())
                .close_button(false)
                .w(rems(30.).to_pixels(window.rem_size()))
                .child(dialog.clone())
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(Button::new("remove").danger().label(action).on_click(
                            move |_, window, cx| {
                                confirm.update(cx, |dialog, cx| dialog.confirm(window, cx))
                            },
                        )),
                )
        });
    }

    fn drop_location(&mut self, p: usize, l: usize, cx: &mut Context<Self>) {
        // Open forms address locations by position, which this shifts.
        self.creating = None;
        self.adding_ssh = None;
        let state = if self.projects[p].locations.len() == 1 {
            self.projects.remove(p).locations.remove(l)
        } else {
            self.projects[p].locations.remove(l)
        };
        // Don't leave the files panel on a worktree that is no longer listed.
        let on_removed = |sel: &(Host, PathBuf)| {
            sel.0 == state.location.host
                && matches!(&state.worktrees, Load::Loaded(list) if list.iter().any(|w| w.path == sel.1))
        };
        if self.selected.as_ref().is_some_and(on_removed) {
            let next = self
                .projects
                .iter()
                .flat_map(|p| &p.locations)
                .find_map(|s| match &s.worktrees {
                    Load::Loaded(list) => list
                        .first()
                        .map(|w| (s.location.host.clone(), w.path.clone())),
                    _ => None,
                });
            if let Some((host, path)) = &next {
                cx.emit(WorktreeSelected {
                    host: host.clone(),
                    path: path.clone(),
                });
            }
            self.selected = next;
        }
        self.save(cx);
        cx.notify();
    }

    /// Counts the worktree's uncommitted changes in the background, then asks for confirmation.
    fn remove_worktree(
        &mut self,
        p: usize,
        l: usize,
        worktree: Worktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let location = self.projects[p].locations[l].location.clone();
        let path = worktree.path.clone();
        let task = cx.background_spawn(async move { worktree::uncommitted(&location, &path).ok() });
        cx.spawn_in(window, async move |this, cx| {
            let changes = task.await;
            this.update_in(cx, |this, window, cx| {
                this.confirm_remove(p, l, worktree, changes, window, cx)
            })
            .ok();
        })
        .detach();
    }

    fn confirm_remove(
        &mut self,
        p: usize,
        l: usize,
        worktree: Worktree,
        changes: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The location may have been removed while its changes were being counted.
        let Some(location) = self
            .projects
            .get(p)
            .and_then(|p| p.locations.get(l))
            .map(|state| state.location.clone())
        else {
            return;
        };
        let host = host_name(&location.host);
        let name = worktree_label(&worktree);
        let title: SharedString = format!("Remove worktree {name} on {host}?").into();
        let selected = (location.host.clone(), worktree.path.clone());
        let dialog = cx.new(|cx| RemoveDialog {
            focus: cx.focus_handle(),
            force: changes.unwrap_or(0) > 0,
            changes: changes.unwrap_or(0),
            host,
            location,
            path: worktree.path,
            branch: worktree.branch,
            delete_branch: false,
            error: None,
            busy: false,
        });
        cx.subscribe(&dialog, move |this, _, _: &Removed, cx| {
            // Don't leave the files panel on a deleted directory: fall back to the main checkout.
            if this.selected.as_ref() == Some(&selected)
                && let Load::Loaded(list) = &this.projects[p].locations[l].worktrees
                && let Some(main) = list.first()
            {
                let key = (selected.0.clone(), main.path.clone());
                this.selected = Some(key.clone());
                cx.emit(WorktreeSelected {
                    host: key.0,
                    path: key.1,
                });
            }
            this.load(p, l, cx);
        })
        .detach();
        // Enter must never remove: it cancels, and only the button or Ctrl+Enter removes.
        let initial_focus = Cell::new(true);
        window.open_dialog(cx, move |modal, window, cx| {
            if initial_focus.replace(false) {
                let focus = dialog.read(cx).focus.clone();
                focus.focus(window, cx);
            }
            let (remove, cancel, busy) = (dialog.clone(), dialog.clone(), dialog.clone());
            modal
                .title(title.clone())
                .close_button(false)
                .w(rems(30.).to_pixels(window.rem_size()))
                // Closing mid-removal would drop the dialog before the sidebar learns of the result.
                .on_ok(move |_, _, cx| !cancel.read(cx).busy)
                .on_cancel(move |_, _, cx| !busy.read(cx).busy)
                .child(dialog.clone())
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
                            Button::new("remove")
                                .danger()
                                .label("Remove worktree")
                                .on_click(move |_, window, cx| {
                                    remove.update(cx, |dialog, cx| dialog.remove(window, cx))
                                }),
                        ),
                )
        });
    }
}

fn worktree_label(w: &Worktree) -> String {
    w.branch
        .clone()
        .unwrap_or_else(|| w.head.chars().take(7).collect())
}
