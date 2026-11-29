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

struct Removed;

/// Body of the remove confirmation: what is deleted, what is lost, and the branch option.
struct RemoveDialog {
    focus: FocusHandle,
    host: String,
    location: Location,
    path: PathBuf,
    branch: Option<String>,
    changes: usize,
    /// Set once the user has seen that uncommitted changes would be discarded.
    force: bool,
    delete_branch: bool,
    error: Option<String>,
    busy: bool,
}

impl EventEmitter<Removed> for RemoveDialog {}

impl RemoveDialog {
    fn remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let (location, path, force) = (self.location.clone(), self.path.clone(), self.force);
        let branch = self.branch.clone().filter(|_| self.delete_branch);
        let task = cx.background_spawn(async move {
            worktree::remove(&location, &path, force).map_err(|e| e.to_string())?;
            // The worktree is gone by now, so a branch failure is reported separately.
            Ok::<_, String>(branch.and_then(|b| worktree::delete_branch(&location, &b).err()))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(branch_error) => {
                        cx.emit(Removed);
                        window.close_dialog(cx);
                        if let Some(e) = branch_error {
                            let message = format!(
                                "Removed the worktree, but couldn't delete its branch: {e}"
                            );
                            window.push_notification(Notification::error(message), cx);
                        }
                    }
                    Err(e) if !this.force && e.contains("--force") => {
                        this.force = true;
                        this.error = Some(format!("{e}. Remove again to discard them."));
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for RemoveDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let n = self.changes;
        v_flex()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &ConfirmRemove, window, cx| this.remove(window, cx)))
            .gap_3()
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(match self.location.host {
                        Host::Local => format!(
                            "Deletes the checkout at {}. Commits on the branch stay in the repository.",
                            self.path.display()
                        ),
                        Host::Ssh(_) => format!(
                            "Runs git worktree remove on {} over SSH and deletes {}. Commits on the branch stay in the repository.",
                            self.host,
                            self.path.display()
                        ),
                    }),
            )
            .when(n > 0, |this| {
                this.child(Alert::warning(
                    "uncommitted",
                    format!(
                        "{n} uncommitted {} on {} will be lost.",
                        if n == 1 { "change" } else { "changes" },
                        self.host
                    ),
                ))
            })
            .children(self.error.clone().map(|e| Alert::error("remove-error", e)))
            .children(self.branch.clone().map(|branch| {
                Checkbox::new("delete-branch")
                    .checked(self.delete_branch)
                    .label(format!("Also delete branch {branch} on {}", self.host))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.delete_branch = *checked;
                        cx.notify();
                    }))
            }))
    }
}

struct Confirmed;

/// Body of the location remove confirmation.
struct LocationDialog {
    focus: FocusHandle,
    body: SharedString,
}

impl EventEmitter<Confirmed> for LocationDialog {}

impl LocationDialog {
    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(Confirmed);
        window.close_dialog(cx);
    }
}

impl Render for LocationDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &ConfirmRemove, window, cx| this.confirm(window, cx)))
            .text_color(cx.theme().muted_foreground)
            .child(self.body.clone())
    }
}

struct FormClosed {
    created: bool,
}

/// Inline "new worktree" form, shown under its location.
struct NewWorktreeForm {
    host: String,
    location: Location,
    /// The main checkout the new worktree's path is derived from.
    repo: PathBuf,
    input: Entity<InputState>,
    error: Option<String>,
    busy: bool,
    _input_events: Subscription,
}

impl EventEmitter<FormClosed> for NewWorktreeForm {}

