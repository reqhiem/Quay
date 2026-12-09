use std::cell::{Cell, RefCell};
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpui_kit::{AppContext as _, Focusable as _, WindowOptions, WindowingRequest};

// Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
use gpui_kit::{px, size};

use super::{
    Metrics, Status, TeamsView, UNREAPED_GRACE, end, end_if_lead_exited, plan, prefix, stale,
    sweep, team_exit,
};
use crate::project::{Host, Location};
use crate::terminal::TerminalEvent;
use crate::tmux::{ControlClient, Layout, PaneId, PaneInfo, Rect};

/// Whether every container's children tile it as tmux needs: side by side (or stacked) with
/// 1-cell borders, each as tall (or wide) as the container.
fn adds_up(layout: &Layout) -> bool {
    let (rect, children, row) = match layout {
        Layout::Pane(..) => return true,
        Layout::Row(rect, children) => (rect, children, true),
        Layout::Column(rect, children) => (rect, children, false),
    };
    let (mut at, end) = match row {
        true => (rect.x, rect.x + rect.width + 1),
        false => (rect.y, rect.y + rect.height + 1),
    };
    let tiled = children.iter().all(|child| {
        let c = child.rect();
        let (start, len, across) = match row {
            true => (c.x, c.width, (c.y, c.height) == (rect.y, rect.height)),
            false => (c.y, c.height, (c.x, c.width) == (rect.x, rect.width)),
        };
        let ok = start == at && across && adds_up(child);
        at += len + 1;
        ok
    });
    tiled && at == end
}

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
    }
}

#[test]
fn team_exit_should_count_a_lead_dead_with_no_status_as_clean_after_the_grace() {
    let unreaped = [pane(true, None)];
    let after = |t| team_exit(&unreaped, t);
    assert_eq!(
        [None, Some(Duration::ZERO), Some(UNREAPED_GRACE)].map(after),
        [None, None, Some(Some(0))]
    );
}

#[test]
fn team_exit_should_take_a_status_that_comes_late_over_the_grace() {
    let failed = [pane(true, Some(Some(3)))];
    assert_eq!(team_exit(&failed, Some(UNREAPED_GRACE)), Some(Some(3)));
}

#[test]
fn team_exit_should_wait_for_a_teammate_dead_with_no_status() {
    let team = [pane(true, Some(Some(0))), pane(true, None)];
    assert_eq!(team_exit(&team, Some(UNREAPED_GRACE)), None);
}

#[test]
fn status_should_hide_a_bell_only_while_the_pane_is_focused() {
    assert_eq!(Status::of(None, true, true), Status::Running);
    assert_eq!(Status::of(None, false, true), Status::Running);
    assert_eq!(Status::of(Some(Some(3)), true, true), Status::Failed);
}

