use std::collections::HashMap;

use super::host::HostStatus;
use crate::agent::Agent;
use crate::project::{Host, Location, Selection, Worktree};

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
pub(super) fn location_status<'a>(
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
pub(super) fn first_selection(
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

/// What to select when `location` has been listed and nothing is selected yet, given the
/// selection saved at the last run: the saved worktree once its location lists it, or while
/// its SSH host can't be reached; else as `first_selection`.
pub(super) fn start_selection(
    saved: Option<&Selection>,
    location: &Location,
    listed: &Result<Vec<Worktree>, String>,
) -> Option<Location> {
    let kept = saved.filter(|saved| {
        saved.location == *location
            && match listed {
                Ok(list) => {
                    saved.worktree == *location
                        || list.iter().any(|w| w.path == saved.worktree.path)
                }
                Err(_) => location.host != Host::Local,
            }
    });
    kept.map_or_else(
        || first_selection(location, listed),
        |saved| Some(saved.worktree.clone()),
    )
}

/// "1 tab", "3 tabs".
pub(super) fn tabs_phrase(n: usize) -> String {
    if n == 1 {
        "1 tab".into()
    } else {
        format!("{n} tabs")
    }
}

pub(super) enum Load {
    Loading,
    Loaded(Vec<Worktree>),
    /// `ssh` when ssh itself failed: the host, not the folder.
    Failed {
        error: String,
        ssh: bool,
    },
}

pub(super) struct LocationState {
    pub(super) location: Location,
    pub(super) worktrees: Load,
    /// The last listing that succeeded: a failed reload must not hide worktrees with tabs.
    pub(super) known: Vec<Worktree>,
    /// `user@hostname` the ssh destination resolves to, once known.
    pub(super) target: Option<String>,
}

impl LocationState {
    pub(super) fn new(location: Location) -> Self {
        Self {
            location,
            worktrees: Load::Loading,
            known: Vec::new(),
            target: None,
        }
    }

    /// Whether `key` is this location or one of its listed worktrees.
    pub(super) fn owns(&self, key: &Location) -> bool {
        key.host == self.location.host
            && (key.path == self.location.path || self.known.iter().any(|w| w.path == key.path))
    }

    /// The worktree rows to show; a failed reload keeps the last listing's.
    pub(super) fn rows(&self) -> &[Worktree] {
        match &self.worktrees {
            Load::Loading => &[],
            Load::Loaded(list) => list,
            Load::Failed { .. } => &self.known,
        }
    }

    /// Whether the location row is itself a worktree to select: when no worktree row is the
    /// location and there are no rows, or while it is selected or has tabs.
    pub(super) fn selectable(&self, selected: bool, tabs: usize) -> bool {
        let rows = self.rows();
        match &self.worktrees {
            Load::Loading => selected || tabs > 0,
            _ => {
                !rows.iter().any(|w| w.path == self.location.path)
                    && (rows.is_empty() || selected || tabs > 0)
            }
        }
    }
}

pub(super) struct ProjectState {
    pub(super) name: String,
    pub(super) expanded: bool,
    pub(super) locations: Vec<LocationState>,
    pub(super) aliases: Vec<(Location, String)>,
}

impl ProjectState {
    /// The project's distinct ssh destinations, in location order.
    pub(super) fn ssh_hosts(&self) -> Vec<&str> {
        let mut hosts = Vec::new();
        for state in &self.locations {
            if let Host::Ssh(dest) = &state.location.host
                && !hosts.contains(&dest.as_str())
            {
                hosts.push(dest.as_str());
            }
        }
        hosts
    }

    /// The hosts its card shows: none while expanded, where the folder cards show them, else
    /// those whose last answer failed, so a drop isn't missed.
    pub(super) fn shown_hosts(&self, hosts: &HashMap<String, HostStatus>) -> Vec<&str> {
        if self.expanded {
            return Vec::new();
        }
        let mut shown = self.ssh_hosts();
        shown.retain(|dest| hosts.get(*dest).is_some_and(HostStatus::failing));
        shown
    }

    /// What ssh resolves `dest` to, from the first location on it that knows.
    pub(super) fn target(&self, dest: &str) -> Option<String> {
        self.locations
            .iter()
            .filter(|s| matches!(&s.location.host, Host::Ssh(d) if d == dest))
            .find_map(|s| s.target.clone())
    }

    /// Stable across renames, unlike the name: a project always has a first location.
    pub(super) fn key(&self) -> String {
        let first = &self.locations[0].location;
        format!("{}:{}", host_key(&first.host), first.path.display())
    }
}

pub(super) fn host_key(host: &Host) -> String {
    match host {
        Host::Local => "local".into(),
        Host::Ssh(h) => format!("ssh:{h}"),
    }
}
