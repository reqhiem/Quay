use std::future::Future as _;
use std::process::Command;
use std::time::{Duration, Instant};

use super::*;
use crate::terminal::Emulator;

/// A detached session keeps it up while tests end theirs.
struct Server {
    name: String,
    socket: Option<String>,
}

impl Server {
    fn new(name: &str) -> Server {
        let mut server = Server {
            name: format!("quay-test-{}-{name}", std::process::id()),
            socket: None,
        };
        let started = server
            .tmux()
            .args(["new-session", "-d", "-s", "keep"])
            .status();
        if started.is_ok_and(|s| s.success()) {
            let path = server
                .tmux()
                .args(["display", "-p", "#{socket_path}"])
                .output();
            server.socket = path
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().into());
        }
        server
    }

    fn tmux(&self) -> Command {
        let mut cmd = Command::new("tmux");
        // Never the team's own servers: a socket of our own, no config, no TMUX inherited.
        cmd.args(["-L", &self.name, "-f", "/dev/null"])
            .env_remove("TMUX")
            .env_remove("TMUX_PANE");
        cmd
    }

    /// `None` without tmux.
    fn client(&self, cols: u16, rows: u16, argv: &[&str]) -> Option<ControlClient> {
        let mut cmd = self.tmux();
        cmd.args(["-C", "new-session", "-s", "t"])
            .args(["-x", &cols.to_string(), "-y", &rows.to_string(), "--"])
            .args(argv);
        ControlClient::spawn(cmd).ok()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.tmux().arg("kill-server").output();
        if let Some(path) = self.socket.as_deref().filter(|p| !p.is_empty()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn take_changes(client: &ControlClient) -> Vec<Change> {
    let mut changes = std::pin::pin!(client.changes());
    let mut task = std::task::Context::from_waker(Waker::noop());
    match changes.as_mut().poll(&mut task) {
        Poll::Ready(changes) => changes,
        Poll::Pending => Vec::new(),
    }
}

fn drain(client: &ControlClient, emulators: &mut [(PaneId, Emulator)]) {
    for (pane, emulator) in emulators {
        let inbox = client.inbox(*pane);
        let (bytes, drained) = {
            let mut inbox = inbox.lock();
            (std::mem::take(&mut inbox.bytes), inbox.drained.take())
        };
        // tmux already answered any query; a second reply would reach the program.
        let _ = emulator.feed(&bytes);
        if let Some(drained) = drained {
            drained();
        }
    }
}

/// Runs for up to 10 s, until `done`: an emulator per listed pane, sized as tmux lists it.
fn run(
    client: &ControlClient,
    emulators: &mut Vec<(PaneId, Emulator)>,
    done: impl Fn(&[(PaneId, Emulator)], &[PaneInfo]) -> bool,
) -> Vec<PaneInfo> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut panes = Vec::new();
    while Instant::now() < deadline && !done(emulators, &panes) {
        for change in take_changes(client) {
            if let Change::Panes(list) = change {
                emulators.retain(|(p, _)| list.iter().any(|i| i.id == *p));
                for info in &list {
                    let (cols, rows) = (info.size.0.into(), info.size.1.into());
                    match emulators.iter_mut().find(|(p, _)| *p == info.id) {
                        Some((_, e)) => e.resize(cols, rows),
                        None => emulators.push((info.id, Emulator::new(cols, rows))),
                    }
                }
                panes = list;
            }
        }
        drain(client, emulators);
        std::thread::sleep(Duration::from_millis(10));
    }
    panes
}

/// Each pane's window, by asking tmux.
fn windows(server: &Server) -> Vec<String> {
    let out = server
        .tmux()
        .args(["list-panes", "-s", "-t", "t", "-F", "#{window_id}"])
        .output();
    out.map(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(String::from)
            .collect()
    })
    .unwrap_or_default()
}

/// Whether no window holds two panes.
fn one_per_window(windows: &[String]) -> bool {
    let mut seen = windows.to_vec();
    seen.sort();
    seen.dedup();
    seen.len() == windows.len()
}

fn screen(emulators: &[(PaneId, Emulator)], pane: PaneId) -> String {
    emulators
        .iter()
        .find(|(p, _)| *p == pane)
        .map(|(_, e)| e.text())
        .unwrap_or_default()
}