impl NewWorktreeForm {
    fn new(
        host: String,
        location: Location,
        repo: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("feature/name"));
        input.update(cx, |input, cx| input.focus(window, cx));
        let _input_events = cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => this.create(cx),
            _ => {}
        });
        Self {
            host,
            location,
            repo,
            input,
            error: None,
            busy: false,
            _input_events,
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        // Closing mid-creation would hide a worktree that is still being added.
        if !self.busy {
            cx.emit(FormClosed { created: false });
        }
    }

    fn branch(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_owned()
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        let branch = self.branch(cx);
        if self.busy {
            return;
        }
        if branch.is_empty() {
            self.error = Some("Enter a branch name.".into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let location = self.location.clone();
        let path = default_path(&self.repo, &branch);
        let task = cx.background_spawn(async move {
            worktree::create(&location, &path, &branch).map_err(|e| e.to_string())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(()) => cx.emit(FormClosed { created: true }),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

impl Render for NewWorktreeForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let path = default_path(&self.repo, &self.branch(cx));
        let (title, hint) = match self.location.host {
            Host::Local => (
                format!("New worktree on {}", self.host),
                path.display().to_string(),
            ),
            Host::Ssh(_) => (
                format!("New worktree on {} (ssh)", self.host),
                format!("{}:{}", self.host, path.display()),
            ),
        };
        v_flex()
            .gap_2p5()
            .m_1()
            .p_2p5()
            .rounded_md()
            .border_1()
            .border_color(theme.input)
            .bg(theme.popover)
            .text_size(rems(0.8125))
            .on_action(cx.listener(|this, _: &Escape, _, cx| this.cancel(cx)))
            .child(div().text_xs().font_weight(FontWeight::MEDIUM).child(title))
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("Branch"),
                    )
                    .child(
                        Input::new(&self.input)
                            .prefix(Icon::new(IconName::GitBranch).size_3p5())
                            .disabled(self.busy),
                    )
                    .child(
                        div()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(rems(0.6875))
                            .text_color(theme.muted_foreground)
                            .child(hint),
                    ),
            )
            .children(
                self.error
                    .clone()
                    .map(|e| div().text_xs().text_color(theme.danger).child(e)),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_1p5()
                    .child(
                        Button::new("new-worktree-cancel")
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    )
                    .child(
                        Button::new("new-worktree-create")
                            .primary()
                            .label("Create")
                            .loading(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.create(cx))),
                    ),
            )
    }
}

struct SshFormClosed {
    /// `None` when the form was cancelled.
    added: Option<Location>,
}

/// Inline "add SSH location" form, shown at the end of its project.
struct AddSshForm {
    project: String,
    existing: Vec<Location>,
    aliases: Vec<String>,
    host: Entity<InputState>,
    path: Entity<InputState>,
    error: Option<String>,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<SshFormClosed> for AddSshForm {}

impl AddSshForm {
    fn new(
        project: String,
        existing: Vec<Location>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let host = cx.new(|cx| InputState::new(window, cx).placeholder("user@host or alias"));
        let path = cx.new(|cx| InputState::new(window, cx).placeholder("/home/user/project"));
        host.update(cx, |input, cx| input.focus(window, cx));
        let path_input = path.clone();
        let on_host = cx.subscribe_in(
            &host,
            window,
            move |_, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => {
                    path_input.update(cx, |input, cx| input.focus(window, cx))
                }
                _ => {}
            },
        );
        let on_path = cx.subscribe(&path, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => this.submit(cx),
            _ => {}
        });
        Self {
            project,
            existing,
            aliases: crate::project::ssh_aliases(),
            host,
            path,
            error: None,
            _subscriptions: [on_host, on_path],
        }
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        cx.emit(SshFormClosed { added: None });
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let (host, path) = (self.host.read(cx).value(), self.path.read(cx).value());
        match crate::project::ssh_location(&host, &path, &self.existing) {
            Ok(location) => cx.emit(SshFormClosed {
                added: Some(location),
            }),
            Err(e) => {
                self.error = Some(e);
                cx.notify();
            }
        }
    }
}

