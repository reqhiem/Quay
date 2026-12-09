use super::host::{self, Shown};
use super::*;
use crate::path_drop::drag_label;
use crate::project::display_name;
use crate::theme::palette;
use crate::worktree::SshFailure;
use gpui_kit::component::spinner::Spinner;

fn display_path(location: &Location) -> String {
    match &location.host {
        Host::Local => {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            match home.and_then(|h| location.path.strip_prefix(h).ok().map(Path::to_path_buf)) {
                Some(rest) => format!("~/{}", rest.display()),
                None => location.path.display().to_string(),
            }
        }
        Host::Ssh(_) => location.path.display().to_string(),
    }
}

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

fn card(id: String, selected: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let ring = theme.ring;
    let card = v_flex()
        .id(ElementId::from(id))
        .w_full()
        .flex_shrink_0()
        .gap_0p5()
        .px_2p5()
        .py_1p5()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.group_box)
        .text_color(theme.sidebar_foreground);
    actionable(card, selected, cx).when(selected, move |card| card.border_color(ring))
}

pub(super) struct DraggedProject(usize);

pub(super) struct ProjectGhost {
    id: usize,
    offset: Point<Pixels>,
    name: SharedString,
}

impl Render for ProjectGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // gpui draws the ghost from the grab point; it hangs below and right of the pointer.
        div()
            .pl(self.offset.x + px(12.))
            .pt(self.offset.y + px(20.))
            .child(
                drag_label(cx)
                    .child(Avatar::new(self.name.clone()))
                    .child(self.name.clone()),
            )
    }
}

enum Meta {
    Branch(String),
    Path(String),
    /// Why the folder couldn't be listed, and whether ssh itself failed.
    Unreachable(String, bool),
}

struct Folder {
    key: Location,
    meta: Meta,
    selectable: bool,
    remove_location: bool,
    remove_worktree: Option<Worktree>,
}

fn retry_text(host: &Host, ssh: bool) -> String {
    match host {
        Host::Ssh(host) if ssh => format!("Can't reach {host}"),
        _ => "Can't read folder".to_owned(),
    }
}

fn agent_counts(agents: &[Agent]) -> Vec<(Agent, usize)> {
    Agent::ALL
        .into_iter()
        .filter_map(|agent| {
            let n = agents.iter().filter(|a| **a == agent).count();
            (n > 0).then_some((agent, n))
        })
        .collect()
}

fn project_meta<'a>(statuses: impl Iterator<Item = &'a WorktreeStatus>) -> Option<(String, bool)> {
    let (mut waiting, mut running) = (0, 0);
    for status in statuses {
        waiting += usize::from(status.waiting);
        running += status.agents.len();
    }
    let parts: Vec<String> = [
        (running > 0).then(|| format!("{running} agent{}", if running == 1 { "" } else { "s" })),
        (waiting > 0).then(|| format!("{waiting} waiting")),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| (parts.join(" · "), waiting > 0))
}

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

impl ProjectsSidebar {
    fn status_badges(&self, key: &Location, cx: &App) -> Vec<AnyElement> {
        let Some(status) = self.status.get(key) else {
            return Vec::new();
        };
        let mut badges: Vec<AnyElement> = agent_counts(&status.agents)
            .into_iter()
            .map(|(agent, n)| {
                let id = format!(
                    "agent:{}:{}:{agent:?}",
                    host_key(&key.host),
                    key.path.display()
                );
                agent_badge(id, agent, n, cx).into_any_element()
            })
            .collect();
        if status.waiting {
            let warning = cx.theme().warning;
            badges.push(
                h_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .text_xs()
                    .text_color(warning)
                    .child(div().size_1p5().rounded_full().bg(warning))
                    .child("needs input")
                    .into_any_element(),
            );
        }
        badges
    }

