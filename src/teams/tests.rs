use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::{App, AppContext as _, Entity, WindowOptions, WindowingRequest};

// Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
use super::{
    Status, TeamEvent, TeamsView, UNREAPED_GRACE, end, end_if_lead_exited, note_unreaped,
    pane_exit, prefix, stale, sweep,
};
use crate::path_drop::path_text;
use crate::project::Host;
use crate::terminal::TerminalEvent;
use crate::tmux::{ControlClient, PaneId, PaneInfo};

#[test]
fn status_should_say_exited_only_for_a_clean_exit() {
    assert_eq!(Status::of(None, false, false), Status::Running);
    assert_eq!(Status::of(None, true, false), Status::NeedsInput);
    assert_eq!(Status::of(Some(Some(0)), true, false), Status::Exited);
    assert_eq!(Status::of(Some(Some(3)), false, false), Status::Failed);
    assert_eq!(
        Status::of(Some(None), true, false),
        Status::Failed,
        "a signal"
    );
}

fn pane(dead: bool, exit: Option<Option<i32>>) -> PaneInfo {
    PaneInfo {
        id: 0,
        name: String::new(),
        asks: false,
        dead,
        exit,
        size: (80, 24),
    }
}

#[test]
fn pane_exit_should_count_a_lead_dead_with_no_status_as_clean_after_the_grace() {
    let unreaped = pane(true, None);
    let after = |t| pane_exit(Some(&unreaped), t);
    assert_eq!(
        [None, Some(Duration::ZERO), Some(UNREAPED_GRACE)].map(after),
        [None, None, Some(Some(0))]
    );
}

#[test]
fn note_unreaped_should_keep_when_a_pane_was_first_listed_unreaped() {
    let (mut unreaped, start) = (HashMap::new(), Instant::now());
    let listing = [pane(true, None)];
    let second = Duration::from_secs(1);
    assert!(note_unreaped(&mut unreaped, &listing, start));
    assert!(!note_unreaped(&mut unreaped, &listing, start + second));
    assert!(!note_unreaped(&mut unreaped, &listing, start + 2 * second));
    assert_eq!(unreaped[&0], start);
}

#[test]
fn pane_exit_should_take_a_status_that_comes_late_over_the_grace() {
    let failed = pane(true, Some(Some(3)));
    assert_eq!(
        pane_exit(Some(&failed), Some(UNREAPED_GRACE)),
        Some(Some(3))
    );
}

#[test]
fn pane_exit_should_end_a_lead_tmux_no_longer_lists_and_not_a_running_one() {
    assert_eq!(pane_exit(None, None), Some(None));
    assert_eq!(pane_exit(Some(&pane(false, None)), None), None);
}

#[test]
fn status_should_hide_a_bell_only_while_the_pane_is_focused() {
    assert_eq!(Status::of(None, true, true), Status::Running);
    assert_eq!(Status::of(None, false, true), Status::Running);
    assert_eq!(Status::of(Some(Some(3)), true, true), Status::Failed);
}

fn tmux(server: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new("tmux")
        .args(["-L", server, "-f", "/dev/null"])
        .args(args)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .output()
}

/// Whether tmux, asked now, lists a dead pane with no exit status: it hasn't reaped the
/// process, so Quay can't have the code either.
fn has_unreaped_pane(server: &str) -> bool {
    let list = tmux(
        server,
        &["list-panes", "-a", "-F", "#{pane_dead} #{pane_dead_status}"],
    );
    list.is_ok_and(|out| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| l == "1 ")
    })
}

fn tmux_lost_boom(server: &str, pane: PaneId) -> bool {
    let held = tmux(
        server,
        &["capture-pane", "-p", "-S", "-", "-t", &format!("%{pane}")],
    );
    held.is_ok_and(|out| {
        out.status.success() && !String::from_utf8_lossy(&out.stdout).contains("boom")
    })
}

struct Server {
    name: String,
    socket: Option<String>,
    pid: Option<String>,
}

