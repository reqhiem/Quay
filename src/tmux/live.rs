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

fn run(
    client: &ControlClient,
    emulators: &mut Vec<(PaneId, Emulator)>,
    done: impl Fn(&[(PaneId, Emulator)], &[PaneInfo]) -> bool,
) -> (Option<Layout>, Vec<PaneInfo>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut last_layout, mut panes) = (None, Vec::new());
    while Instant::now() < deadline && !done(emulators, &panes) {
        for change in take_changes(client) {
            match change {
                Change::Layout(layout) => {
                    let rects = layout.panes();
                    emulators.retain(|(p, _)| rects.iter().any(|(q, _)| q == p));
                    for (pane, rect) in rects {
                        let (cols, rows) = (rect.width.into(), rect.height.into());
                        match emulators.iter_mut().find(|(p, _)| *p == pane) {
                            Some((_, e)) => e.resize(cols, rows),
                            None => emulators.push((pane, Emulator::new(cols, rows))),
                        }
                    }
                    last_layout = Some(layout);
                }
                Change::Panes(list) => panes = list,
                Change::Exit => {}
            }
        }
        drain(client, emulators);
        std::thread::sleep(Duration::from_millis(10));
    }
    (last_layout, panes)
}

fn screen(emulators: &[(PaneId, Emulator)], pane: PaneId) -> String {
    emulators
        .iter()
        .find(|(p, _)| *p == pane)
        .map(|(_, e)| e.text())
        .unwrap_or_default()
}

