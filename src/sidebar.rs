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
mod view;

use view::host_name;

use forms::{AddSshForm, FormClosed, NewWorktreeForm, SshFormClosed};
use remove::{Confirmed, LocationDialog, RemoveDialog, Removed};

/// Emitted on every change of the selected worktree, `None` when nothing is selected.
/// A location whose worktrees can't be listed is selectable as its own worktree.
pub struct WorktreeSelected(pub Option<Location>);

/// What runs in one worktree, as the workspace last reported it.
#[derive(Clone, Default, PartialEq)]
pub struct WorktreeStatus {
    /// One entry per running program.
    pub agents: Vec<Agent>,
    pub tabs: usize,
    /// A program in a worktree that isn't shown waits for the user.
    pub waiting: bool,
}

/// The status of `location`'s listed worktrees and of the location itself.
fn location_status<'a>(
    status: &'a HashMap<Location, WorktreeStatus>,
    location: &'a Location,
    worktrees: &'a [Worktree],
) -> impl Iterator<Item = &'a WorktreeStatus> {
    // Iterating the reports counts the location once when it is also its main worktree.
    status
        .iter()
        .filter(move |(key, _)| {
            key.host == location.host
                && (key.path == location.path || worktrees.iter().any(|w| w.path == key.path))
        })
        .map(|(_, status)| status)
}

/// What to select when `location` has been listed and nothing is selected yet: the worktree
/// the location names, else its first listed one, else the location itself when nothing is
/// listed. A host that couldn't be reached isn't a place to start.
fn first_selection(
    location: &Location,
    listed: &Result<Vec<Worktree>, String>,
) -> Option<Location> {
    match listed {
        Ok(list) if list.iter().any(|w| w.path == location.path) => Some(location.clone()),
        Ok(list) => Some(list.first().map_or_else(
            || location.clone(),
            |w| Location {
                host: location.host.clone(),
                path: w.path.clone(),
            },
        )),
        Err(_) if location.host == Host::Local => Some(location.clone()),
        Err(_) => None,
    }
}