impl Server {
    /// `None` without tmux.
    fn new(name: &str) -> Option<Server> {
        // A name of its own each time: a server still shutting down would unlink the socket
        // of a successor with the same name.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut server = Server {
            name: format!("quay-test-{}-{n}-{name}", std::process::id()),
            socket: None,
            pid: None,
        };
        server.run(&["-V"]).ok()?;
        // A detached session keeps the server up and tells us its socket.
        let _ = server.run(&["new-session", "-d", "-s", "keep"]);
        let show = |format: &str| {
            let out = server.run(&["display", "-p", format]).ok()?;
            Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        let (socket, pid) = (show("#{socket_path}"), show("#{pid}"));
        (server.socket, server.pid) = (socket, pid);
        Some(server)
    }

    fn run(&self, args: &[&str]) -> std::io::Result<std::process::Output> {
        tmux(&self.name, args)
    }

    /// `script` may drive the session with `tmux` itself ($TMUX is this server).
    fn client(&self, script: &str) -> Command {
        let mut command = Command::new("tmux");
        command.args(["-L", &self.name, "-f", "/dev/null", "-C", "new-session"]);
        command.args(["-s", "t", "--", "sh", "-c", script]);
        command
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.run(&["kill-server"]);
        // Even a server kill-server couldn't reach must not outlive the test.
        if let Some(pid) = self.pid.as_deref().filter(|p| !p.is_empty()) {
            let _ = Command::new("kill").arg(pid).status();
        }
        if let Some(path) = self.socket.as_deref().filter(|p| !p.is_empty()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Whether no window of session `t` holds two panes.
fn one_per_window(server: &str) -> bool {
    let out = tmux(
        server,
        &["list-panes", "-s", "-t", "t", "-F", "#{window_id}"],
    );
    let Ok(out) = out else {
        return false;
    };
    let mut windows: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect();
    let n = windows.len();
    windows.sort();
    windows.dedup();
    n > 0 && windows.len() == n
}

/// What a team emitted: a teammate's events, and the lead's exit.
#[derive(Clone, Debug, PartialEq)]
enum Seen {
    Mate(TeamEvent),
    Lead(Option<i32>),
}

fn joined(seen: &[Seen]) -> Vec<PaneId> {
    seen.iter()
        .filter_map(|s| match s {
            Seen::Mate(TeamEvent::Joined(id)) => Some(*id),
            _ => None,
        })
        .collect()
}

/// Runs a team on `command` in a headless app, giving `step` what it emitted so far every
/// 50 ms until `step` says it's done or 20 s pass; then what it emitted.
fn watch(
    command: Command,
    step: impl FnMut(&Entity<TeamsView>, &[Seen], &mut App) -> bool + 'static,
) -> Vec<Seen> {
    watch_adopting(command, Vec::new(), step)
}

/// [`watch`], with the team taking back `adopt` first, as a restored tab does.
fn watch_adopting(
    command: Command,
    adopt: Vec<PaneId>,
    mut step: impl FnMut(&Entity<TeamsView>, &[Seen], &mut App) -> bool + 'static,
) -> Vec<Seen> {
    let seen: Rc<RefCell<Vec<Seen>>> = Rc::default();
    let log = Rc::clone(&seen);
    gpui_kit::application()
        .with_windowing(WindowingRequest::Headless)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (_, team) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut team = TeamsView::new(command, window, cx);
                    for id in adopt {
                        team.adopt(id, cx);
                    }
                    team
                })
            })
            .expect("headless window");
            let (mates, lead) = (Rc::clone(&log), Rc::clone(&log));
            cx.subscribe(&team, move |_, event: &TeamEvent, _| {
                mates.borrow_mut().push(Seen::Mate(event.clone()));
            })
            .detach();
            cx.subscribe(&team, move |_, TerminalEvent::Exited(code), _| {
                lead.borrow_mut().push(Seen::Lead(*code));
            })
            .detach();
            cx.spawn(async move |cx| {
                for _ in 0..400 {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    let seen = log.borrow().clone();
                    if cx.update(|cx| step(&team, &seen, cx)) {
                        break;
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    seen.take()
}

/// tmux missing behind a shell, or over ssh, starts fine and only says why on stderr.
#[test]
fn a_team_that_never_started_shows_what_its_tmux_said() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let mut command = Command::new("sh");
    command.args(["-c", "echo 'sh: 1: exec: tmux: not found' >&2; exit 127"]);
    let error: Rc<RefCell<Option<String>>> = Rc::default();
    let shown = Rc::clone(&error);
    let seen = watch(command, move |team, seen, cx| {
        *shown.borrow_mut() = team.read(cx).error.clone();
        seen.contains(&Seen::Lead(None))
    });
    assert_eq!(seen, [Seen::Lead(None)]);
    assert_eq!(
        error.borrow().as_deref(),
        Some("sh: 1: exec: tmux: not found")
    );
}

#[test]
fn team_breaks_each_teammate_out_to_a_window_of_its_own() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("windows") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    // As Claude Code splits the lead, then a teammate still in the lead's window.
    let command = server.client(
        "sleep 1; p=$(tmux split-window -d -h -l 70% -P -F '#{pane_id}' 'exec sleep 30'); \
         tmux split-window -d -v -t $p 'exec sleep 30'; exec sleep 30",
    );
    let name = server.name.clone();
    let seen = watch(command, move |_, seen, _| {
        joined(seen).len() == 2 && one_per_window(&name)
    });
    assert_eq!(joined(&seen).len(), 2, "{seen:?}");
    assert_eq!(seen.len(), 2, "nothing left or exited: {seen:?}");
    assert!(one_per_window(&server.name));
}

#[test]
fn team_tells_a_teammates_bell_and_how_it_exited() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("status") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    // The clean exit sets `remain-on-exit failed` first, as Claude Code does.
    let command = server.client(
        "sleep 1; tmux split-window -d 'printf \"\\a\"; exec sleep 30'; \
         tmux split-window -d 'tmux set-option -p remain-on-exit failed; sleep 3; exit 0'; \
         tmux split-window -d 'sleep 1; exit 3'; exec sleep 30",
    );
    let rang: Rc<Cell<bool>> = Rc::default();
    let rang_in = Rc::clone(&rang);
    let seen = watch(command, move |team, seen, cx| {
        let views = joined(seen)
            .into_iter()
            .filter_map(|id| team.read(cx).view(id));
        rang_in.set(rang_in.get() || views.into_iter().any(|v| v.read(cx).needs_input()));
        let exits = seen
            .iter()
            .filter(|s| matches!(s, Seen::Mate(TeamEvent::Exited(..))));
        rang_in.get() && exits.count() == 2
    });
    let mut exits: Vec<Option<i32>> = seen
        .iter()
        .filter_map(|s| match s {
            Seen::Mate(TeamEvent::Exited(_, code)) => Some(*code),
            _ => None,
        })
        .collect();
    exits.sort_unstable();
    if exits == [Some(0), Some(0)] && has_unreaped_pane(&server.name) {
        eprintln!("tmux hasn't reaped the failed teammate, so it counts as clean");
    } else {
        assert_eq!(exits, [Some(0), Some(3)], "{seen:?}");
    }
    assert!(rang.get(), "a teammate's bell reached its terminal");
    assert!(
        !seen
            .iter()
            .any(|s| matches!(s, Seen::Mate(TeamEvent::Left(_)))),
        "{seen:?}"
    );
}