#[test]
fn control_client_drives_emulators_windows_and_titles() {
    let server = Server::new("drive");
    let Some(client) = server.client(120, 40, &["sh"]) else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let mut emulators = Vec::new();
    // Pane ids are server-wide: the first pane shows up through the windows asked for at start.
    run(&client, &mut emulators, |e, _| !e.is_empty());
    let lead = emulators.first().expect("first pane").0;
    let [a, b, c] = [lead + 1, lead + 2, lead + 3];
    client.keys(lead)("echo hol\u{e1}-$((40+2))\r".as_bytes());
    run(&client, &mut emulators, |e, _| {
        screen(e, lead).contains("holá-42")
    });
    assert!(
        screen(&emulators, lead).contains("holá-42"),
        "{}",
        screen(&emulators, lead)
    );

    // As Claude Code splits teammates from the panes of the lead's window.
    client.0.send(&format!("split-window -h -t %{lead} sh"));
    client.0.send(&format!("split-window -v -t %{a} sh"));
    let teammate = "sh -c 'exec sh' x --agent-name researcher --model haiku";
    client
        .0
        .send(&format!("split-window -h -t %{b} {teammate}"));
    client
        .0
        .send(&format!("select-pane -t %{c} -T '✳ Teammate reply'"));
    let panes = run(&client, &mut emulators, |e, p| {
        e.len() == 4
            && p.iter().any(|i| i.id == c && i.name == "researcher")
            && one_per_window(&windows(&server))
    });
    let order: Vec<PaneId> = panes.iter().map(|i| i.id).collect();
    assert_eq!(order, [lead, a, b, c], "window order");
    assert!(one_per_window(&windows(&server)), "{:?}", windows(&server));
    assert!(
        panes.iter().any(|i| i.id == a && i.name.is_empty()),
        "tmux's host-name title is no name: {panes:?}"
    );

    // As the hooks Quay gives Claude Code mark a pane waiting on the user.
    client
        .0
        .send(&format!("set-option -p -t %{c} @quay_state needs-input"));
    let asks = |asks: bool| {
        move |_: &[(PaneId, Emulator)], p: &[PaneInfo]| {
            p.iter().any(|i| i.id == c && i.asks == asks)
        }
    };
    let panes = run(&client, &mut emulators, asks(true));
    assert!(asks(true)(&[], &panes), "{panes:?}");
    client.keys(c)(b"\r");
    let panes = run(&client, &mut emulators, asks(false));
    assert!(asks(false)(&[], &panes), "typing answers it: {panes:?}");

    // Each window takes the size of the pane it shows, the others keep theirs.
    client.sizer(c)(50, 20);
    client.sizer(lead)(70, 30);
    let size =
        |e: &[(PaneId, Emulator)], pane| e.iter().find(|(p, _)| *p == pane).map(|(_, e)| e.size());
    run(&client, &mut emulators, |e, _| {
        size(e, c) == Some((50, 20)) && size(e, lead) == Some((70, 30))
    });
    assert_eq!(
        [c, lead].map(|p| size(&emulators, p)),
        [Some((50, 20)), Some((70, 30))]
    );

    client.keys(c)(b"echo in-pane-three\r");
    run(&client, &mut emulators, |e, _| {
        screen(e, c).contains("in-pane-three")
    });
    assert!(
        screen(&emulators, c).contains("in-pane-three"),
        "{}",
        screen(&emulators, c)
    );

    let closing = client.inbox(b);
    client.0.send(&format!("kill-pane -t %{b}"));
    run(&client, &mut emulators, |e, _| e.len() == 3);
    assert!(
        emulators.iter().all(|(p, _)| *p != b),
        "closed pane dropped"
    );
    assert!(closing.lock().closed, "a closed pane's inbox closes");
}

/// Claude Code lists the lead's window and splits a pane it picks by position about 10 ms later:
/// a burst can split a teammate that is on its way to a window of its own.
#[test]
fn a_burst_of_splits_ends_one_pane_per_window() {
    let server = Server::new("burst");
    let burst = "sleep 1; for i in 1 2 3 4 5; do tmux split-window -d -h -l 70% -t \"$TMUX_PANE\" 'exec sleep 30'; done; \
                 for i in 1 2 3; do p=$(tmux list-panes -F '#{pane_id}' | sed -n 2p); \
                 tmux split-window -d -v -t \"${p:-$TMUX_PANE}\" 'exec sleep 30'; done; exec sleep 30";
    let Some(client) = server.client(120, 40, &["sh", "-c", burst]) else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let panes = run(&client, &mut Vec::new(), |_, p| {
        p.len() == 9 && one_per_window(&windows(&server))
    });
    assert_eq!(panes.len(), 9);
    assert!(one_per_window(&windows(&server)), "{:?}", windows(&server));
}