    fn project_card(&self, p: usize, cx: &mut Context<Self>) -> AnyElement {
        let (key, project) = (self.projects[p].key(), &self.projects[p]);
        let (id, last) = (project.id, self.projects.len() - 1);
        let hosts: Vec<AnyElement> = project
            .shown_hosts(&self.hosts)
            .into_iter()
            .map(|dest| {
                let status = self.hosts.get(dest).cloned().unwrap_or_default();
                self.host_button(&key, dest, status, project.target(dest), cx)
            })
            .collect();
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let editor = self.editing(&Rename::Project(p));
        let sidebar = cx.entity().downgrade();
        let group = SharedString::from(format!("project:{key}"));
        let meta =
            (!project.expanded)
                .then(|| {
                    project_meta(project.locations.iter().flat_map(|state| {
                        location_status(&self.status, &state.location, &state.known)
                    }))
                })
                .flatten();
        let row = h_flex()
            .id(ElementId::from(group.clone()))
            .group(group.clone())
            .h_8()
            .px_2()
            .gap_1p5()
            .flex_shrink_0()
            .rounded_md()
            // Room for the focus ring, so focusing the card doesn't shift it.
            .border_1()
            .border_color(transparent_black())
            .text_color(theme.sidebar_foreground);
        let name = SharedString::from(project.name.clone());
        let draggable = self.projects.len() > 1 && editor.is_none();
        actionable(row, false, cx)
            .role(Role::Button)
            .aria_label(project.name.clone())
            // A slip released on the card before the list redraws is the click it was meant to be.
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if this.dragged_project(cx) == Some(id)
                        && let Some(project) = this.projects.iter_mut().find(|p| p.id == id)
                    {
                        project.expanded ^= true;
                        this.renaming = None;
                        cx.notify();
                    }
                }),
            )
            .when(draggable, |card| {
                let sidebar = cx.weak_entity();
                card.on_drag(DraggedProject(id), move |_, offset, _, cx| {
                    let name = name.clone();
                    let ghost = cx.new(|_| ProjectGhost { id, offset, name });
                    sidebar
                        .update(cx, |this, _| this.dragging = Some(ghost.downgrade()))
                        .ok();
                    ghost
                })
            })
            .when(editor.is_none(), |card| {
                card.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    this.renaming = None;
                    this.projects[p].expanded ^= true;
                    // The first click of a double click already toggled it.
                    if event.click_count() >= 2 {
                        this.projects[p].expanded ^= true;
                        this.start_rename(Rename::Project(p), window, cx);
                    }
                    cx.notify();
                }))
            })
            .when(editor.is_none(), |card| {
                card.key_context(PROJECT_CARD)
                    .on_action(cx.listener(move |this, _: &MoveProjectUp, window, cx| {
                        this.shift_project(id, false, window, cx)
                    }))
                    .on_action(cx.listener(move |this, _: &MoveProjectDown, window, cx| {
                        this.shift_project(id, true, window, cx)
                    }))
            })
            .when(editor.is_some(), |card| {
                card.on_action(
                    cx.listener(|this, _: &Escape, window, cx| {
                        this.finish_rename(false, window, cx)
                    }),
                )
            })
            .child(
                Icon::new(if project.expanded {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size_4()
                .text_color(muted),
            )
            .child(Avatar::new(project.name.clone()))
            .child(match &editor {
                Some(input) => div().flex_1().min_w_0().child(Input::new(input).small()),
                None => div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(rems(0.875))
                    .line_height(rems(1.25))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(project.name.clone()),
            })
            .when(!hosts.is_empty(), |row| {
                row.child(h_flex().flex_shrink_0().gap_0p5().children(hosts))
            })
            .when_some(meta, |row, (meta, waiting)| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(if waiting { theme.warning } else { muted })
                        .child(meta),
                )
            })
            .child(
                div()
                    .flex_shrink_0()
                    .invisible()
                    .group_hover(group, |s| s.visible())
                    // A press here only adds: no project drag.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new(ElementId::from(format!("add-ssh:{key}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Server)
                            .tooltip("Add SSH location…")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                // Don't also toggle the project card underneath.
                                cx.stop_propagation();
                                this.add_ssh_location(Some(p), window, cx)
                            })),
                    ),
            )
            .context_menu(move |menu, _, _| {
                menu.item(menu_item(
                    "Rename",
                    IconName::Pencil,
                    &sidebar,
                    move |this, window, cx| this.start_rename(Rename::Project(p), window, cx),
                ))
                .item(menu_item(
                    "Add SSH location…",
                    IconName::Server,
                    &sidebar,
                    move |this, window, cx| this.add_ssh_location(Some(p), window, cx),
                ))
                .separator()
                .item(
                    menu_item(
                        "Move up",
                        IconName::MoveUp,
                        &sidebar,
                        move |this, window, cx| this.shift_project(id, false, window, cx),
                    )
                    .action(Box::new(MoveProjectUp))
                    .disabled(p == 0),
                )
                .item(
                    menu_item(
                        "Move down",
                        IconName::MoveDown,
                        &sidebar,
                        move |this, window, cx| this.shift_project(id, true, window, cx),
                    )
                    .action(Box::new(MoveProjectDown))
                    .disabled(p == last),
                )
            })
            .into_any_element()
    }

    fn host_button(
        &self,
        key: &str,
        dest: &str,
        status: HostStatus,
        target: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let glyph = status_glyph(status.shown(), px(12.), cx);
        let button = h_flex()
            .id(ElementId::from(format!("host-status:{key}:{dest}")))
            .size_4()
            .flex_shrink_0()
            .justify_center()
            .rounded_full()
            .border_2()
            .border_color(transparent_black())
            // A press here only checks: no project drag.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        let checked = dest.to_owned();
        let check =
            move |this: &mut Self, cx: &mut Context<Self>| this.probe(checked.clone(), true, cx);
        self.host_status(button, dest, Some(status), target, check, cx)
            .child(glyph)
            .into_any_element()
    }

    /// The whole 20px lane is the button; it overhangs a 16px slot right and down, so the Server
    /// icon keeps the Laptop's column. A click checks the host now, or opens `location` while no
    /// opened location has connected to the host (`status` is `None`).
    fn host_icon(
        &self,
        id: &str,
        dest: &str,
        status: Option<HostStatus>,
        target: Option<String>,
        location: Location,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, raised, strong) = (theme.muted_foreground, theme.popover, theme.input);
        let chip = h_flex()
            .absolute()
            .left(px(6.))
            .top(px(6.))
            .size_3()
            .justify_center()
            .rounded_full()
            .border_1()
            .border_color(strong)
            .bg(raised)
            .child(status_glyph(
                status.as_ref().map_or(Shown::Unknown, HostStatus::shown),
                px(9.),
                cx,
            ));
        // The focus border is always there, transparent, so focus doesn't shift the icon.
        let lane = div()
            .id(ElementId::from(format!("host:{id}")))
            .absolute()
            .top_0()
            .left_0()
            .size_5()
            .rounded_sm()
            .border_2()
            .border_color(transparent_black())
            .child(
                Icon::new(IconName::Server)
                    .absolute()
                    .left(px(-2.))
                    .top(px(-2.))
                    .size_4()
                    .text_color(muted),
            )
            .child(chip);
        let (checked, connected) = (dest.to_owned(), status.is_some());
        let click = move |this: &mut Self, cx: &mut Context<Self>| {
            if connected {
                this.probe(checked.clone(), true, cx)
            } else {
                this.open(&location, cx)
            }
        };
        div()
            .relative()
            .size_4()
            .flex_shrink_0()
            .child(self.host_status(lane, dest, status, target, click, cx))
            .into_any_element()
    }

    /// Makes `button` show `dest`'s status, `None` while not connected: its label, its tooltip,
    /// and `click`.
    fn host_status(
        &self,
        button: Stateful<Div>,
        dest: &str,
        status: Option<HostStatus>,
        target: Option<String>,
        click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (label, _, _) = host::describe(status.as_ref(), dest, Instant::now());
        let tip = dest.to_owned();
        actionable(button, false, cx)
            .role(Role::Button)
            .aria_label(label)
            .tooltip(move |window, cx| {
                let (dest, target, status) = (tip.clone(), target.clone(), status.clone());
                Tooltip::element(move |_, cx| {
                    host_tooltip(&dest, target.as_deref(), status.as_ref(), cx)
                })
                .py_1()
                .build(window, cx)
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                // Don't also toggle or select the card underneath.
                cx.stop_propagation();
                click(this, cx)
            }))
    }

    fn location_cards(&self, p: usize, l: usize, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let state = &self.projects[p].locations[l];
        let loc = &state.location;
        // Without worktree cards to pick, the location itself is the worktree; it stays one
        // while it holds tabs, or they would be unreachable.
        let own = state.selectable(
            self.selected.as_ref() == Some(loc),
            self.status.get(loc).map_or(0, |s| s.tabs + s.asleep),
        );
        let failed = match &state.worktrees {
            Load::Failed { error, ssh } => Some((error.clone(), *ssh)),
            _ => None,
        };
        let rows = state.rows();
        let mut cards = Vec::new();
        // A failed reload keeps the last listing's cards, and the location is then one of them.
        if rows.is_empty() || own {
            let meta = failed.map_or_else(
                || Meta::Path(display_path(loc)),
                |(error, ssh)| Meta::Unreachable(error, ssh),
            );
            let folder = Folder {
                key: loc.clone(),
                meta,
                selectable: own,
                remove_location: true,
                remove_worktree: None,
            };
            cards.push(self.folder_card(p, l, folder, cx));
        } else if let Some((error, ssh)) = failed {
            let id = format!("{}:{}", self.projects[p].key(), host_key(&loc.host));
            cards.push(
                self.retry_line(id, loc, error, ssh, cx)
                    .px_2p5()
                    .into_any_element(),
            );
        }
        for (i, w) in rows.iter().enumerate() {
            // The first listed worktree is the main checkout; the location may be another.
            let is_location = i == 0 || w.path == loc.path;
            let folder = Folder {
                key: Location {
                    host: loc.host.clone(),
                    path: w.path.clone(),
                },
                meta: Meta::Branch(worktree_label(w)),
                selectable: true,
                remove_location: is_location,
                remove_worktree: (!is_location).then(|| w.clone()),
            };
            cards.push(self.folder_card(p, l, folder, cx));
        }
        if let Some((_, form)) = self.creating.as_ref().filter(|c| c.0 == *loc) {
            cards.push(form.clone().into_any_element());
        }
        cards
    }

    /// A failure of ssh itself takes the host status's warning colour; a folder that can't be
    /// listed is an error.
    fn retry_line(
        &self,
        id: String,
        loc: &Location,
        error: String,
        ssh: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let text = retry_text(&loc.host, ssh);
        let retry = loc.clone();
        h_flex()
            .gap_1()
            .h(rems(1.125))
            .text_xs()
            .text_color(if ssh {
                cx.theme().warning
            } else {
                cx.theme().danger
            })
            .child(Icon::new(IconName::TriangleAlert).size_3p5())
            .child(
                h_flex()
                    .id(ElementId::from(format!("retry:{id}")))
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .cursor_pointer()
                    .tooltip(move |window, cx| Tooltip::new(error.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.retry(&retry, cx)
                    }))
                    .child(div().min_w_0().truncate().child(text))
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child("·")
                            .child(Icon::new(IconName::RotateCcw).size_3p5())
                            .child("Retry"),
                    ),
            )
    }

    fn folder_card(
        &self,
        p: usize,
        l: usize,
        folder: Folder,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, subtle) = (theme.muted_foreground, rgb(palette().text_subtle));
        let ring = theme.ring;
        let (project, state) = (&self.projects[p], &self.projects[p].locations[l]);
        let (key, loc) = (folder.key, &state.location);
        let name = display_name(&project.aliases, &key);
        let editor = self.editing(&Rename::Folder(p, key.clone()));
        let id = format!(
            "{}:{}:{}",
            project.key(),
            host_key(&key.host),
            key.path.display()
        );
        let unreachable = matches!(folder.meta, Meta::Unreachable(..));
        let unopened = !state.opened();
        let icon = if matches!(folder.meta, Meta::Branch(_)) {
            IconName::GitBranch
        } else {
            IconName::Folder
        };
        let (tabs, own) = self.status.get(&key).map_or((0, 0), |s| (s.tabs, s.asleep));
        // A not-connected card stands for the location's worktrees, so it counts all theirs.
        let asleep = match unopened {
            true => location_status(&self.status, loc, &state.known)
                .map(|s| s.asleep)
                .sum(),
            false => own,
        };
        let tip = SharedString::from(key.host.tooltip(state.target.as_deref()));

        let meta = match folder.meta {
            Meta::Unreachable(error, ssh) => self.retry_line(id.clone(), loc, error, ssh, cx),
            Meta::Branch(text) | Meta::Path(text) => h_flex()
                .gap_1()
                .h(rems(1.125))
                .text_xs()
                .child(Icon::new(icon).size_3p5().text_color(muted))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(muted)
                        .child(text),
                )
                .when(!unopened && asleep == 0, |meta| {
                    meta.child(Icon::new(IconName::Terminal).size_3p5().text_color(subtle))
                        .child(div().text_color(subtle).child(tabs.to_string()))
                })
                .when(asleep > 0, |meta| {
                    let wake = if unopened { "connect" } else { "wake" };
                    meta.child(asleep_count(&id, asleep, wake, subtle))
                }),
        };

        let hint = h_flex().h(rems(1.125)).text_xs().text_color(subtle).child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child("Enter saves · Esc cancels · empty = folder name"),
        );
        let selected = self.selected.as_ref() == Some(&key);
        let select = folder.selectable.then(|| key.clone());
        let (click_key, menu_key, opened) = (key.clone(), key.clone(), loc.clone());
        let disconnect = (matches!(loc.host, Host::Ssh(_)) && !unopened).then(|| {
            let name = display_name(&project.aliases, loc);
            (loc.clone(), format!("{name} ({})", loc.host.label()))
        });
        let sleep = (tabs > 0).then(|| SleepFolder {
            worktree: key.clone(),
            name: name.clone(),
        });
        let sidebar = cx.entity().downgrade();
        let plain = matches!(&state.worktrees, Load::Loaded(list) if list.is_empty());
        let loading = matches!(state.worktrees, Load::Loading | Load::Unopened);
        let (location, remove_location, remove_worktree) =
            (loc.clone(), folder.remove_location, folder.remove_worktree);
        card(id.clone(), selected, cx)
            .role(Role::Button)
            .aria_label(match asleep {
                0 => name.clone(),
                n => format!("{name}, {} asleep", tabs_phrase(n)),
            })
            .when(editor.is_none(), |card| {
                card.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        let target = Rename::Folder(p, click_key.clone());
                        this.start_rename(target, window, cx);
                    } else if unopened {
                        this.open(&opened, cx);
                    } else if let Some(key) = &select {
                        this.select(Some(key.clone()), cx);
                    }
                }))
            })
            .when(editor.is_some(), |card| {
                card.border_color(ring).on_action(
                    cx.listener(|this, _: &Escape, window, cx| {
                        this.finish_rename(false, window, cx)
                    }),
                )
            })
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        // Clips only these, so the host icon's lane can overhang the row.
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1p5()
                            .overflow_hidden()
                            .child(match &editor {
                                Some(input) => {
                                    div().flex_1().min_w_0().child(Input::new(input).small())
                                }
                                None => div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(rems(0.8125))
                                    .line_height(rems(1.25))
                                    .font_weight(FontWeight::MEDIUM)
                                    .when(unreachable, |name| name.text_color(muted))
                                    .child(name),
                            })
                            .children(if unreachable || editor.is_some() {
                                Vec::new()
                            } else {
                                self.status_badges(&key, cx)
                            }),
                    )
                    .child(match host::of(&self.hosts, &key.host) {
                        Some((dest, status)) => {
                            let status = connected(&self.projects, dest).then_some(status);
                            let target = state.target.clone();
                            self.host_icon(&id, dest, status, target, loc.clone(), cx)
                        }
                        None => div()
                            .id(ElementId::from(format!("host:{id}")))
                            .flex_shrink_0()
                            .child(Icon::new(IconName::Laptop).size_4().text_color(muted))
                            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                            .into_any_element(),
                    }),
            )
            .child(if editor.is_some() { hint } else { meta })
            .context_menu(move |menu, _, _| {
                let rename = menu_key.clone();
                let mut menu = menu.item(menu_item(
                    "Rename",
                    IconName::Pencil,
                    &sidebar,
                    move |this, window, cx| {
                        this.start_rename(Rename::Folder(p, rename.clone()), window, cx)
                    },
                ));
                if !plain {
                    menu = menu.item(
                        menu_item(
                            "New worktree…",
                            IconName::Plus,
                            &sidebar,
                            move |this, window, cx| this.new_worktree(p, l, window, cx),
                        )
                        // Until listed, a remote `~/…` location has no real path to put the new
                        // worktree next to.
                        .disabled(loading),
                    );
                }
                if sleep.is_some() || disconnect.is_some() {
                    menu = menu.separator();
                }
                if let Some(sleep) = &sleep {
                    let (worktree, name) = (sleep.worktree.clone(), sleep.name.clone());
                    menu = menu.item(menu_item(
                        "Sleep",
                        IconName::Moon,
                        &sidebar,
                        move |_, _, cx| {
                            cx.emit(SleepFolder {
                                worktree: worktree.clone(),
                                name: name.clone(),
                            })
                        },
                    ));
                }
                if let Some((location, name)) = &disconnect {
                    let (location, name) = (location.clone(), name.clone());
                    menu = menu.item(menu_item(
                        "Disconnect",
                        IconName::Unplug,
                        &sidebar,
                        move |this, _, cx| this.disconnect(&location, name.clone(), cx),
                    ));
                }
                if remove_location || remove_worktree.is_some() {
                    menu = menu.separator();
                }
                if remove_location {
                    let location = location.clone();
                    menu = menu.item(menu_item(
                        "Remove location…",
                        IconName::Trash,
                        &sidebar,
                        move |this, window, cx| {
                            if let Some((p, l)) = this.find_location(&location) {
                                this.remove_location(p, l, window, cx)
                            }
                        },
                    ));
                }
                if let Some(w) = &remove_worktree {
                    let (w, location) = (w.clone(), location.clone());
                    menu = menu.item(menu_item(
                        "Remove worktree…",
                        IconName::Trash,
                        &sidebar,
                        move |this, window, cx| {
                            this.remove_worktree(location.clone(), w.clone(), window, cx)
                        },
                    ));
                }
                menu
            })
            .into_any_element()
    }
}