/// A program redraws for its new size before Quay hears of it, into the old grid: a teammate
/// whose window grows taller with no history to pull down must still show what tmux shows.
#[test]
fn a_teammate_grown_taller_shows_what_tmux_shows() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("taller") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let script = std::env::temp_dir().join(format!("{}.sh", server.name));
    std::fs::write(
        &script,
        "trap 'printf \"\\033[30;1Hbottom\"' WINCH; echo top\n\
         while :; do sleep 1 & wait; done\n",
    )
    .unwrap();
    let command = server.client(&format!(
        "sleep 1; tmux split-window -d 'sh {}'; exec sleep 30",
        script.display()
    ));
    let screens: Rc<RefCell<(String, String)>> = Rc::default();
    let screens_in = Rc::clone(&screens);
    let name = server.name.clone();
    let mut since = None;
    let mut ticks = 0;
    watch(command, move |team, seen, cx| {
        ticks += 1;
        let Some(&id) = joined(seen).first() else {
            return false;
        };
        // Sized as the workspace does, while the teammate waits.
        let since = *since.get_or_insert(ticks);
        if ticks == since + 20 {
            let _ = tmux(
                &name,
                &["resize-window", "-t", &format!("%{id}"), "-y", "30"],
            );
        }
        let text = (team.read(cx).view(id)).map_or_default(|v| v.read(cx).text());
        if text.lines().count() != 30 || ticks <= since + 40 {
            return false;
        }
        let tmux = tmux(&name, &["capture-pane", "-p", "-t", &format!("%{id}")]).unwrap();
        let trim = |s: &str| s.lines().map(str::trim_end).collect::<Vec<_>>().join("\n");
        let tmux = String::from_utf8_lossy(&tmux.stdout);
        *screens_in.borrow_mut() = (trim(&text), trim(&tmux));
        true
    });
    let _ = std::fs::remove_file(&script);
    let (shown, tmux) = screens.take();
    assert!(tmux.ends_with("bottom"), "{tmux}");
    assert_eq!(shown.trim_end(), tmux.trim_end());
}