/// Claude Code starts each teammate with `remain-on-exit failed`, which would drop a clean exit
/// unseen, and gives the lead's window a border row.
#[test]
fn options_claude_sets_are_set_back() {
    let server = Server::new("options");
    // The override waits on tmux's once-a-second subscription check.
    let team = "sleep 0.5; tmux set-option -w pane-border-status top; \
                tmux split-window 'tmux set-option -p remain-on-exit failed; sleep 2.5; exit 0'; \
                exec sleep 30";
    let Some(client) = server.client(80, 24, &["sh", "-c", team]) else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let panes = run(&client, &mut Vec::new(), |_, p| {
        p.len() == 2 && p[1].exit.is_some() && p[0].size == (80, 24)
    });
    let exits: Vec<_> = panes.iter().map(|i| i.exit).collect();
    assert_eq!(exits, [None, Some(Some(0))], "the clean exit stays, dead");
    assert_eq!(panes[0].size, (80, 24), "no border row");
}

#[test]
fn a_bell_in_a_pane_reaches_its_emulator() {
    let server = Server::new("bell");
    let Some(client) = server.client(80, 24, &["sh", "-c", "printf 'ding\\a'; exec sleep 30"])
    else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let rang = std::cell::Cell::new(false);
    let mut emulators = Vec::new();
    run(&client, &mut emulators, |e, _| {
        rang.set(rang.get() || e.iter().any(|(_, e)| e.take_bell()));
        rang.get()
    });
    assert!(rang.get(), "no bell reached the emulator");
}

#[test]
fn a_pane_that_exits_stays_with_its_exit_status() {
    let server = Server::new("dead");
    // Splits itself the way Claude does, after the client has asked for remain-on-exit.
    let team = "sleep 1; tmux split-window 'exit 3'; tmux split-window 'exit 0'; \
                tmux split-window 'kill -9 $$'; exec sleep 30";
    let Some(client) = server.client(120, 40, &["sh", "-c", team]) else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let mut emulators = Vec::new();
    let panes = run(&client, &mut emulators, |_, p| {
        p.len() == 4 && p.iter().filter(|i| i.exit.is_some()).count() == 3
    });
    let exits: Vec<_> = panes.iter().map(|i| i.exit).collect();
    assert_eq!(exits, [None, Some(Some(3)), Some(Some(0)), Some(None)]);

    client.kill_pane(panes[1].id);
    let panes = run(&client, &mut emulators, |e, p| e.len() == 3 && p.len() == 3);
    assert_eq!(panes.len(), 3, "a dead pane closes on request");
}

#[test]
fn a_pane_moved_to_its_own_window_stays_listed_and_keeps_its_output() {
    let server = Server::new("moved");
    let team = "sleep 1; p=$(tmux split-window -d -P -F '#{pane_id}' 'sleep 1; echo moved-out; \
                exec sleep 30'); tmux break-pane -d -s $p; exec sleep 30";
    let Some(client) = server.client(120, 40, &["sh", "-c", team]) else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let printed = |id: PaneId| {
        let inbox = client.inbox(id);
        let inbox = inbox.lock();
        String::from_utf8_lossy(&inbox.bytes).contains("moved-out") && !inbox.closed
    };
    let panes = run(&client, &mut Vec::new(), |_, p| {
        p.len() == 2 && printed(p[1].id)
    });
    assert_eq!(panes.len(), 2, "the moved pane is still listed");
    assert!(printed(panes[1].id), "its output still arrives");
}

