use gpui_kit::Axis;
use serde::{Deserialize, Serialize};

use super::PaneId;
use super::layout::Layout;
use crate::agent::Agent;
use crate::project::{self, Host, Location, Project};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct SavedSet {
    pub(super) worktree: Location,
    #[serde(default)]
    pub(super) active: usize,
    pub(super) tabs: Vec<SavedTab>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(super) enum SavedTab {
    Panes {
        agent: Agent,
        layout: SavedLayout,
        #[serde(default)]
        focused: usize,
    },
    File {
        file: Location,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum SavedLayout {
    Pane(SavedPane),
    Split {
        axis: Axis,
        ratio: f32,
        a: Box<SavedLayout>,
        b: Box<SavedLayout>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct SavedPane {
    pub(super) agent: Agent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) session: Option<String>,
    /// A team's tmux session, which outlives Quay for the restored tab to attach to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tmux: Option<String>,
    /// A teammate's team, by its tmux session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) team: Option<String>,
    /// A teammate's tmux pane in the `team` session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) mate: Option<crate::tmux::PaneId>,
    #[serde(default = "yes")]
    pub(super) yolo: bool,
}

fn yes() -> bool {
    true
}

impl SavedPane {
    /// Teammate `mate` of the team in tmux session `team`. Not under `tmux`: Quay 0.5.1 restores
    /// any pane saved with one as the team's own and ends the team when that pane closes.
    pub(super) fn mate(agent: Agent, team: String, mate: crate::tmux::PaneId, yolo: bool) -> Self {
        SavedPane {
            agent,
            session: None,
            tmux: None,
            team: Some(team),
            mate: Some(mate),
            yolo,
        }
    }
}

impl SavedLayout {
    fn panes(&self) -> Vec<&SavedPane> {
        match self {
            SavedLayout::Pane(pane) => vec![pane],
            SavedLayout::Split { a, b, .. } => [a.panes(), b.panes()].concat(),
        }
    }

    pub(super) fn of(
        layout: &Layout,
        pane: &impl Fn(PaneId) -> SavedPane,
        ratio: &impl Fn(PaneId) -> f32,
    ) -> Self {
        match layout {
            Layout::Pane(id) => SavedLayout::Pane(pane(*id)),
            Layout::Split { id, axis, a, b } => SavedLayout::Split {
                axis: *axis,
                ratio: ratio(*id),
                a: Box::new(Self::of(a, pane, ratio)),
                b: Box::new(Self::of(b, pane, ratio)),
            },
        }
    }

    pub(super) fn build(
        &self,
        next: &mut PaneId,
        panes: &mut Vec<(PaneId, SavedPane)>,
        ratios: &mut Vec<(PaneId, f32)>,
    ) -> Layout {
        let take = |next: &mut PaneId| {
            *next += 1;
            *next - 1
        };
        match self {
            SavedLayout::Pane(pane) => {
                let id = take(next);
                panes.push((id, pane.clone()));
                Layout::Pane(id)
            }
            SavedLayout::Split { axis, ratio, a, b } => {
                let a = a.build(next, panes, ratios);
                let b = b.build(next, panes, ratios);
                let id = take(next);
                ratios.push((id, *ratio));
                Layout::Split {
                    id,
                    axis: *axis,
                    a: Box::new(a),
                    b: Box::new(b),
                }
            }
        }
    }
}

/// `panes`, the ones a tab starts by itself first, then the teammates, each with the pane of the
/// lead whose team it rejoins: `None` if that lead didn't come back.
pub(super) fn leads_first(
    mut panes: Vec<(PaneId, SavedPane)>,
) -> Vec<(PaneId, SavedPane, Option<PaneId>)> {
    panes.sort_by_key(|(_, p)| p.mate.is_some());
    let leads: Vec<(PaneId, String)> = (panes.iter())
        .filter(|(_, p)| p.mate.is_none())
        .filter_map(|(id, p)| Some((*id, p.tmux.clone()?)))
        .collect();
    let lead = |pane: &SavedPane| {
        let session = pane.team.as_ref()?;
        leads.iter().find(|(_, s)| s == session).map(|(id, _)| *id)
    };
    (panes.into_iter())
        .map(|(id, pane)| {
            let lead = pane.mate.and_then(|_| lead(&pane));
            (id, pane, lead)
        })
        .collect()
}

pub(super) fn prune(sets: Vec<SavedSet>, exists: impl Fn(&Location) -> bool) -> Vec<SavedSet> {
    let keep = |tab: &SavedTab| match tab {
        SavedTab::File { file } => exists(file),
        SavedTab::Panes { .. } => true,
    };
    sets.into_iter()
        .filter(|set| exists(&set.worktree))
        .filter_map(|mut set| {
            let active = set.tabs.iter().take(set.active).filter(|t| keep(t)).count();
            set.tabs.retain(keep);
            set.active = active.min(set.tabs.len().saturating_sub(1));
            (!set.tabs.is_empty()).then_some(set)
        })
        .collect()
}

pub(super) fn exists(projects: &[Project]) -> impl Fn(&Location) -> bool {
    move |location| match &location.host {
        Host::Local => location.path.exists(),
        host => projects
            .iter()
            .flat_map(|p| &p.locations)
            .any(|l| l.host == *host),
    }
}

pub(super) fn merge<'a>(
    mut live: Vec<SavedSet>,
    pending: impl Iterator<Item = &'a SavedSet>,
) -> Vec<SavedSet> {
    live.retain(|set| !set.tabs.is_empty());
    live.extend(pending.cloned());
    live.sort_by_key(|set| {
        (
            set.worktree.path.clone(),
            format!("{:?}", set.worktree.host),
        )
    });
    live
}

pub(super) fn teams(sets: &[SavedSet], host: &Host) -> Vec<String> {
    sets.iter()
        .filter(|set| set.worktree.host == *host)
        .flat_map(|set| &set.tabs)
        .filter_map(|tab| match tab {
            SavedTab::Panes { layout, .. } => Some(layout.panes()),
            SavedTab::File { .. } => None,
        })
        .flatten()
        .filter_map(|pane| pane.tmux.clone())
        .collect()
}

pub(super) fn load(projects: &[Project]) -> Vec<SavedSet> {
    let sets =
        project::config_file("tabs.json").map_or_else(Vec::new, |file| project::load_from(&file));
    prune(sets, exists(projects))
}

pub(super) fn save(sets: &[SavedSet]) -> std::io::Result<()> {
    let file = project::config_file("tabs.json")
        .ok_or_else(|| std::io::Error::other("no config directory"))?;
    project::save_to(&file, sets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str) -> Location {
        Location {
            host: Host::Local,
            path: path.into(),
        }
    }

    fn pane(agent: Agent, session: Option<&str>) -> SavedPane {
        SavedPane {
            agent,
            session: session.map(Into::into),
            tmux: None,
            team: None,
            mate: None,
            yolo: true,
        }
    }

    #[test]
    fn leads_first_should_join_each_teammate_to_its_leads_pane_wherever_it_was() {
        let mate = |team: &str, id| SavedPane::mate(Agent::ClaudeCode, team.into(), id, true);
        let panes = vec![
            (0, mate("t1", 4)),
            (1, team(None, "t1")),
            (2, pane(Agent::Shell, None)),
            (3, mate("gone", 7)),
        ];
        let order: Vec<_> = (leads_first(panes).into_iter())
            .map(|(id, _, lead)| (id, lead))
            .collect();
        assert_eq!(order, [(1, None), (2, None), (0, Some(1)), (3, None)]);
    }

    /// Quay 0.5.1 ends the team of any pane saved with `tmux` when that pane closes.
    #[test]
    fn a_saved_teammate_should_name_its_team_where_an_older_quay_looks_for_none() {
        let mate = SavedPane::mate(Agent::ClaudeCode, "t1".into(), 4, true);
        let json = serde_json::to_value(&mate).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"agent": "claude-code", "team": "t1", "mate": 4, "yolo": true})
        );
        let mate: SavedPane = serde_json::from_value(json).unwrap();
        let order: Vec<_> = (leads_first(vec![(0, mate), (1, team(None, "t1"))]).into_iter())
            .map(|(id, _, lead)| (id, lead))
            .collect();
        assert_eq!(order, [(1, None), (0, Some(1))]);
    }

    fn team(session: Option<&str>, tmux: &str) -> SavedPane {
        SavedPane {
            tmux: Some(tmux.into()),
            ..pane(Agent::ClaudeTeams, session)
        }
    }

    fn strip(worktree: &str, tabs: Vec<SavedTab>, active: usize) -> SavedSet {
        SavedSet {
            worktree: at(worktree),
            active,
            tabs,
        }
    }

    fn file(path: &str) -> SavedTab {
        SavedTab::File { file: at(path) }
    }

    fn split() -> SavedLayout {
        SavedLayout::Split {
            axis: Axis::Horizontal,
            ratio: 0.3,
            a: Box::new(SavedLayout::Pane(pane(Agent::ClaudeCode, Some("abc")))),
            b: Box::new(SavedLayout::Split {
                axis: Axis::Vertical,
                ratio: 0.5,
                a: Box::new(SavedLayout::Pane(pane(Agent::Codex, None))),
                b: Box::new(SavedLayout::Pane(pane(Agent::Shell, None))),
            }),
        }
    }

    #[test]
    fn a_file_tab_should_save_without_a_preview_flag() {
        assert_eq!(
            serde_json::to_value(file("/w/a.rs")).unwrap(),
            serde_json::json!({"kind": "file", "file": {"host": "Local", "path": "/w/a.rs"}})
        );
    }

    #[test]
    fn tabs_should_survive_a_save_and_a_restore() {
        let dir = std::env::temp_dir().join(format!("quay-tabs-round-trip-{}", std::process::id()));
        let path = dir.join("tabs.json");
        let saved = vec![strip(
            "/w",
            vec![
                SavedTab::Panes {
                    agent: Agent::ClaudeCode,
                    layout: split(),
                    focused: 2,
                },
                file("/w/a.rs"),
            ],
            1,
        )];
        project::save_to(&path, &saved).unwrap();
        let loaded: Vec<SavedSet> = project::load_from(&path);
        assert_eq!(loaded, saved);

        let SavedTab::Panes { layout, .. } = &loaded[0].tabs[0] else {
            unreachable!()
        };
        let (mut next, mut panes, mut ratios) = (10, Vec::new(), Vec::new());
        let built = layout.build(&mut next, &mut panes, &mut ratios);
        assert_eq!(built.panes(), [10, 11, 12]);
        assert_eq!(panes[0].1, pane(Agent::ClaudeCode, Some("abc")));
        assert_eq!(ratios.iter().map(|r| r.1).collect::<Vec<_>>(), [0.5, 0.3]);
        let again = SavedLayout::of(
            &built,
            &|id| panes.iter().find(|p| p.0 == id).unwrap().1.clone(),
            &|id| ratios.iter().find(|r| r.0 == id).unwrap().1,
        );
        assert_eq!(&again, layout);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_teams_pane_should_restore_with_its_leads_session_and_its_tmux_session() {
        let tab = SavedTab::Panes {
            agent: Agent::ClaudeTeams,
            layout: SavedLayout::Pane(team(Some("lead"), "quay-1-2")),
            focused: 0,
        };
        let json = serde_json::to_string(&tab).unwrap();
        let SavedTab::Panes { layout, .. } = serde_json::from_str(&json).unwrap() else {
            unreachable!()
        };
        let (mut next, mut panes, mut ratios) = (0, Vec::new(), Vec::new());
        layout.build(&mut next, &mut panes, &mut ratios);
        assert_eq!(panes, [(0, team(Some("lead"), "quay-1-2"))]);
        assert!(Agent::ClaudeTeams.resumes() && !Agent::Codex.resumes());
    }

    #[test]
    fn a_teams_pane_saved_before_tmux_sessions_were_kept_should_restore_without_one() {
        let pane: SavedPane =
            serde_json::from_str(r#"{"agent":"claude-teams","session":"lead"}"#).unwrap();
        assert_eq!(pane.tmux, None);
    }

    #[test]
    fn teams_should_list_the_tmux_sessions_saved_on_the_host() {
        let tabs = |a: &str, b: &str| {
            let tab = |layout| SavedTab::Panes {
                agent: Agent::ClaudeTeams,
                layout,
                focused: 0,
            };
            let split = SavedLayout::Split {
                axis: Axis::Horizontal,
                ratio: 0.5,
                a: Box::new(SavedLayout::Pane(team(None, a))),
                b: Box::new(SavedLayout::Pane(pane(Agent::Shell, None))),
            };
            vec![
                tab(split),
                file("/w/a.rs"),
                tab(SavedLayout::Pane(team(None, b))),
            ]
        };
        let host = Host::Ssh("box".into());
        let remote = SavedSet {
            worktree: Location {
                host: host.clone(),
                path: "/srv".into(),
            },
            active: 0,
            tabs: tabs("r1", "r2"),
        };
        let sets = [strip("/w", tabs("l1", "l2"), 0), remote];
        assert_eq!(teams(&sets, &Host::Local), ["l1", "l2"]);
        assert_eq!(teams(&sets, &host), ["r1", "r2"]);
    }

    #[test]
    fn a_pane_without_yolo_should_restore_with_it_on() {
        let pane: SavedPane = serde_json::from_str(r#"{"agent":"codex"}"#).unwrap();
        assert!(pane.yolo);
        let normal = SavedPane {
            yolo: false,
            ..pane
        };
        let json = serde_json::to_string(&normal).unwrap();
        assert!(!serde_json::from_str::<SavedPane>(&json).unwrap().yolo);
    }

    #[test]
    fn prune_should_drop_missing_worktrees_and_files() {
        let tabs = || {
            vec![
                file("/w/gone.rs"),
                SavedTab::Panes {
                    agent: Agent::Shell,
                    layout: SavedLayout::Pane(pane(Agent::Shell, None)),
                    focused: 0,
                },
                file("/w/b.rs"),
            ]
        };
        let sets = vec![
            strip("/w", tabs(), 2),
            strip("/missing", tabs(), 0),
            strip("/w2", vec![file("/w/gone.rs")], 0),
        ];
        let kept = prune(sets, |l| {
            !l.path.to_string_lossy().contains("gone") && l.path != at("/missing").path
        });
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].tabs.len(), 2);
        assert_eq!(kept[0].active, 1);
    }

    #[test]
    fn prune_should_keep_the_active_tab_when_an_earlier_file_is_gone() {
        let sets = vec![strip("/w", vec![file("/gone"), file("/a"), file("/b")], 2)];
        let kept = prune(sets, |l| l.path != at("/gone").path);
        assert_eq!(kept[0].active, 1);
        assert_eq!(kept[0].tabs[kept[0].active], file("/b"));
    }

    #[test]
    fn merge_should_keep_strips_that_were_never_shown() {
        let never_shown = strip("/b", vec![file("/b/x")], 0);
        let shown = strip("/a", vec![file("/a/x")], 0);
        let closed = strip("/c", Vec::new(), 0);
        let merged = merge(vec![shown.clone(), closed], [&never_shown].into_iter());
        assert_eq!(merged, [shown, never_shown]);
    }

    #[test]
    fn exists_should_accept_remote_hosts_a_project_still_has() {
        let remote = Location {
            host: Host::Ssh("box".into()),
            path: "/srv".into(),
        };
        let project = Project {
            name: "p".into(),
            locations: vec![remote.clone()],
            aliases: Vec::new(),
        };
        assert!(exists(&[project])(&remote));
        assert!(!exists(&[])(&remote));
    }
}