/// Claude Code kills a teammate's pane right after the teammate exits on its own, mostly before
/// tmux lists it dead.
#[test]
fn a_teammate_killed_right_after_its_clean_exit_tells_the_exit() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("recorded") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server.client(
        "sleep 1; p=$(tmux split-window -d -P -F '#{pane_id}' \
           'tmux set-option -p remain-on-exit on; sleep 1; exit 0'); \
         until tmux show-options -gv @quay_exits 2>/dev/null | grep -q \"$p=\"; do sleep 0.01; done; \
         tmux kill-pane -t $p; exec sleep 30",
    );
    let mut since = None;
    let mut ticks = 0;
    let seen = watch(command, move |_, seen, _| {
        ticks += 1;
        let ended = seen
            .iter()
            .any(|s| matches!(s, Seen::Mate(TeamEvent::Exited(..) | TeamEvent::Left(_))));
        // Then long enough for a stray `Left` to show.
        ended && ticks > *since.get_or_insert(ticks) + 30
    });
    let mates: Vec<&Seen> = seen.iter().filter(|s| matches!(s, Seen::Mate(_))).collect();
    let id = joined(&seen)[0];
    assert_eq!(
        mates,
        [
            &Seen::Mate(TeamEvent::Joined(id)),
            &Seen::Mate(TeamEvent::Exited(id, Some(0)))
        ]
    );
}

#[test]
fn a_teammate_killed_leaves_and_a_crashed_lead_leaves_the_rest_running() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("left") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server.client(
        "sleep 1; tmux split-window -d 'exec sleep 30'; \
         p=$(tmux split-window -d -P -F '#{pane_id}' 'exec sleep 30'); \
         sleep 1; tmux kill-pane -t $p; sleep 1; kill -9 $$",
    );
    let seen = watch(command, |_, seen, _| {
        seen.iter().any(|s| matches!(s, Seen::Lead(_)))
    });
    let mates = joined(&seen);
    assert_eq!(mates.len(), 2, "{seen:?}");
    // Which joined first depends on which tmux broke out first.
    let left: Vec<PaneId> = (seen.iter())
        .filter_map(|s| match s {
            Seen::Mate(TeamEvent::Left(id)) => Some(*id),
            _ => None,
        })
        .collect();
    assert!(left.len() == 1 && mates.contains(&left[0]), "{seen:?}");
    assert_eq!(seen.last(), Some(&Seen::Lead(None)), "a signal: {seen:?}");
}

