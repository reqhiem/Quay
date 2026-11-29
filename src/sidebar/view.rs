use super::*;

pub(super) fn host_name(host: &Host) -> String {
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

/// What is running in a worktree: each agent type once, in picker order, with its count.
fn agent_counts(agents: &[Agent]) -> Vec<(Agent, usize)> {
    Agent::ALL
        .into_iter()
        .filter_map(|agent| {
            let n = agents.iter().filter(|a| **a == agent).count();
            (n > 0).then_some((agent, n))
        })
        .collect()
}

/// A collapsed project's summary, e.g. "1 needs input · 2 running"; `None` when idle.
fn project_meta<'a>(statuses: impl Iterator<Item = &'a WorktreeStatus>) -> Option<(String, bool)> {
    let (mut waiting, mut running) = (0, 0);
    for status in statuses {
        waiting += usize::from(status.waiting);
        running += status.agents.len();
    }
    let parts: Vec<String> = [
        (waiting > 0).then(|| format!("{waiting} needs input")),
        (running > 0).then(|| format!("{running} running")),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| (parts.join(" · "), waiting > 0))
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

impl ProjectsSidebar {
    /// The agent badges of worktree `key`, then "needs input" while a hidden program waits.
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
                .when_some(
                    (!project.expanded)
                        .then(|| {
                            project_meta(project.locations.iter().flat_map(|state| {
                                location_status(&self.status, &state.location, &state.known)
                            }))
                        })
                        .flatten(),
                    |row, (meta, waiting)| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(if waiting { theme.warning } else { muted })
                                .child(meta),
                        )
                    },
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
                            this.add_ssh_location(Some(p), window, cx)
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
                // Without worktree rows to pick, the location itself is the worktree; it stays one
                // while it holds tabs, or they would be unreachable.
                let own = state.selectable(
                    self.selected.as_ref() == Some(loc),
                    self.status.get(loc).map_or(0, |s| s.tabs),
                );
                let location_row = row(format!("location:{loc_id}"), rems(1.25), cx);
                let location_row = if own {
                    let key = loc.clone();
                    actionable(location_row, self.selected.as_ref() == Some(loc), cx)
                        .role(Role::Button)
                        .aria_label(host_name(&loc.host))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.select(Some(key.clone()), cx)),
                        )
                } else {
                    location_row
                };
                rows.push(
                    location_row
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
                        .when(own, |row| row.children(self.status_badges(loc, cx)))
                        .child(
                            Button::new(ElementId::from(format!("new-worktree:{loc_id}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Plus)
                                .tooltip("New worktree…")
                                // Until listed, a remote `~/…` location has no real path to
                                // put the new worktree next to.
                                .disabled(matches!(state.worktrees, Load::Loading))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    // Don't also select the location row underneath.
                                    cx.stop_propagation();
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
                            let key = Location {
                                host: loc.host.clone(),
                                path: w.path.clone(),
                            };
                            let selected = self.selected.as_ref() == Some(&key);
                            // The first listed worktree is the main checkout; the location may be another.
                            let removable = i > 0 && w.path != loc.path;
                            let item =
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
                                .role(Role::Button)
                                .aria_label(worktree_label(w))
                                .child(Icon::new(IconName::GitBranch).size_4().text_color(muted))
                                .child(div().flex_1().min_w_0().truncate().child(worktree_label(w)))
                                .children(self.status_badges(&key, cx))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| this.select(Some(key.clone()), cx),
                                ));
                            rows.push(if removable {
                                let (sidebar, w, location) =
                                    (cx.entity().downgrade(), w.clone(), loc.clone());
                                item.context_menu(move |menu, _, _| {
                                    let (sidebar, w, location) =
                                        (sidebar.clone(), w.clone(), location.clone());
                                    menu.item(
                                        PopupMenuItem::new("Remove worktree…")
                                            .icon(IconName::Trash)
                                            .on_click(move |_, window, cx| {
                                                let (w, location) = (w.clone(), location.clone());
                                                sidebar
                                                    .update(cx, |this, cx| {
                                                        this.remove_worktree(
                                                            location, w, window, cx,
                                                        )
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
            if let Some((_, form)) = self.adding_ssh.as_ref().filter(|c| c.0 == Some(p)) {
                rows.push(form.clone().into_any_element());
            }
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
    use super::{Agent, WorktreeStatus, agent_counts, project_meta};

    #[test]
    fn agent_counts_should_group_in_picker_order() {
        let agents = [Agent::Codex, Agent::ClaudeCode, Agent::Codex];
        assert_eq!(
            agent_counts(&agents),
            [(Agent::ClaudeCode, 1), (Agent::Codex, 2)]
        );
    }

    #[test]
    fn project_meta_should_count_waiting_worktrees_and_running_programs() {
        let status = |agents: Vec<Agent>, waiting| WorktreeStatus {
            agents,
            tabs: 1,
            waiting,
        };
        let statuses = [
            status(vec![Agent::Codex], true),
            status(vec![Agent::Shell, Agent::ClaudeCode], false),
        ];
        assert_eq!(
            project_meta(statuses.iter()),
            Some(("1 needs input · 3 running".into(), true))
        );
    }

    #[test]
    fn project_meta_should_be_none_when_idle() {
        assert_eq!(project_meta(std::iter::empty()), None);
    }
}