/// "1 tab", "3 tabs".
fn tabs_phrase(n: usize) -> String {
    if n == 1 {
        "1 tab".into()
    } else {
        format!("{n} tabs")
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
    /// The last listing that succeeded: a failed reload must not hide worktrees with tabs.
    known: Vec<Worktree>,
}

impl LocationState {
    fn new(location: Location) -> Self {
        Self {
            location,
            worktrees: Load::Loading,
            known: Vec::new(),
        }
    }

    /// Whether the location row is itself a worktree to select: when no listed worktree is the
    /// location and the listing failed or came back empty, or while it is selected or has tabs.
    fn selectable(&self, selected: bool, tabs: usize) -> bool {
        match &self.worktrees {
            Load::Loading => selected || tabs > 0,
            Load::Failed(_) => true,
            Load::Loaded(list) => {
                !list.iter().any(|w| w.path == self.location.path)
                    && (list.is_empty() || selected || tabs > 0)
            }
        }
    }
}

struct ProjectState {
    name: String,
    expanded: bool,
    locations: Vec<LocationState>,
}

pub struct ProjectsSidebar {
    projects: Vec<ProjectState>,
    selected: Option<Location>,
    /// The open "new worktree" form with the (project, location) it belongs to.
    creating: Option<(usize, usize, Entity<NewWorktreeForm>)>,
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
                if this.selected.is_none() {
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
        let listed = location.clone();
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
        self.creating = Some((p, l, form));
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
        let tabs = self.location_tabs(p, l);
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
        let removed = location.clone();
        let dialog = cx.new(|cx| LocationDialog {
            focus: cx.focus_handle(),
            body: body.into(),
            tabs,
        });
        cx.subscribe(&dialog, move |this, _, _: &Confirmed, cx| {
            this.drop_location(&removed, cx)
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
                        .child(
                            Button::new("remove")
                                .danger()
                                .label(action)
                                .disabled(tabs > 0)
                                .on_click(move |_, window, cx| {
                                    confirm.update(cx, |dialog, cx| dialog.confirm(window, cx))
                                }),
                        ),
                )
        });
    }

    fn drop_location(&mut self, location: &Location, cx: &mut Context<Self>) {
        let Some((p, l)) = self.find_location(location) else {
            return;
        };
        // Open forms address locations by position, which this shifts.
        self.creating = None;
        self.adding_ssh = None;
        let state = if self.projects[p].locations.len() == 1 {
            self.projects.remove(p).locations.remove(l)
        } else {
            self.projects[p].locations.remove(l)
        };
        // Don't stay on a worktree that is no longer listed, or on the location itself.
        let on_removed = |sel: &Location| {
            sel.host == state.location.host
                && (sel.path == state.location.path
                    || state.known.iter().any(|w| w.path == sel.path))
        };
        if self.selected.as_ref().is_some_and(on_removed) {
            let next = self
                .projects
                .iter()
                .flat_map(|p| &p.locations)
                .find_map(|s| match &s.worktrees {
                    Load::Loaded(list) => list.first().map(|w| Location {
                        host: s.location.host.clone(),
                        path: w.path.clone(),
                    }),
                    _ => None,
                });
            self.select(next, cx);
        }
        self.save(cx);
        cx.notify();
    }

    /// Counts the worktree's uncommitted changes in the background, then asks for confirmation.
    fn remove_worktree(
        &mut self,
        location: Location,
        worktree: Worktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (counted, path) = (location.clone(), worktree.path.clone());
        let task = cx.background_spawn(async move { worktree::uncommitted(&counted, &path).ok() });
        cx.spawn_in(window, async move |this, cx| {
            let changes = task.await;
            this.update_in(cx, |this, window, cx| {
                this.confirm_remove(location, worktree, changes, window, cx)
            })
            .ok();
        })
        .detach();
    }

    fn confirm_remove(
        &mut self,
        location: Location,
        worktree: Worktree,
        changes: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The location may have been removed while its changes were being counted.
        if self.find_location(&location).is_none() {
            return;
        }
        let listed = location.clone();
        let host = host_name(&location.host);
        let name = worktree_label(&worktree);
        let title: SharedString = format!("Remove worktree {name} on {host}?").into();
        let selected = Location {
            host: location.host.clone(),
            path: worktree.path.clone(),
        };
        let tabs = self.status.get(&selected).map_or(0, |s| s.tabs);
        let dialog = cx.new(|cx| RemoveDialog {
            focus: cx.focus_handle(),
            tabs,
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
            let state = this
                .find_location(&listed)
                .map(|(p, l)| &this.projects[p].locations[l]);
            if this.selected.as_ref() == Some(&selected)
                && let Some(Load::Loaded(list)) = state.map(|state| &state.worktrees)
                && let Some(main) = list.first()
            {
                let main = Location {
                    host: selected.host.clone(),
                    path: main.path.clone(),
                };
                this.select(Some(main), cx);
            }
            this.load(listed.clone(), cx);
        })
        .detach();
        // As in remove_location: the menu that asked is gone, so Cancel must not return there.
        self.focus.focus(window, cx);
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
                                .disabled(tabs > 0)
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

#[cfg(test)]
mod tests {
    use super::{
        Host, Load, Location, LocationState, Worktree, WorktreeStatus, first_selection,
        location_status,
    };
    use std::collections::HashMap;

    fn worktree(path: &str) -> Worktree {
        Worktree {
            path: path.into(),
            branch: None,
            head: String::new(),
        }
    }

    fn state(worktrees: Load) -> LocationState {
        LocationState {
            worktrees,
            ..LocationState::new(Location {
                host: Host::Ssh("box".into()),
                path: "~/repo".into(),
            })
        }
    }

    #[test]
    fn first_selection_should_take_the_first_worktree_when_the_location_is_listed_canonically() {
        let location = Location {
            host: Host::Ssh("box".into()),
            path: "~/repo".into(),
        };
        let listed = Ok(vec![worktree("/home/u/repo"), worktree("/home/u/repo-wt")]);
        assert_eq!(
            first_selection(&location, &listed).map(|l| l.path),
            Some("/home/u/repo".into())
        );
    }

    #[test]
    fn first_selection_should_take_a_local_folder_that_isnt_a_checkout() {
        let location = Location {
            host: Host::Local,
            path: "/home/u".into(),
        };
        assert_eq!(
            first_selection(&location, &Err("not a git repository".into())),
            Some(location)
        );
    }

    #[test]
    fn first_selection_should_skip_an_unreachable_host() {
        let location = Location {
            host: Host::Ssh("box".into()),
            path: "/srv".into(),
        };
        assert_eq!(first_selection(&location, &Err("timeout".into())), None);
    }

    #[test]
    fn location_should_be_selectable_when_its_listing_failed() {
        assert!(state(Load::Failed("down".into())).selectable(false, 0));
    }

    #[test]
    fn location_should_stay_selectable_while_it_has_tabs_after_listing_other_paths() {
        let listed = state(Load::Loaded(vec![worktree("/home/u/repo")]));
        assert!(listed.selectable(false, 2) && !listed.selectable(false, 0));
    }

    #[test]
    fn location_should_not_be_selectable_when_a_worktree_row_is_the_location() {
        let listed = state(Load::Loaded(vec![worktree("~/repo")]));
        assert!(!listed.selectable(true, 2));
    }

    #[test]
    fn location_status_should_count_a_location_that_is_its_own_main_worktree_once() {
        let at = |path: &str| Location {
            host: Host::Local,
            path: path.into(),
        };
        let tabs = |tabs| WorktreeStatus {
            tabs,
            ..WorktreeStatus::default()
        };

        let status = HashMap::from([
            (at("/repo"), tabs(2)),
            (at("/repo-wt"), tabs(1)),
            (at("/other"), tabs(5)),
        ]);
        let listed = [worktree("/repo"), worktree("/repo-wt")];
        let total: usize = location_status(&status, &at("/repo"), &listed)
            .map(|s| s.tabs)
            .sum();
        assert_eq!(total, 3);
    }
}