/// A restored tab takes its teammates back from the session that outlived Quay; one gone since
/// leaves, and one started meanwhile joins.
/// A tmux server started again numbers its panes afresh, so a restored teammate's id can be the
/// new lead's.
#[test]
fn a_restored_teammate_with_the_new_leads_id_leaves() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("renumbered") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    // The server's own session holds %0, so the team's lead is %1.
    let command = server.client("echo lead-marker; exec sleep 30");
    let state: Rc<Cell<(Option<PaneId>, bool)>> = Rc::default();
    let shown: Rc<RefCell<String>> = Rc::default();
    let shown_in = Rc::clone(&shown);
    let state_in = Rc::clone(&state);
    let mut since = None;
    let mut ticks = 0;
    let seen = watch_adopting(command, vec![1], move |team, _, cx| {
        ticks += 1;
        let team = team.read(cx);
        let lead = team.lead.as_ref().map(|(id, _)| *id);
        let twice = team.mates.iter().any(|(id, _)| Some(*id) == lead);
        state_in.set((lead, twice));
        if let Some((_, view)) = &team.lead {
            *shown_in.borrow_mut() = view.read(cx).text();
        }
        lead.is_some() && ticks > *since.get_or_insert(ticks) + 20
    });
    assert_eq!(state.get(), (Some(1), false));
    assert_eq!(seen, [Seen::Mate(TeamEvent::Left(1))]);
    assert!(
        shown.borrow().contains("lead-marker"),
        "{:?}",
        shown.borrow()
    );
}

#[test]
fn a_team_attached_again_keeps_the_teammates_tmux_still_lists() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("again") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let _ = server.run(&["new-session", "-d", "-s", "t", "exec sleep 30"]);
    let split = |script| {
        let out = server.run(&[
            "split-window",
            "-d",
            "-t",
            "t",
            "-P",
            "-F",
            "#{pane_id}",
            script,
        ]);
        let out = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
        out.ok()
            .and_then(|id| id.strip_prefix('%')?.parse::<PaneId>().ok())
    };
    let (Some(kept), Some(new)) = (split("echo kept; exec sleep 30"), split("exec sleep 30"))
    else {
        panic!("no teammates to attach to");
    };
    let gone = new + 100;
    let mut command = Command::new("tmux");
    command.args([
        "-L",
        &server.name,
        "-f",
        "/dev/null",
        "-C",
        "new-session",
        "-A",
        "-s",
        "t",
    ]);
    let shown: Rc<RefCell<String>> = Rc::default();
    let shown_in = Rc::clone(&shown);
    let seen = watch_adopting(command, vec![kept, gone], move |team, seen, cx| {
        let text = team.read(cx).view(kept).map(|v| v.read(cx).text());
        *shown_in.borrow_mut() = text.unwrap_or_default();
        seen.len() == 2 && shown_in.borrow().contains("kept")
    });
    let mut seen = seen;
    seen.sort_by_key(|s| format!("{s:?}"));
    assert_eq!(
        seen,
        [
            Seen::Mate(TeamEvent::Joined(new)),
            Seen::Mate(TeamEvent::Left(gone))
        ]
    );
    assert!(shown.borrow().contains("kept"), "{:?}", shown.borrow());
}