impl Render for AddSshForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (host, path) = (
            self.host.read(cx).value().trim().to_owned(),
            self.path.read(cx).value().trim().to_owned(),
        );
        let needle = host.to_lowercase();
        let suggestions: Vec<String> = self
            .aliases
            .iter()
            .filter(|a| *a != &host && a.to_lowercase().contains(&needle))
            .take(6)
            .cloned()
            .collect();
        let label = |text: &'static str| {
            div()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let hint = if host.is_empty() || path.is_empty() {
            String::new()
        } else {
            format!("{host}:{path}")
        };
        v_flex()
            .gap_2p5()
            .m_1()
            .p_2p5()
            .rounded_md()
            .border_1()
            .border_color(theme.input)
            .bg(theme.popover)
            .text_size(rems(0.8125))
            .on_action(cx.listener(|this, _: &Escape, _, cx| this.cancel(cx)))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .truncate()
                    .child(format!("Add SSH location to {}", self.project)),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(label("Host"))
                    .child(Input::new(&self.host).prefix(Icon::new(IconName::Server).size_3p5()))
                    .when(!suggestions.is_empty(), |this| {
                        this.child(h_flex().flex_wrap().gap_1().children(
                            suggestions.into_iter().map(|alias| {
                                let value = alias.clone();
                                Button::new(ElementId::from(format!("ssh-alias:{alias}")))
                                    .ghost()
                                    .xsmall()
                                    .label(alias)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.host.update(cx, |input, cx| {
                                            input.set_value(value.clone(), window, cx)
                                        });
                                        this.path.update(cx, |input, cx| input.focus(window, cx));
                                        cx.notify();
                                    }))
                            }),
                        ))
                    }),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(label("Path"))
                    .child(Input::new(&self.path).prefix(Icon::new(IconName::Folder).size_3p5()))
                    .when(!hint.is_empty(), |this| {
                        this.child(
                            div()
                                .truncate()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(rems(0.6875))
                                .text_color(theme.muted_foreground)
                                .child(hint),
                        )
                    }),
            )
            .children(
                self.error
                    .clone()
                    .map(|e| div().text_xs().text_color(theme.danger).child(e)),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_1p5()
                    .child(
                        Button::new("add-ssh-cancel")
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                    )
                    .child(
                        Button::new("add-ssh-submit")
                            .primary()
                            .label("Add location")
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }
}

/// Where a new worktree for `branch` goes: `<repo's parent>/<repo>-wt/<branch>`, slashes flattened.
fn default_path(repo: &Path, branch: &str) -> PathBuf {
    let name = repo
        .file_name()
        .map_or("repo".into(), |n| n.to_string_lossy());
    repo.with_file_name(format!("{name}-wt"))
        .join(branch.replace('/', "-"))
}

fn host_name(host: &Host) -> String {
    match host {
        Host::Local => HOSTNAME.clone(),
        Host::Ssh(h) => h.clone(),
    }
}

// ponytail: /etc/hostname is Linux-only; other platforms show "Local".
static HOSTNAME: LazyLock<String> = LazyLock::new(|| {
    std::fs::read_to_string("/etc/hostname").map_or("Local".into(), |h| h.trim().to_owned())
});

fn host_key(host: &Host) -> String {
    match host {
        Host::Local => "local".into(),
        Host::Ssh(h) => format!("ssh:{h}"),
    }
}

fn display_path(location: &Location) -> String {
    match &location.host {
        Host::Local => {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            match home.and_then(|h| location.path.strip_prefix(h).ok().map(Path::to_path_buf)) {
                Some(rest) => format!("~/{}", rest.display()),
                None => location.path.display().to_string(),
            }
        }
        Host::Ssh(_) => format!("ssh · {}", location.path.display()),
    }
}

/// A 26px sidebar row; `pl` carries the nesting depth.
fn row(id: String, pl: Rems, cx: &App) -> Stateful<Div> {
    h_flex()
        .id(ElementId::from(id))
        .h(rems(1.625))
        .pl(pl)
        .pr_2()
        .gap_1p5()
        .flex_shrink_0()
        .rounded_sm()
        // Room for the focus ring, so focusing a row doesn't shift it.
        .border_1()
        .border_color(transparent_black())
        .text_size(rems(0.8125))
        .text_color(cx.theme().sidebar_foreground)
}

/// Hover, selected and keyboard-focus states; Enter and Space fire `on_click`.
/// Focus is a ring, never a fill: a dialog hands focus back to the row it was opened from,
/// and a filled row would read as selected.
fn actionable(row: Stateful<Div>, selected: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let (hover, active, ring) = (theme.list_hover, theme.list_active, theme.ring);
    row.focusable()
        .tab_stop(true)
        .when(selected, |s| s.bg(active))
        .hover(move |s| if selected { s } else { s.bg(hover) })
        .focus_visible(move |s| s.border_color(ring))
}

