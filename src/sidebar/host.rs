use std::collections::HashMap;
use std::io;
use std::time::{Duration, Instant};

use crate::project::Host;
use crate::worktree::{self, SshError, SshFailure};

/// How long a host's last answer stands before it is probed again.
pub(super) const INTERVAL: Duration = Duration::from_secs(45);
/// How often the sidebar looks for hosts due a probe while the window is active.
pub(super) const TICK: Duration = Duration::from_secs(5);
/// Probes running at once; the rest wait for a later tick.
pub(super) const MAX_PROBES: usize = 4;

/// What the sidebar knows of one ssh host's reachability.
#[derive(Clone, Default)]
pub(super) struct HostStatus {
    /// When ssh last ran on the host or failed to, and how.
    last: Option<(Instant, Result<(), SshError>)>,
    /// When the running probe started.
    probing: Option<Instant>,
    /// Whether the user asked for the running probe, which shows it as checking.
    asked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shown {
    Unknown,
    Checking,
    Connected,
    Failed(SshFailure),
}

impl HostStatus {
    pub(super) fn probing(&self) -> bool {
        self.probing.is_some()
    }

    /// Whether the last answer was a failure; a re-check keeps it so until the host answers.
    pub(super) fn failing(&self) -> bool {
        matches!(self.last, Some((_, Err(_))))
    }

    /// Whether the last answer is too old and no probe runs.
    pub(super) fn due(&self, now: Instant) -> bool {
        self.probing.is_none()
            && self
                .last
                .as_ref()
                .is_none_or(|(at, _)| now.saturating_duration_since(*at) >= INTERVAL)
    }

    /// Marks a probe as started; `false` when one already runs, which a click then shows.
    pub(super) fn start(&mut self, at: Instant, asked: bool) -> bool {
        self.asked |= asked;
        if self.probing.is_some() {
            return false;
        }
        self.probing = Some(at);
        true
    }

    /// What a probe found; `true` when the host answers after a failure.
    pub(super) fn finish(&mut self, result: Result<(), SshError>, at: Instant) -> bool {
        self.probing = None;
        self.asked = false;
        self.record(result, at)
    }

    /// What any other ssh run on the host found; `true` when it answers after a failure.
    pub(super) fn record(&mut self, result: Result<(), SshError>, at: Instant) -> bool {
        let back = result.is_ok() && matches!(self.last, Some((_, Err(_))));
        self.last = Some((at, result));
        back
    }

    /// A background re-check keeps the last answer on screen; only the first probe and one the
    /// user asked for show as checking.
    pub(super) fn shown(&self) -> Shown {
        if self.probing.is_some() && (self.asked || self.last.is_none()) {
            return Shown::Checking;
        }
        match &self.last {
            None => Shown::Unknown,
            Some((_, Ok(()))) => Shown::Connected,
            Some((_, Err(e))) => Shown::Failed(e.failure),
        }
    }

    /// The tooltip's title, detail and ssh's own last words; the title is also the button's label.
    pub(super) fn describe(&self, dest: &str, now: Instant) -> (String, String, Option<String>) {
        let since = |at: Instant| ago(now.saturating_duration_since(at));
        if let (Shown::Checking, Some(started)) = (self.shown(), self.probing) {
            return (
                format!("Checking · {dest}"),
                format!("Started {}", since(started)),
                None,
            );
        }
        let Some((at, result)) = &self.last else {
            return (
                format!("Not checked yet · {dest}"),
                "Checks start when the window has focus.".into(),
                None,
            );
        };
        let checked = format!("Last check {} · click to check now", since(*at));
        let Err(e) = result else {
            return (format!("Connected · {dest}"), checked, None);
        };
        let (state, detail) = match e.failure {
            SshFailure::Unreachable => ("Unreachable", checked),
            SshFailure::AuthFailed => ("Authentication failed", checked),
            SshFailure::HostKey => (
                "Host key not confirmed",
                format!("Run ssh {dest} in a terminal to confirm it."),
            ),
        };
        let words = e.message.lines().rev().find(|l| !l.trim().is_empty());
        (
            format!("{state} · {dest}"),
            detail,
            words.map(|l| l.trim().to_owned()),
        )
    }
}

/// What a host's tooltip says: its status's title, detail and ssh's last words, or only that it
/// isn't connected while no opened location has connected to it (`status` is `None`).
pub(super) fn describe(
    status: Option<&HostStatus>,
    dest: &str,
    now: Instant,
) -> (String, Option<String>, Option<String>) {
    match status {
        Some(status) => {
            let (title, detail, words) = status.describe(dest, now);
            (title, Some(detail), words)
        }
        None => (format!("Not connected · {dest}"), None, None),
    }
}

/// What a card's host icon shows: its ssh host's status, nothing for a local host.
pub(super) fn of<'a>(
    hosts: &HashMap<String, HostStatus>,
    host: &'a Host,
) -> Option<(&'a str, HostStatus)> {
    match host {
        Host::Ssh(dest) => Some((dest, hosts.get(dest).cloned().unwrap_or_default())),
        Host::Local => None,
    }
}

/// What a listing says about its ssh host: nothing when ssh ran and git failed.
pub(super) fn evidence<T>(listing: &io::Result<T>) -> Option<Result<(), SshError>> {
    match listing {
        Ok(_) => Some(Ok(())),
        Err(e) => worktree::ssh_error(e).cloned().map(Err),
    }
}

fn ago(elapsed: Duration) -> String {
    match elapsed.as_secs() {
        s if s < 60 => format!("{s} s ago"),
        s if s < 3600 => format!("{} min ago", s / 60),
        s => format!("{} h ago", s / 3600),
    }
}