/// A path dropped on a team's pane is pasted into its lead, as on any terminal (#204).
#[test]
fn text_pasted_into_the_lead_reaches_the_lead_only() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("drop") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server.client("sleep 1; tmux split-window -d 'exec cat'; exec cat");
    let screens: Rc<RefCell<Option<(String, String)>>> = Rc::default();
    let shown = Rc::clone(&screens);
    let mut pasted = false;
    watch(command, move |team, seen, cx| {
        let (Some(lead), Some(&mate)) = (team.read(cx).lead(), joined(seen).first()) else {
            return false;
        };
        let Some(mate) = team.read(cx).view(mate) else {
            return false;
        };
        if !std::mem::replace(&mut pasted, true) {
            let text = path_text([Path::new("/w/src/a.rs")], Path::new("/w"));
            lead.update(cx, |lead, cx| lead.paste_text(&text, cx));
        }
        let lead = lead.read(cx).text();
        let done = lead.contains("src/a.rs");
        *shown.borrow_mut() = Some((lead, mate.read(cx).text()));
        done
    });
    let (lead, mate) = screens.take().expect("team started");
    assert!(lead.contains("src/a.rs "), "{lead:?}");
    assert!(!mate.contains("src/a.rs"), "{mate:?}");
}

fn assert_dead_teammate_keeps_its_output(script: &str, resize: bool) {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("dead") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server.client(&format!(
        "sleep 1; tmux split-window '{script}'; exec sleep 30"
    ));
    let shown: Rc<RefCell<Option<(PaneId, String)>>> = Rc::default();
    let shown_in = Rc::clone(&shown);
    let unreaped: Rc<Cell<bool>> = Rc::default();
    let unreaped_in = Rc::clone(&unreaped);
    let name = server.name.clone();
    let (mut ticks, mut since) = (0, None);
    watch(command, move |team, seen, cx| {
        ticks += 1;
        let dead = seen.iter().find_map(|s| match s {
            Seen::Mate(TeamEvent::Exited(id, _)) => Some(*id),
            _ => None,
        });
        let Some(dead) = dead else {
            if ticks == 300 {
                unreaped_in.set(has_unreaped_pane(&name));
            }
            return ticks == 300;
        };
        let text = team.read(cx).view(dead).map(|v| v.read(cx).text());
        *shown_in.borrow_mut() = text.map(|t| (dead, t));
        let boom = shown_in
            .borrow()
            .as_ref()
            .is_some_and(|(_, t)| t.contains("boom"));
        // Once it shows, let any late output or repaint arrive.
        let since = *since.get_or_insert(ticks);
        // As a sibling closing does.
        if resize && ticks == since + 5 {
            let _ = tmux(
                &name,
                &["resize-window", "-t", &format!("%{dead}"), "-y", "30"],
            );
        }
        (boom && ticks > since + 40) || ticks > since + 200
    });
    let Some((id, text)) = shown.take() else {
        assert!(unreaped.get(), "teammate never died");
        eprintln!("tmux hasn't reaped the dead teammate; not checking its output");
        return;
    };
    if !text.contains("boom") && tmux_lost_boom(&server.name, id) {
        eprintln!("tmux itself lost the output; not checking for it");
    } else {
        assert_eq!(text.matches("boom").count(), 1, "{text:?}");
    }
    assert!(!text.contains("Pane is dead"), "{text:?}");
}

#[test]
fn dead_teammate_keeps_what_it_printed_after_a_pause() {
    assert_dead_teammate_keeps_its_output("echo boom; sleep 0.3; exit 3", false);
}

#[test]
fn dead_teammate_keeps_what_it_printed_when_it_exits_at_once() {
    assert_dead_teammate_keeps_its_output("echo boom; exit 3", false);
}

#[test]
fn dead_teammate_keeps_what_it_printed_once_resized() {
    assert_dead_teammate_keeps_its_output("echo boom; sleep 0.3; exit 3", true);
}