/// The host status's shape, `size` across: shape tells the states apart, not only colour.
fn status_glyph(shown: Shown, size: Pixels, cx: &App) -> AnyElement {
    let theme = cx.theme();
    // The design's status dot and ring: 7px beside a 12px glyph.
    let dot = || div().size(size * (7. / 12.)).rounded_full();
    match shown {
        Shown::Unknown => dot()
            .border(size * 0.125)
            .border_color(rgb(palette().text_subtle))
            .into_any_element(),
        Shown::Checking => Spinner::new()
            .icon(IconName::LoaderCircle)
            .color(theme.muted_foreground)
            .with_size(size)
            .into_any_element(),
        Shown::Connected => dot().bg(theme.success).into_any_element(),
        Shown::Failed(failure) => Icon::new(match failure {
            SshFailure::Unreachable => IconName::TriangleAlert,
            SshFailure::AuthFailed => IconName::Lock,
            SshFailure::HostKey => IconName::ShieldAlert,
        })
        .with_size(size)
        .text_color(theme.warning)
        .into_any_element(),
    }
}

fn host_tooltip(dest: &str, target: Option<&str>, status: Option<&HostStatus>, cx: &App) -> Div {
    let theme = cx.theme();
    let (title, detail, words) = host::describe(status, dest, Instant::now());
    v_flex()
        .max_w(rems(17.5))
        .gap_0p5()
        .text_xs()
        .line_height(rems(1.125))
        .child(div().font_weight(FontWeight::MEDIUM).child(title))
        .when_some(target.filter(|t| *t != dest), |tip, target| {
            tip.child(
                div()
                    .text_color(theme.muted_foreground)
                    .child(target.to_owned()),
            )
        })
        .when_some(detail, |tip, detail| {
            tip.child(div().text_color(theme.muted_foreground).child(detail))
        })
        .when_some(words, |tip, words| {
            tip.child(
                div()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground)
                    .child(words),
            )
        })
}