#[test]
fn control_client_drives_emulators_layouts_and_titles() {
    let server = Server::new("drive");
    let Some(client) = server.client(120, 40, &["sh"]) else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    client.resize(120, 40);
    let mut emulators = Vec::new();
    // Pane ids are server-wide: the first pane shows up through the layout asked for at start.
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

    client.0.send(&format!("split-window -h -t %{lead} sh"));
    client.0.send(&format!("split-window -v -t %{a} sh"));
    // As Claude Code starts a teammate, titled with its task.
    let teammate = "sh -c 'exec sh' x --agent-name researcher --model haiku";
    client
        .0
        .send(&format!("split-window -h -t %{b} {teammate}"));
    client
        .0
        .send(&format!("select-pane -t %{c} -T '✳ Teammate reply'"));
    let (_, panes) = run(&client, &mut emulators, |e, p| {
        e.len() == 4 && p.iter().any(|i| i.id == c && i.name == "researcher")
    });
    assert_eq!(emulators.len(), 4);
    let order: Vec<PaneId> = panes.iter().map(|i| i.id).collect();
    assert_eq!(order, [lead, a, b, c], "window order");
    assert!(
        panes.iter().any(|i| i.id == a && i.name.is_empty()),
        "tmux's host-name title is no name: {panes:?}"
    );
    assert!(
        panes.iter().any(|i| i.id == c && i.name == "researcher"),
        "{panes:?}"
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
    let (_, panes) = run(&client, &mut emulators, asks(true));
    assert!(asks(true)(&[], &panes), "{panes:?}");
    client.keys(c)(b"\r");
    let (_, panes) = run(&client, &mut emulators, asks(false));
    assert!(asks(false)(&[], &panes), "typing answers it: {panes:?}");

    let grid = [(20, vec![34, 34]), (19, vec![69])];
    let wanted = lead_and_grid(&order, 50, 40, &grid).expect("fits");
    client.select_layout(&wanted);
    let sized = |e: &[(PaneId, Emulator)]| {
        wanted.panes().iter().all(|(pane, r)| {
            e.iter()
                .any(|(p, e)| p == pane && e.size() == (r.width.into(), r.height.into()))
        })
    };
    let (confirmed, _) = run(&client, &mut emulators, |e, _| sized(e));
    let confirmed = confirmed.expect("layout confirmed");
    assert_eq!(confirmed.panes(), wanted.panes());
    for (pane, rect) in confirmed.panes() {
        let e = &emulators
            .iter()
            .find(|(p, _)| *p == pane)
            .expect("emulator")
            .1;
        assert_eq!(
            e.size(),
            (rect.width.into(), rect.height.into()),
            "pane %{pane}"
        );
    }

    client.keys(c)(b"echo in-pane-three\r");
    run(&client, &mut emulators, |e, _| {
        screen(e, c).contains("in-pane-three")
    });
    assert!(
        screen(&emulators, c).contains("in-pane-three"),
        "{}",
        screen(&emulators, c)
    );

    client.resize(90, 30);
    let (shrunk, _) = run(&client, &mut emulators, |e, _| {
        e.iter().any(|(p, e)| *p == lead && e.size().1 == 30)
    });
    let shrunk = shrunk.expect("resize confirmed");
    assert!(
        shrunk
            .panes()
            .iter()
            .all(|(_, r)| r.x + r.width <= 90 && r.y + r.height <= 30),
        "panes fit the 90x30 client: {:?}",
        shrunk.panes()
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

#[test]
fn tmux_takes_uneven_layouts_of_the_declared_size() {
    let server = Server::new("uneven");
    let Some(client) = server.client(80, 24, &["sh"]) else {
        eprintln!("tmux not installed; skipping");
        return;
    };
    let grids = [
        (60, 25, vec![]),
        (33, 30, vec![(30, vec![38])]),
        (33, 30, vec![(30, vec![20, 17])]),
        (33, 30, vec![(14, vec![20, 17]), (15, vec![38])]),
        (33, 30, vec![(14, vec![20, 17]), (15, vec![19, 18])]),
    ];
    let mut emulators = Vec::new();
    for (n, (lead_cols, rows, grid)) in grids.into_iter().enumerate() {
        let (_, panes) = run(&client, &mut emulators, |e, p| {
            e.len() == n + 1 && p.len() == n + 1
        });
        let order: Vec<PaneId> = panes.iter().map(|i| i.id).collect();
        assert_eq!(order.len(), n + 1);
        let ours = lead_and_grid(&order, lead_cols, rows, &grid).expect("layout");
        let window = ours.rect();
        // Back to back: tmux has resized the window by the time it reads the layout.
        client.resize(window.width, window.height);
        client.select_layout(&ours);
        let wanted = ours.panes();
        let confirmed = |e: &[(PaneId, Emulator)]| {
            wanted.iter().all(|(pane, r)| {
                e.iter()
                    .any(|(p, e)| p == pane && e.size() == (r.width.into(), r.height.into()))
            })
        };
        let (last, _) = run(&client, &mut emulators, |e, _| confirmed(e));
        let last = last.expect("a layout");
        assert_eq!(
            (last.rect(), last.panes()),
            (window, wanted),
            "{} panes",
            n + 1
        );
        let last = *order.last().expect("a pane");
        client.0.send(&format!("split-window -t %{last} sh"));
    }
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
    let (_, panes) = run(&client, &mut emulators, |_, p| {
        p.len() == 4 && p.iter().filter(|i| i.exit.is_some()).count() == 3
    });
    let exits: Vec<_> = panes.iter().map(|i| i.exit).collect();
    assert_eq!(exits, [None, Some(Some(3)), Some(Some(0)), Some(None)]);

    client.kill_pane(panes[1].id);
    let (_, panes) = run(&client, &mut emulators, |e, p| e.len() == 3 && p.len() == 3);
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
    let (_, panes) = run(&client, &mut Vec::new(), |_, p| {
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
        .any(|c| matches!(c, Change::Exit))
    {
        assert!(Instant::now() < deadline, "the session never ended");
        std::thread::sleep(Duration::from_millis(10));
    }
    let third = attach("echo third; exec sleep 30").expect("third client");
    assert!(shows(&third, "third").is_some_and(|(_, text)| text.contains("third")));
}