#[test]
fn plan_should_fit_every_pane_in_its_rectangle_with_a_layout_tmux_takes() {
    let metrics = Metrics {
        size: size(px(1400.), px(900.)),
        cell: size(px(7.3), px(17.)),
        chrome: size(px(16.), px(42.)),
    };
    for n in 1..=7 {
        let order: Vec<PaneId> = (10..10 + n).collect();
        let (rects, layout) = plan(&order, metrics);
        let layout = layout.expect("fits");
        assert_eq!(Layout::parse(&layout.to_tmux()).as_ref(), Some(&layout));
        assert!(adds_up(&layout), "{n} panes: {}", layout.to_tmux());
        let panes = layout.panes();
        assert_eq!(panes.iter().map(|(id, _)| *id).collect::<Vec<_>>(), order);
        for ((_, cells), rect) in panes.iter().zip(&rects) {
            let room = rect.size - metrics.chrome;
            assert!(
                metrics.cell.width * f32::from(cells.width) <= room.width
                    && metrics.cell.height * f32::from(cells.height) <= room.height,
                "{n} panes: {cells:?} in {rect:?}"
            );
            assert!(rect.right() <= px(1400.) && rect.bottom() <= px(900.));
        }
    }
    let (rects, layout) = plan(&[1, 2, 3, 4], metrics);
    // The lead keeps every column that fits; the grid loses only what the shared rows cost.
    let lead = layout.expect("fits").panes()[0].1;
    assert_eq!(
        lead.width,
        ((rects[0].size.width - px(16.)) / px(7.3)) as u16
    );
    assert_eq!(rects[0].size.width, px(560.));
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

#[test]
fn team_panes_take_our_layout_after_the_program_splits() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("teams") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server.client("tmux split-window -h; tmux split-window -v; exec sh");

    type Settled = (Vec<PaneId>, Vec<(PaneId, Rect)>);
    let seen: Rc<RefCell<Option<Settled>>> = Rc::default();
    let shown = Rc::clone(&seen);
    gpui_kit::application()
        .with_windowing(WindowingRequest::Headless)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (_, team) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| TeamsView::new(command, window, cx))
            })
            .expect("headless window");
            cx.spawn(async move |cx| {
                for _ in 0..100 {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    let state = cx.update(|cx| {
                        let team = team.read(cx);
                        let order: Vec<PaneId> = team.info.iter().map(|i| i.id).collect();
                        let layout = team.layout.as_ref()?;
                        let ours = plan(&order, team.metrics?).1?;
                        (order.len() == 3 && layout.panes() == ours.panes())
                            .then(|| (order, layout.panes()))
                    });
                    if let Some(state) = state {
                        *shown.borrow_mut() = Some(state);
                        break;
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    let (order, panes) = seen.take().expect("team settled in our layout");
    let lead = panes
        .iter()
        .find(|(id, _)| *id == order[0])
        .expect("lead")
        .1;
    assert_eq!((lead.x, lead.y), (0, 0), "lead on the left");
    let window = panes.iter().map(|(_, r)| r.y + r.height).max().unwrap_or(0);
    assert_eq!(lead.height, window, "lead spans the full height");
    assert!(
        panes
            .iter()
            .all(|(id, r)| *id == order[0] || r.x > lead.width),
        "{panes:?}"
    );
}

#[test]
fn team_follows_a_bell_and_an_exit() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("status") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    // Splits once the client has asked for remain-on-exit, or the dead pane would vanish.
    let command = server.client(
        "sleep 1; tmux split-window 'printf \"\\a\"; exec sleep 30'; \
         tmux split-window 'exit 3'; exec sleep 30",
    );
    type Seen = Vec<(Option<Option<i32>>, bool)>;
    let seen: Rc<RefCell<Seen>> = Rc::default();
    let shown = Rc::clone(&seen);
    // What the workspace, which only observes the team, is told.
    let told: Rc<Cell<bool>> = Rc::default();
    let told_in = Rc::clone(&told);
    let unreaped: Rc<Cell<bool>> = Rc::default();
    let unreaped_in = Rc::clone(&unreaped);
    let name = server.name.clone();
    gpui_kit::application()
        .with_windowing(WindowingRequest::Headless)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (_, team) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| TeamsView::new(command, window, cx))
            })
            .expect("headless window");
            cx.observe(&team, move |team, cx| {
                told_in.set(told_in.get() || team.read(cx).rang(cx));
            })
            .detach();
            cx.spawn(async move |cx| {
                for tick in 0..400 {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    let state = cx.update(|cx| {
                        let team = team.read(cx);
                        let state: Seen = team
                            .info
                            .iter()
                            .map(|i| {
                                let pane = team.panes.iter().find(|p| p.id == i.id);
                                let waiting = pane.is_some_and(|p| p.view.read(cx).needs_input());
                                (i.exit, waiting)
                            })
                            .collect();
                        let exited = state.len() == 3 && (state[2].0.is_some() || tick == 399);
                        (exited && state[1].1).then_some(state)
                    });
                    if let Some(state) = state {
                        unreaped_in.set(state[2].0.is_none() && has_unreaped_pane(&name));
                        *shown.borrow_mut() = state;
                        break;
                    }
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    let exit = if unreaped.get() {
        eprintln!("tmux hasn't reaped the dead pane; it hasn't exited yet");
        None
    } else {
        Some(Some(3))
    };
    assert_eq!(*seen.borrow(), [(None, false), (None, true), (exit, false)]);
    assert!(told.get(), "the team notified once a teammate needed input");
}

#[test]
fn dropped_path_is_pasted_into_the_teammate_it_lands_on_only() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("drop") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server
        .client("sleep 1; tmux split-window 'exec cat'; tmux split-window 'exit 3'; exec cat");
    // The teammate's and the lead's screens, whether the teammate took focus, and whether
    // the dead pane takes drops, unless tmux hasn't reaped it.
    type Seen = (String, String, bool, Option<bool>);
    let seen: Rc<RefCell<Option<Seen>>> = Rc::default();
    let shown = Rc::clone(&seen);
    gpui_kit::application()
        .with_windowing(WindowingRequest::Headless)
        .run(move |cx| {
            gpui_kit::init(cx);
            let worktree = Location {
                host: Host::Local,
                path: "/w".into(),
            };
            let (window, team) =
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| TeamsView::new(command, window, cx).with_worktree(worktree))
                })
                .expect("headless window");
            let screen = {
                let team = team.clone();
                move |cx: &gpui_kit::App, id: PaneId| {
                    let team = team.read(cx);
                    let pane = team.panes.iter().find(|p| p.id == id)?;
                    Some(pane.view.read(cx).text())
                }
            };
            cx.spawn(async move |cx| {
                let executor = cx.background_executor().clone();
                let tick = || executor.timer(Duration::from_millis(50));
                let mut ids = None;
                for n in 0..400 {
                    tick().await;
                    ids = cx.update(|cx| {
                        let team = team.read(cx);
                        let ready = team.info.len() == 3 && team.panes.len() == 3;
                        (ready && (team.info[2].exit.is_some() || n == 399))
                            .then(|| (team.info[0].id, team.info[1].id, team.info[2].id))
                    });
                    if ids.is_some() {
                        break;
                    }
                }
                if let Some((lead, mate, dead)) = ids {
                    let _ = cx.update_window(window, |_, window, cx| {
                        team.update(cx, |team, cx| {
                            team.drop_paths(mate, [Path::new("/w/src/a.rs")], window, cx)
                        })
                    });
                    for _ in 0..100 {
                        tick().await;
                        if cx
                            .update(|cx| screen(cx, mate))
                            .is_some_and(|t| t.contains("src/a.rs"))
                        {
                            break;
                        }
                    }
                    *shown.borrow_mut() = cx
                        .update_window(window, |_, window, cx| {
                            let team = team.read(cx);
                            let pane = team.panes.iter().find(|p| p.id == mate)?;
                            let focused = pane.view.focus_handle(cx).is_focused(window);
                            let reaped = team.info[2].exit.is_some();
                            let dead = reaped.then(|| team.takes_drops(dead));
                            Some((screen(cx, mate)?, screen(cx, lead)?, focused, dead))
                        })
                        .ok()
                        .flatten();
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    let (mate, lead, focused, dead) = seen.take().expect("team started");
    assert!(mate.contains("src/a.rs "), "{mate:?}");
    assert!(!lead.contains("src/a.rs"), "{lead:?}");
    assert!(focused, "the teammate took focus");
    match dead {
        Some(takes) => assert!(!takes, "a dead teammate takes no drops"),
        None => eprintln!("tmux hasn't reaped the dead teammate; not checking it"),
    }
}

fn assert_dead_teammate_keeps_its_output(script: &str) {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("dead") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server.client(&format!(
        "sleep 1; tmux split-window '{script}'; exec sleep 30"
    ));
    let seen: Rc<RefCell<Option<(String, bool)>>> = Rc::default();
    let shown = Rc::clone(&seen);
    let unreaped: Rc<Cell<bool>> = Rc::default();
    let unreaped_in = Rc::clone(&unreaped);
    let name = server.name.clone();
    gpui_kit::application()
        .with_windowing(WindowingRequest::Headless)
        .run(move |cx| {
            gpui_kit::init(cx);
            let (_, team) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| TeamsView::new(command, window, cx))
            })
            .expect("headless window");
            let screen = move |cx: &gpui_kit::App| {
                let team = team.read(cx);
                let info = team.info.get(1)?;
                let pane = team.panes.iter().find(|p| p.id == info.id)?;
                info.exit
                    .is_some()
                    .then(|| (info.id, pane.view.read(cx).text()))
            };
            cx.spawn(async move |cx| {
                let tick = || cx.background_executor().timer(Duration::from_millis(50));
                for _ in 0..400 {
                    tick().await;
                    if cx.update(|cx| screen(cx)).is_some() {
                        for _ in 0..200 {
                            if cx
                                .update(|cx| screen(cx))
                                .is_some_and(|(_, t)| t.contains("boom"))
                            {
                                break;
                            }
                            tick().await;
                        }
                        // Let any late output or repaint arrive.
                        cx.background_executor()
                            .timer(Duration::from_millis(500))
                            .await;
                        *shown.borrow_mut() = cx.update(|cx| screen(cx)).map(|(id, text)| {
                            let lost = !text.contains("boom") && tmux_lost_boom(&name, id);
                            (text, lost)
                        });
                        break;
                    }
                }
                if shown.borrow().is_none() {
                    unreaped_in.set(has_unreaped_pane(&name));
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    let Some((text, lost)) = seen.take() else {
        assert!(unreaped.get(), "teammate never died");
        eprintln!("tmux hasn't reaped the dead teammate; not checking its output");
        return;
    };
    if lost {
        eprintln!("tmux itself lost the output; not checking for it");
    } else {
        assert_eq!(text.matches("boom").count(), 1, "{text:?}");
    }
    assert!(!text.contains("Pane is dead"), "{text:?}");
}

#[test]
fn dead_teammate_keeps_what_it_printed_after_a_pause() {
    assert_dead_teammate_keeps_its_output("echo boom; sleep 0.3; exit 3");
}

#[test]
fn dead_teammate_keeps_what_it_printed_when_it_exits_at_once() {
    assert_dead_teammate_keeps_its_output("echo boom; exit 3");
}

/// A bell rung long after everything settled still reaches the team's observers, as the
/// workspace is one: nothing else notifies then.
#[test]
fn team_notifies_its_observers_when_a_late_bell_rings() {
    let _app = crate::terminal::tests::one_app_at_a_time();
    let Some(server) = Server::new("late") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let command = server.client(
        "sleep 1; tmux split-window 'sleep 2; printf \"\\a\"; exec sleep 30'; exec sleep 30",
    );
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
                seen.set(seen.get() || team.read(cx).rang(cx));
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
                log.set(Some((*code, team.read(cx).live_panes(), unreaped)));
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
                    let panes = cx.update(|cx| team.read(cx).panes.len());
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