/// Saved tabs of a sleeping folder: a moon, not the terminal, so it reads as asleep.
fn asleep_count(id: &str, asleep: usize, wake: &str, color: Rgba) -> Stateful<Div> {
    let tip = SharedString::from(format!("{} asleep · click to {wake}", tabs_phrase(asleep)));
    h_flex()
        .id(ElementId::from(format!("asleep:{id}")))
        .gap_1()
        .text_color(color)
        .child(Icon::new(IconName::Moon).size_3p5())
        .child(asleep.to_string())
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
}

fn menu_item(
    label: &'static str,
    icon: IconName,
    sidebar: &WeakEntity<ProjectsSidebar>,
    act: impl Fn(&mut ProjectsSidebar, &mut Window, &mut Context<ProjectsSidebar>) + 'static,
) -> PopupMenuItem {
    let sidebar = sidebar.clone();
    PopupMenuItem::new(label)
        .icon(icon)
        .on_click(move |_, window, cx| {
            sidebar.update(cx, |this, cx| act(this, window, cx)).ok();
        })
}

impl ProjectsSidebar {
    fn dragged_project(&self, cx: &App) -> Option<usize> {
        // gpui has no drag-end event, but the ghost lives exactly as long as its drag.
        let ghost = self.dragging.as_ref()?.upgrade()?;
        cx.has_active_drag().then(|| ghost.read(cx).id)
    }