/// What is running in a worktree: each agent type once, in picker order, with its pane count.
fn agent_counts(agents: &[(PathBuf, Agent)], path: &Path) -> Vec<(Agent, usize)> {
    Agent::ALL
        .into_iter()
        .filter_map(|agent| {
            let n = agents
                .iter()
                .filter(|(p, a)| p == path && *a == agent)
                .count();
            (n > 0).then_some((agent, n))
        })
        .collect()
}

/// The agent's 16px tile with its 12px glyph, and how many are running.
fn agent_badge(id: String, agent: Agent, count: usize, cx: &App) -> Stateful<Div> {
    h_flex()
        .id(ElementId::from(id))
        .gap_1p5()
        .flex_shrink_0()
        .child(
            h_flex()
                .size_4()
                .justify_center()
                .rounded_sm()
                .bg(cx.theme().list_hover)
                .child(
                    Icon::empty()
                        .path(agent.icon_path())
                        .size_3()
                        .text_color(agent.tint(cx)),
                ),
        )
        .child(div().text_xs().child(count.to_string()))
        .tooltip(move |window, cx| Tooltip::new(agent.label()).build(window, cx))
}

fn note(text: String, color: Hsla) -> Div {
    // Wraps instead of truncating: an ssh error is the only hint of what to fix.
    div()
        .min_h(rems(1.625))
        .pl_8()
        .pr_2()
        .py_1()
        .text_xs()
        .text_color(color)
        .child(text)
}