/// tmux can list a pane dead before it reaps the process. The pane hasn't exited until then,
/// and the status reaches the client with nothing else happening in the session.
#[test]
fn a_pane_listed_dead_before_its_status_exits_once_tmux_has_it() {
    let server = Server::new("late");
    // A pane that closes its terminal is dead to tmux while its process runs on.
    let team = "sleep 1; tmux split-window 'trap \"\" HUP; exec 0<&- 1>&- 2>&-; sleep 2; exit 3'; \
                exec sleep 30";
    let Some(client) = server.client(120, 40, &["sh", "-c", team]) else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let exits = std::cell::RefCell::new(Vec::new());
    let exit = |p: &[PaneInfo]| {
        let exit = p.get(1).map(|i| i.exit);
        exits.borrow_mut().extend(exit);
        exit
    };
    let mut emulators = Vec::new();
    // Two budgets: the pane shows up after 1 s and exits 2 s later.
    run(&client, &mut emulators, |_, p| exit(p).is_some());
    run(&client, &mut emulators, |_, p| exit(p).flatten().is_some());
    let mut exits = exits.take();
    exits.dedup();
    assert_eq!(exits, [None, Some(Some(3))]);
}

#[test]
fn a_flooding_pane_is_paused_then_redrawn() {
    let server = Server::new("flood");
    let flood = "seq 1 2000000; echo END-OF-FLOOD; exec sleep 30";
    let Some(client) = server.client(80, 24, &["sh", "-c", flood]) else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    let lead = loop {
        let known = client.0.state.lock().panes.keys().next().copied();
        match known {
            Some(lead) => break lead,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            None => panic!("no pane"),
        }
    };
    // Nobody feeds the inbox: it outgrows the limit and the client pauses the pane.
    let inbox = client.inbox(lead);
    while inbox.lock().drained.is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(inbox.lock().drained.is_some(), "pane never paused");
    // The flood ends while paused, so its last lines exist only in tmux's copy of the screen.
    let ended = Instant::now() + Duration::from_secs(120);
    loop {
        let shown = server
            .tmux()
            .args(["capture-pane", "-p", "-t", &format!("%{lead}")])
            .output();
        if shown.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("END-OF-FLOOD")) {
            break;
        }
        assert!(Instant::now() < ended, "the flood never ended");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut emulators = vec![(lead, Emulator::new(80, 24))];
    run(&client, &mut emulators, |e, _| {
        screen(e, lead).contains("END-OF-FLOOD")
    });
    let text = screen(&emulators, lead);
    assert!(
        text.contains("2000000") && text.contains("END-OF-FLOOD"),
        "{text}"
    );
    assert!(!client.0.state.lock().panes[&lead].paused, "pane resumed");
}

/// From tmux 3.5 a session outlives its client, and the next attaches to it, redrawn from
/// tmux's screen; before, it ends with its client. Once ended, the next client starts it again.
#[test]
fn the_next_client_attaches_to_the_session_or_starts_it() {
    let server = Server::new("attach");
    let attach = |script: &str| {
        let mut cmd = server.tmux();
        cmd.args(["-C", "new-session", "-A", "-s", "t", "-x", "80", "-y", "24"])
            .args(["--", "sh", "-c", script]);
        ControlClient::spawn(cmd).ok()
    };
    let shows = |client: &ControlClient, text: &str| {
        let mut emulators = Vec::new();
        run(client, &mut emulators, |e, _| {
            e.iter().any(|(p, _)| screen(e, *p).contains(text))
        });
        emulators.first().map(|(p, _)| (*p, screen(&emulators, *p)))
    };
    let Some(first) = attach("echo first; exec sleep 30") else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let (pane, _) = shows(&first, "first").expect("first pane");
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let clients = server.tmux().args(["list-clients"]).output();
        if clients.is_ok_and(|o| o.stdout.is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let old = server
        .tmux()
        .args(["display", "-p", BEFORE_3_5])
        .output()
        .is_ok_and(|o| o.stdout.starts_with(b"1"));

    let second = attach("echo second; exec sleep 30").expect("second client");
    if old {
        assert!(shows(&second, "second").is_some_and(|(_, text)| text.contains("second")));
    } else {
        let (again, text) = shows(&second, "first").expect("attached pane");
        assert_eq!(again, pane);
        assert!(text.contains("first") && !text.contains("second"), "{text}");
    }

    second.0.send("kill-session");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !take_changes(&second)
        .iter()
        .any(|c| matches!(c, Change::Exit(_)))
    {
        assert!(Instant::now() < deadline, "the session never ended");
        std::thread::sleep(Duration::from_millis(10));
    }
    let third = attach("echo third; exec sleep 30").expect("third client");
    assert!(shows(&third, "third").is_some_and(|(_, text)| text.contains("third")));
}