    /// A drop zone for `slot`. Its 2 px border is the insertion line, drawn on `above` or below
    /// the zone, and shows while a project that would move is over it.
    fn drop_slot(
        &self,
        zone: Div,
        above: bool,
        from: usize,
        slot: usize,
        cx: &Context<Self>,
    ) -> Div {
        let ring = cx.theme().ring;
        let zone = if above {
            zone.border_t_2()
        } else {
            zone.border_b_2()
        };
        zone.border_color(transparent_black())
            .when(landing(self.projects.len(), from, slot).is_some(), |zone| {
                zone.drag_over::<DraggedProject>(move |style, _, _, _| style.border_color(ring))
            })
            .on_drop(
                cx.listener(move |this, dragged: &DraggedProject, window, cx| {
                    this.move_project(dragged.0, slot, window, cx)
                }),
            )
    }
}

impl Render for ProjectsSidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, sidebar_bg, border) =
            (theme.muted_foreground, theme.sidebar, theme.sidebar_border);
        let mut rows: Vec<AnyElement> = Vec::new();

        let from = self
            .dragged_project(cx)
            .and_then(|id| self.projects.iter().position(|p| p.id == id));
        for p in 0..self.projects.len() {
            let mut group = vec![self.project_card(p, cx)];
            if self.projects[p].expanded {
                let mut cards: Vec<AnyElement> = (0..self.projects[p].locations.len())
                    .flat_map(|l| self.location_cards(p, l, cx))
                    .collect();
                if let Some((_, form)) = self.adding_ssh.as_ref().filter(|c| c.0 == Some(p)) {
                    cards.push(form.clone().into_any_element());
                }
                group.push(
                    v_flex()
                        .w_full()
                        .flex_shrink_0()
                        .gap_1()
                        .pl(rems(0.875))
                        .pb_2()
                        .children(cards)
                        .into_any_element(),
                );
            }
            // Each half of another project's group takes the slot on its side.
            let zones = from.filter(|&from| from != p).map(|from| {
                // The zones reach 3 px into the gaps, so the line sits centred in them.
                let half = || div().absolute().left_0().right_0();
                [
                    self.drop_slot(half().top(px(-3.)).bottom(relative(0.5)), true, from, p, cx),
                    self.drop_slot(
                        half().top(relative(0.5)).bottom(px(-3.)),
                        false,
                        from,
                        p + 1,
                        cx,
                    ),
                ]
            });
            rows.push(
                v_flex()
                    .id(("project", self.projects[p].id))
                    .relative()
                    .w_full()
                    .flex_shrink_0()
                    .gap_1()
                    .when(from == Some(p), |group| group.opacity(0.4))
                    .children(group)
                    .children(zones.into_iter().flatten())
                    .into_any_element(),
            );
        }
        // The empty list below the last group takes the end slot too.
        if let Some(from) = from {
            let zone = div().absolute().top(px(-3.)).left_0().right_0().bottom_0();
            let end = self.drop_slot(zone, true, from, self.projects.len(), cx);
            rows.push(div().relative().flex_1().child(end).into_any_element());
        }
        if self.projects.is_empty() {
            rows.push(
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(muted)
                    .child("No projects yet")
                    .into_any_element(),
            );
        }
        if let Some((_, form)) = self.adding_ssh.as_ref().filter(|c| c.0.is_none()) {
            rows.push(form.clone().into_any_element());
        }

        v_flex()
            .id("projects")
            .track_focus(&self.focus)
            .w(WIDTH)
            .h_full()
            .flex_shrink_0()
            .p_2()
            .gap_1()
            .overflow_y_scroll()
            .bg(sidebar_bg)
            .border_r_1()
            .border_color(border)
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
                            .on_click(
                                cx.listener(|this, _, window, cx| this.add_project(window, cx)),
                            ),
                    ),
            )
            .children(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::{Agent, Host, WorktreeStatus, agent_counts, project_meta, retry_text};

    #[test]
    fn retry_text_should_blame_the_host_only_when_ssh_failed() {
        let remote = Host::Ssh("box".into());
        assert_eq!(retry_text(&remote, true), "Can't reach box");
        assert_eq!(retry_text(&remote, false), "Can't read folder");
        assert_eq!(retry_text(&Host::Local, false), "Can't read folder");
        assert_eq!(retry_text(&Host::Local, true), "Can't read folder");
    }

    #[test]
    fn agent_counts_should_group_in_picker_order() {
        let agents = [Agent::Codex, Agent::ClaudeCode, Agent::Codex];
        assert_eq!(
            agent_counts(&agents),
            [(Agent::ClaudeCode, 1), (Agent::Codex, 2)]
        );
    }

    #[test]
    fn project_meta_should_count_running_programs_and_waiting_worktrees() {
        let status = |agents: Vec<Agent>, waiting| WorktreeStatus {
            agents,
            tabs: 1,
            waiting,
            asleep: 0,
        };
        let statuses = [
            status(vec![Agent::Codex], true),
            status(vec![Agent::Shell, Agent::ClaudeCode], false),
        ];
        assert_eq!(
            project_meta(statuses.iter()),
            Some(("3 agents · 1 waiting".into(), true))
        );
    }

    #[test]
    fn project_meta_should_say_agent_for_one() {
        let status = WorktreeStatus {
            agents: vec![Agent::Codex],
            tabs: 1,
            waiting: false,
            asleep: 0,
        };
        assert_eq!(
            project_meta([status].iter()),
            Some(("1 agent".into(), false))
        );
    }

    #[test]
    fn project_meta_should_be_none_when_idle() {
        assert_eq!(project_meta(std::iter::empty()), None);
    }
}