/// A bell the lead rings long after everything settled still reaches the team's observers, as
/// the workspace is one: nothing else notifies then.
#[test]
fn team_notifies_its_observers_when_its_lead_rings_late() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("late") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server.client("sleep 2; printf '\\a'; exec sleep 30");
    let told: Rc<Cell<bool>> = Rc::default();
    let told_in = Rc::clone(&told);
    gpui_kit::application()
        .with_windowing(WindowingRequest::Headless)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (_, team) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| TeamsView::new(command, window, cx))
            })
            .expect("headless window");
            let seen = Rc::clone(&told_in);
            cx.observe(&team, move |team, cx| {
                let lead = team.read(cx).lead();
                seen.set(seen.get() || lead.is_some_and(|l| l.read(cx).needs_input()));
            })
            .detach();
            cx.spawn(async move |cx| {
                for _ in 0..160 {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    if told_in.get() {
                        break;
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    assert!(told.get());
}

#[test]
fn team_whose_panes_all_exited_reports_the_leads_exit_code() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("exit") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server.client("sleep 1; exit 3");
    type Exit = (Option<i32>, usize, bool);
    let seen: Rc<Cell<Option<Exit>>> = Rc::default();
    let log = Rc::clone(&seen);
    let name = server.name.clone();
    gpui_kit::application()
        .with_windowing(WindowingRequest::Headless)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (_, team) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| TeamsView::new(command, window, cx))
            })
            .expect("headless window");
            cx.subscribe(&team, move |team, TerminalEvent::Exited(code), cx| {
                let unreaped = has_unreaped_pane(&name);
                log.set(Some((*code, team.read(cx).live_mates(), unreaped)));
                cx.quit();
            })
            .detach();
            // Generous: the test quits as soon as the exit arrives, and a loaded machine
            // can take several seconds to notice the dead pane.
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(15))
                    .await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    let (code, live, unreaped) = seen.get().expect("the team exited");
    let code_seen = if unreaped {
        eprintln!("tmux hasn't reaped the dead lead; it left cleanly after the grace");
        Some(0)
    } else {
        Some(3)
    };
    assert_eq!((code, live), (code_seen, 0));
}

