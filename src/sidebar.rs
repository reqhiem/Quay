use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gpui_kit::assets::IconName;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::project::{Host, Location, Project, Worktree};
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
}

impl EventEmitter<WorktreeSelected> for ProjectsSidebar {}

impl ProjectsSidebar {
    pub fn new(projects: Vec<Project>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let projects: Vec<_> = projects
            .into_iter()
            .enumerate()
            .map(|(i, p)| ProjectState {
                name: p.name,
                expanded: i == 0,
                locations: p
                    .locations
                    .into_iter()
                    .map(|location| LocationState {
                        location,
                        worktrees: Load::Loading,
                    })
                    .collect(),
            })
            .collect();
        let this = Self {
            projects,
            selected: None,
        };
        for (p, project) in this.projects.iter().enumerate() {
            for l in 0..project.locations.len() {
                this.load(p, l, cx);
            }
        }
        this
    }

    fn load(&self, p: usize, l: usize, cx: &mut Context<Self>) {
        let location = self.projects[p].locations[l].location.clone();
        let task = cx
            .background_spawn(async move { worktree::list(&location).map_err(|e| e.to_string()) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                let Some(state) = this
                    .projects
                    .get_mut(p)
                    .and_then(|p| p.locations.get_mut(l))
                else {
                    return;
                };
                state.worktrees = match result {
                    Ok(list) => {
                        // Start on the worktree the project was opened at.
                        if this.selected.is_none()
                            && state.location.host == Host::Local
                            && list.iter().any(|w| w.path == state.location.path)
                        {
                            this.selected = Some((Host::Local, state.location.path.clone()));
                        }
                        Load::Loaded(list)
                    }
                    Err(e) => Load::Failed(e),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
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
        .text_size(rems(0.8125))
        .text_color(cx.theme().sidebar_foreground)
}

/// Hover, selected and keyboard-focus states; Enter and Space fire `on_click`.
fn actionable(row: Stateful<Div>, selected: bool, cx: &App) -> Stateful<Div> {
    let (hover, active) = (cx.theme().list_hover, cx.theme().list_active);
    row.focusable()
        .tab_stop(true)
        .when(selected, |s| s.bg(active))
        .hover(move |s| if selected { s } else { s.bg(hover) })
        .focus_visible(move |s| s.bg(hover))
}

fn note(text: String, color: Hsla) -> Div {
    div()
        .h(rems(1.625))
        .pl_8()
        .pr_2()
        .flex()
        .items_center()
        .text_xs()
        .text_color(color)
        .truncate()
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
                .into_any_element(),
            );
            if !project.expanded {
                continue;
            }
            for state in &project.locations {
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
                        .child(div().flex_shrink_0().child(match &loc.host {
                            Host::Local => HOSTNAME.clone(),
                            Host::Ssh(h) => h.clone(),
                        }))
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
                        .into_any_element(),
                );
                match &state.worktrees {
                    Load::Loading => rows.push(note("Loading…".into(), muted).into_any_element()),
                    Load::Failed(e) => rows.push(
                        note(format!("Can't list worktrees: {e}"), theme.danger).into_any_element(),
                    ),
                    Load::Loaded(list) => {
                        for w in list {
                            let key = (loc.host.clone(), w.path.clone());
                            let selected = self.selected.as_ref() == Some(&key);
                            let label = w
                                .branch
                                .clone()
                                .unwrap_or_else(|| w.head.chars().take(7).collect());
                            rows.push(
                                actionable(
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
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.selected = Some(key.clone());
                                    cx.emit(WorktreeSelected {
                                        host: key.0.clone(),
                                        path: key.1.clone(),
                                    });
                                    cx.notify();
                                }))
                                .child(Icon::new(IconName::GitBranch).size_4().text_color(muted))
                                .child(div().flex_1().min_w_0().truncate().child(label))
                                .into_any_element(),
                            );
                        }
                    }
                }
            }
        }

        v_flex()
            .id("projects")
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
                    .child(Icon::new(IconName::Plus).size_4()),
            )
            .children(rows)
    }
}