impl Render for ProjectsSidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let mut rows: Vec<AnyElement> = Vec::new();

        for (p, project) in self.projects.iter().enumerate() {
            rows.push(
                actionable(
                    row(format!("project:{}", project.name), rems(0.5), cx),
                    false,
                    cx,
                )
                .role(Role::Button)
                .aria_label(project.name.clone())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.projects[p].expanded ^= true;
                    cx.notify();
                }))
                .child(
                    Icon::new(if project.expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .size_4()
                    .text_color(muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(project.name.clone()),
                )
                .child(
                    Button::new(ElementId::from(format!("add-ssh:{}", project.name)))
                        .ghost()
                        .xsmall()
                        .icon(IconName::Server)
                        .tooltip("Add SSH location…")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            // Don't also toggle the project row underneath.
                            cx.stop_propagation();
                            this.add_ssh_location(p, window, cx)
                        })),
                )
                .into_any_element(),
            );
            if !project.expanded {
                continue;
            }
            for (l, state) in project.locations.iter().enumerate() {
                let loc = &state.location;
                let loc_id = format!(
                    "{}:{}:{}",
                    project.name,
                    host_key(&loc.host),
                    loc.path.display()
                );
                rows.push(
                    row(format!("location:{loc_id}"), rems(1.25), cx)
                        .child(
                            Icon::new(match loc.host {
                                Host::Local => IconName::Laptop,
                                Host::Ssh(_) => IconName::Server,
                            })
                            .size_4()
                            .text_color(muted),
                        )
                        .child(div().flex_shrink_0().child(host_name(&loc.host)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_right()
                                .text_xs()
                                .text_color(muted)
                                .child(display_path(loc)),
                        )
                        .child(
                            Button::new(ElementId::from(format!("new-worktree:{loc_id}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .tooltip("New worktree…")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.new_worktree(p, l, window, cx)
                                })),
                        )
                        .context_menu({
                            let sidebar = cx.entity().downgrade();
                            move |menu, _, _| {
                                let sidebar = sidebar.clone();
                                menu.item(
                                    PopupMenuItem::new("Remove location…")
                                        .icon(IconName::Trash)
                                        .on_click(move |_, window, cx| {
                                            sidebar
                                                .update(cx, |this, cx| {
                                                    this.remove_location(p, l, window, cx)
                                                })
                                                .ok();
                                        }),
                                )
                            }
                        })
                        .into_any_element(),
                );
                match &state.worktrees {
                    Load::Loading => rows.push(note("Loading…".into(), muted).into_any_element()),
                    Load::Failed(e) => rows.push(
                        note(format!("Can't list worktrees: {e}"), theme.danger).into_any_element(),
                    ),
                    Load::Loaded(list) => {
                        for (i, w) in list.iter().enumerate() {
                            let key = (loc.host.clone(), w.path.clone());
                            let selected = self.selected.as_ref() == Some(&key);
                            // The first listed worktree is the main checkout; the location may be another.
                            let removable = i > 0 && w.path != loc.path;
                            let item = actionable(
                                row(
                                    format!(
                                        "worktree:{}:{}",
                                        host_key(&loc.host),
                                        w.path.display()
                                    ),
                                    rems(2.),
                                    cx,
                                ),
                                selected,
                                cx,
                            )
                            .role(Role::Button)
                            .aria_label(worktree_label(w))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected = Some(key.clone());
                                cx.emit(WorktreeSelected {
                                    host: key.0.clone(),
                                    path: key.1.clone(),
                                });
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::GitBranch).size_4().text_color(muted))
                            .child(div().flex_1().min_w_0().truncate().child(worktree_label(w)))
                            .children(
                                agent_counts(&self.agents, &w.path).into_iter().map(
                                    |(agent, n)| {
                                        let id = format!(
                                            "agent:{}:{}:{agent:?}",
                                            host_key(&loc.host),
                                            w.path.display()
                                        );
                                        agent_badge(id, agent, n, cx)
                                    },
                                ),
                            );
                            rows.push(if removable {
                                let (sidebar, w) = (cx.entity().downgrade(), w.clone());
                                item.context_menu(move |menu, _, _| {
                                    let (sidebar, w) = (sidebar.clone(), w.clone());
                                    menu.item(
                                        PopupMenuItem::new("Remove worktree…")
                                            .icon(IconName::Trash)
                                            .on_click(move |_, window, cx| {
                                                let w = w.clone();
                                                sidebar
                                                    .update(cx, |this, cx| {
                                                        this.remove_worktree(p, l, w, window, cx)
                                                    })
                                                    .ok();
                                            }),
                                    )
                                })
                                .into_any_element()
                            } else {
                                item.into_any_element()
                            });
                        }
                    }
                }
                if let Some((_, _, form)) = self.creating.as_ref().filter(|c| (c.0, c.1) == (p, l))
                {
                    rows.push(form.clone().into_any_element());
                }
            }
            if let Some((_, form)) = self.adding_ssh.as_ref().filter(|c| c.0 == p) {
                rows.push(form.clone().into_any_element());
            }
        }

        v_flex()
            .id("projects")
            .track_focus(&self.focus)
            .w(rems(17.5))
            .h_full()
            .flex_shrink_0()
            .p_2()
            .gap_px()
            .overflow_y_scroll()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(
                div()
                    .h_8()
                    .px_2()
                    .flex()
                    .items_center()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted)
                    .child(div().flex_1().child("Projects"))
                    .child(
                        Button::new("add-project")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip("Add project…")
                            .on_click(cx.listener(|this, _, _, cx| this.add_project(cx))),
                    ),
            )
            .children(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::{Agent, agent_counts, default_path};
    use std::path::{Path, PathBuf};

    #[test]
    fn agent_counts_should_group_one_path_in_picker_order() {
        let at = |p: &str, a| (PathBuf::from(p), a);
        let agents = [
            at("/a", Agent::Codex),
            at("/a", Agent::ClaudeCode),
            at("/b", Agent::Shell),
            at("/a", Agent::Codex),
            at("/a/sub", Agent::Shell),
        ];
        assert_eq!(
            agent_counts(&agents, Path::new("/a")),
            [(Agent::ClaudeCode, 1), (Agent::Codex, 2)]
        );
        assert!(agent_counts(&agents, Path::new("/c")).is_empty());
    }

    #[test]
    fn default_path_should_sit_in_a_sibling_wt_dir_with_flattened_branch() {
        assert_eq!(
            default_path(Path::new("/srv/quay"), "feat/ci-cache"),
            Path::new("/srv/quay-wt/feat-ci-cache")
        );
        assert_eq!(default_path(Path::new("/"), "x"), Path::new("/repo-wt/x"));
    }
}