/// Runs a team whose first client ends at once, as on a tmux server that dies under it, with
/// `respawn` as its one retry; the exits it reported and the panes it shows.
fn respawned(respawn: Command) -> (Vec<Option<i32>>, usize) {
    let seen: Rc<RefCell<(Vec<Option<i32>>, usize)>> = Rc::default();
    let log = Rc::clone(&seen);
    gpui_kit::application()
        .with_windowing(WindowingRequest::Headless)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (_, team) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| TeamsView::new(Command::new("true"), window, cx).with_respawn(respawn))
            })
            .expect("headless window");
            let exits = Rc::clone(&log);
            cx.subscribe(&team, move |_, TerminalEvent::Exited(code), _| {
                exits.borrow_mut().0.push(*code);
            })
            .detach();
            cx.spawn(async move |cx| {
                for _ in 0..100 {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    let panes = cx.update(|cx| usize::from(team.read(cx).lead().is_some()));
                    log.borrow_mut().1 = panes;
                    if panes > 0 {
                        break;
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    seen.take()
}

#[test]
fn team_whose_client_ends_at_once_starts_again() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("respawn") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    assert_eq!(respawned(server.client("exec sleep 30")), (Vec::new(), 1));
}

#[test]
fn team_starts_again_only_once() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    assert_eq!(respawned(Command::new("true")), (vec![None], 0));
}

#[test]
fn stale_should_pick_our_unshown_sessions_that_no_tab_keeps_or_whose_lead_died() {
    let listed = "0 0 quay-k-closed\n\
                  0 0 quay-k-saved\n0 0 quay-k-saved\n\
                  0 1 quay-k-dead\n0 0 quay-k-dead\n\
                  0 0 quay-k-mate\n0 1 quay-k-mate\n\
                  1 0 quay-k-shown\n\
                  0 0 quay-other-closed\n\
                  0 0 my session";
    let keep = ["quay-k-saved", "quay-k-dead", "quay-k-mate"].map(String::from);
    assert_eq!(
        stale(listed, "quay-k-", &keep),
        ["quay-k-closed", "quay-k-dead"]
    );
}

#[test]
fn sweep_should_end_only_the_sessions_no_tab_will_attach_to() {
    let Some(server) = Server::new("sweep") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let ours = |name: &str| format!("{}{name}", prefix());
    let _ = server.run(&["set-option", "-gw", "remain-on-exit", "on"]);
    for (name, program) in [
        (ours("closed"), "exec sleep 30"),
        (ours("saved"), "exec sleep 30"),
        (ours("dead"), "exit 3"),
        ("other".into(), "exec sleep 30"),
    ] {
        let _ = server.run(&["new-session", "-d", "-s", &name, program]);
    }
    let mut shown = Command::new("tmux");
    shown
        .args([
            "-L",
            &server.name,
            "-f",
            "/dev/null",
            "-C",
            "new-session",
            "-A",
        ])
        .args(["-s", &ours("shown"), "--", "sleep", "30"]);
    let shown = ControlClient::spawn(shown).expect("control client");
    let sessions = || {
        let out = server.run(&["list-sessions", "-F", "#{session_name}"]);
        let mut names: Vec<String> = out.map_or_else(
            |_| Vec::new(),
            |o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(String::from)
                    .collect()
            },
        );
        names.sort();
        names
    };
    let dead = ours("dead");
    let lead_died = || {
        let lead = server.run(&[
            "list-panes",
            "-t",
            &format!("={dead}"),
            "-F",
            "#{pane_dead}",
        ]);
        lead.is_ok_and(|o| o.stdout.starts_with(b"1"))
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sessions().contains(&ours("shown")) || !lead_died() {
        assert!(std::time::Instant::now() < deadline, "{:?}", sessions());
        std::thread::sleep(Duration::from_millis(10));
    }

    sweep(&Host::Local, &server.name, &[ours("saved"), ours("dead")]);
    let mut kept = vec!["keep".into(), "other".into(), ours("saved"), ours("shown")];
    kept.sort();
    assert_eq!(sessions(), kept);

    for name in [ours("saved"), ours("shown")] {
        end(&Host::Local, &server.name, &name).join().unwrap();
    }
    assert_eq!(sessions(), ["keep", "other"]);
    drop(shown);
}

#[test]
fn a_client_should_start_a_team_whose_lead_exited_again_and_attach_to_a_live_one() {
    let Some(server) = Server::new("revive") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let _ = server.run(&["set-option", "-gw", "remain-on-exit", "on"]);
    for (name, program) in [("dead", "exit 3"), ("live", "exec sleep 30")] {
        let _ = server.run(&["new-session", "-d", "-s", name, program]);
    }
    let lead = |name: &str| {
        let target = format!("={name}");
        let format = "#{session_attached} #{pane_id} #{pane_dead}";
        let out = server.run(&["list-panes", "-s", "-t", &target, "-F", format]);
        let out = out.map_or_else(
            |_| String::new(),
            |o| String::from_utf8_lossy(&o.stdout).into(),
        );
        out.lines().next().unwrap_or_default().to_owned()
    };
    let wait = |done: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(
                std::time::Instant::now() < deadline,
                "{} / {}",
                lead("dead"),
                lead("live")
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait(&|| lead("dead").ends_with(" 1"));
    let live = lead("live");

    let attach = |name: &str| {
        let mut command = Command::new("sh");
        let revive = format!("{}; exec \"$@\"", end_if_lead_exited(&server.name, name));
        command.args([
            "-c",
            &revive,
            "sh",
            "tmux",
            "-L",
            &server.name,
            "-f",
            "/dev/null",
        ]);
        command.args(["-C", "new-session", "-A", "-s", name, "--", "sleep", "30"]);
        ControlClient::spawn(command).expect("control client")
    };
    let clients = [attach("dead"), attach("live")];
    wait(&|| lead("dead").starts_with("1 ") && lead("dead").ends_with(" 0"));
    wait(&|| lead("live").starts_with("1 "));
    assert_eq!(lead("live")[1..], live[1..]);
    drop(clients);
}
