use std::collections::{HashMap, VecDeque};
use std::future::poll_fn;
use std::io::{self, BufRead, BufReader, Write as _};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::task::{Poll, Waker};
use std::time::Duration;

use alacritty_terminal::sync::FairMutex;

use crate::terminal::{INBOX_LIMIT, Inbox, without_inherited_env};

pub type PaneId = u32;
pub type WindowId = u32;

mod layout;
mod protocol;
pub use layout::Layout;
pub use protocol::{Event, Parser, send_keys};

/// Replies come back in the order the commands went out.
#[derive(Clone, Copy)]
enum Ask {
    Nothing,
    Windows,
    Panes,
    Capture(PaneId),
    Cursor(PaneId),
    Recover(PaneId),
    Persists,
}

#[derive(Debug, PartialEq)]
pub struct PaneInfo {
    pub id: PaneId,
    pub name: String,
    /// A Claude Code hook said the pane waits on the user, who hasn't typed in it since.
    pub asks: bool,
    pub dead: bool,
    /// `Some` once tmux knows how the program ended: its exit code, or `None` for a signal.
    pub exit: Option<Option<i32>>,
    /// Columns and rows.
    pub size: (u16, u16),
}

#[derive(Debug)]
pub enum Change {
    /// The panes in window order, the lead first, each alone in its window.
    Panes(Vec<PaneInfo>),
    /// With the last line tmux, or a shell or ssh before it, wrote to stderr.
    Exit(Option<String>),
}

/// True on tmux older than 3.5, whose sessions end with their client: after a client dies with
/// output pending (a crash mid-flood), tmux 3.4 can segfault the whole server when the next client
/// connects.
/// shortcut: compares strings, so a 3.10 counts as older; compare numbers once tmux gets there.
const BEFORE_3_5: &str = "#{<:#{version},3.5}";

/// tmux starts a pane's title as the host name, which isn't one Claude set.
const LIST_PANES: &str = "list-panes -s -F '#{pane_id} #{pane_dead} #{pane_dead_status} #{pane_dead_signal} #{history_size} #{history_limit} #{pane_width} #{pane_height} #{remain-on-exit} #{pane-border-status} #{@quay_state} #{@quay_exits} #{?#{==:#{pane_title},#{host}},,#{pane_title}}\t#{pane_start_command}'";

/// Claude Code kills a teammate's pane as soon as the teammate ends itself, often before the
/// once-a-second check lists it dead or before it has even exited, so how each pane exited is kept
/// here, also by Claude Code's own hooks (`Agent::line`). Server-wide, as pane ids are: a session
/// hook misses panes in other windows, and a global one has no session of its own to write to.
const RECORD_EXITS: &str =
    r#"set-hook -g pane-died "set-option -gFa @quay_exits ',#{hook_pane}=#{pane_dead_status}'""#;

/// `,%1=0,%2=` as the `pane-died` hook writes it: a pane killed by a signal has no status.
fn recorded_exits(recorded: &str) -> HashMap<PaneId, i32> {
    (recorded.split(','))
        .filter_map(|exit| {
            let (id, code) = exit.split_once('=')?;
            Some((id.strip_prefix('%')?.parse().ok()?, code.parse().ok()?))
        })
        .collect()
}

/// The `--agent-name` Claude Code started it with, else its title minus Claude's status glyph.
fn pane_name(title: &str, command: &str) -> String {
    let mut words = command.split_whitespace();
    let named = words.find(|w| *w == "--agent-name").and(words.next());
    match named.map(|w| w.trim_matches(['"', '\''])) {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => crate::agent::strip_glyph(title).to_owned(),
    }
}

struct Pane {
    inbox: Arc<FairMutex<Inbox>>,
    paused: bool,
    /// The dead pane was looked at once: redrawn from tmux's own screen if that was whole.
    recovered: bool,
    /// The screen captured after a pause, waiting for the cursor position.
    capture: Vec<Vec<u8>>,
    asks: bool,
}

impl Default for Pane {
    fn default() -> Self {
        Self {
            inbox: Arc::new(FairMutex::new(Inbox::default())),
            paused: false,
            recovered: false,
            capture: Vec::new(),
            asks: false,
        }
    }
}

#[derive(Default)]
struct State {
    panes: HashMap<PaneId, Pane>,
    /// The pane each window keeps when another lands in it.
    windows: HashMap<WindowId, PaneId>,
    /// Panes sent to windows of their own that haven't shown up there yet.
    breaking: Vec<PaneId>,
    /// The session outlives this client, as from tmux 3.5.
    persists: bool,
    /// How each pane on the server exited, as the `pane-died` hook kept it.
    exits: HashMap<PaneId, i32>,
    changes: Vec<Change>,
    waker: Option<Waker>,
}

struct Commands {
    /// `None` once the client is dropped, which closes tmux's stdin.
    writer: Option<mpsc::Sender<String>>,
    asked: VecDeque<Ask>,
}

/// Lock order: `state` before `commands`, never the other way round.
struct Shared {
    state: FairMutex<State>,
    commands: FairMutex<Commands>,
}

/// The only client of its session. Dropping it leaves the session running for the next client
/// from tmux 3.5, and ends it before.
pub struct ControlClient(Arc<Shared>);

impl ControlClient {
    /// `command` is a tmux invocation ending in `-C new-session ...`, which may attach to a
    /// session an earlier client left running.
    pub fn spawn(mut command: Command) -> io::Result<Self> {
        let mut child = without_inherited_env(&mut command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (Some(mut stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("tmux has no pipes"));
        };
        let (said, last_said) = mpsc::channel();
        std::thread::spawn(move || {
            // Bytes, not `lines`: a line that isn't UTF-8 mustn't stop the draining.
            let lines = BufReader::new(stderr).split(b'\n').map_while(Result::ok);
            let lines = lines.map(|l| String::from_utf8_lossy(&l).trim().to_owned());
            let _ = said.send(lines.filter(|l| !l.is_empty()).last());
        });
        // Commands go out on their own thread: a write tmux doesn't read must not stall the UI.
        let (writer, lines) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            for line in lines {
                if stdin.write_all(line.as_bytes()).is_err() {
                    break;
                }
            }
        });
        let shared = Arc::new(Shared {
            state: FairMutex::new(State::default()),
            commands: FairMutex::new(Commands {
                writer: Some(writer),
                asked: VecDeque::new(),
            }),
        });
        let reader = Arc::clone(&shared);
        std::thread::spawn(move || reader.read(stdout, child, last_said));
        // A team outlives a Quay that quits or dies, for the next one to attach to. Not
        // `if-shell`: the command it picks replies on its own, out of step with `asked`.
        shared.send(&format!(
            "set-option -F destroy-unattached '#{{?{BEFORE_3_5},on,off}}'"
        ));
        shared.ask(
            &format!("display-message -p '#{{?{BEFORE_3_5},0,1}}'"),
            Ask::Persists,
        );
        shared.send(RECORD_EXITS);
        // tmux pauses a pane this far behind instead of buffering its output without bound.
        shared.send("refresh-client -f pause-after=5");
        // A pane that exits stays, dead, so its exit code can show; closing it is up to the user.
        shared.send("set-option -w remain-on-exit on");
        // A notification whenever a pane's title or hook state changes, it dies, or tmux learns
        // how: under load that can come after it died; and when Claude changes an option Quay
        // sets back. Per pane (`%*`): tmux 3.5 evaluates a `#{P:...}` loop in a session
        // subscription to nothing.
        shared.send(
            "refresh-client -B 'panes:%*:#{pane_title}#{pane_dead}#{pane_dead_status}#{pane_dead_signal}#{@quay_state}#{remain-on-exit}#{pane-border-status}'",
        );
        // The first pane may never see a %layout-change, and pane ids are server-wide.
        shared.ask(
            "list-windows -F '#{window_id} #{window_layout}'",
            Ask::Windows,
        );
        Ok(Self(shared))
    }

    pub fn inbox(&self, pane: PaneId) -> Arc<FairMutex<Inbox>> {
        let mut state = self.0.state.lock();
        Arc::clone(&state.panes.entry(pane).or_default().inbox)
    }

    pub fn keys(&self, pane: PaneId) -> impl Fn(&[u8]) + 'static {
        let shared = Arc::clone(&self.0);
        move |bytes| {
            // Typing answers what a hook said the pane asks, as it answers a bell.
            let asked = (shared.state.lock().panes.get_mut(&pane))
                .is_some_and(|p| std::mem::take(&mut p.asks));
            if asked {
                shared.send(&format!("set-option -p -u -t %{pane} @quay_state"));
                shared.ask(LIST_PANES, Ask::Panes);
            }
            for chunk in bytes.chunks(1024) {
                shared.send(&send_keys(pane, chunk));
            }
        }
    }

    /// Sizes the pane's window, which holds only it, to `cols` x `rows`.
    pub fn sizer(&self, pane: PaneId) -> impl Fn(u16, u16) + 'static {
        let shared = Arc::clone(&self.0);
        move |cols, rows| shared.send(&format!("resize-window -t %{pane} -x {cols} -y {rows}"))
    }

    /// Whether the session outlives this client, for the next to attach to.
    pub fn persists(&self) -> bool {
        self.0.state.lock().persists
    }

    /// The code `pane` exited with, even once it's gone, as of the last listing.
    pub fn recorded_exit(&self, pane: PaneId) -> Option<i32> {
        self.0.state.lock().exits.get(&pane).copied()
    }

    /// Paints `pane` again from tmux's screen, after what it wrote so far.
    pub fn redraw(&self, pane: PaneId) {
        self.0.redraw(pane);
    }

    pub fn kill_pane(&self, pane: PaneId) {
        self.0.send(&format!("kill-pane -t %{pane}"));
    }

    pub async fn changes(&self) -> Vec<Change> {
        poll_fn(|task| {
            let mut state = self.0.state.lock();
            if state.changes.is_empty() {
                state.waker = Some(task.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(std::mem::take(&mut state.changes))
            }
        })
        .await
    }
}

impl Drop for ControlClient {
    fn drop(&mut self) {
        self.0
            .send(&format!("if-shell -F '{BEFORE_3_5}' kill-session"));
        // Closes stdin once the queue is written. The reader keeps draining until tmux closes
        // stdout: a control client whose output stops being read never exits.
        self.0.commands.lock().writer = None;
    }
}

impl Shared {
    fn ask(&self, command: &str, ask: Ask) {
        let mut commands = self.commands.lock();
        if let Some(writer) = &commands.writer
            && writer.send(format!("{command}\n")).is_ok()
        {
            commands.asked.push_back(ask);
        }
    }

    fn send(&self, command: &str) {
        self.ask(command, Ask::Nothing);
    }

    fn change(&self, state: &mut State, change: Change) {
        state.changes.push(change);
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }

    fn read(
        self: Arc<Self>,
        stdout: ChildStdout,
        mut child: Child,
        last_said: mpsc::Receiver<Option<String>>,
    ) {
        let mut parser = Parser::default();
        for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
            match parser.line(&line) {
                Some(Event::Output(pane, bytes)) => self.output(pane, &bytes),
                Some(Event::LayoutChange(window, layout)) => self.layout(window, &layout),
                Some(Event::WindowClose) => self.ask(LIST_PANES, Ask::Panes),
                Some(Event::Pause(pane)) => self.paused(pane),
                Some(Event::Begin) => {
                    let ask = self.commands.lock().asked.front().copied();
                    parser.screen = matches!(ask, Some(Ask::Capture(_) | Ask::Recover(_)));
                }
                Some(Event::Continue(pane)) => {
                    if let Some(pane) = self.state.lock().panes.get_mut(&pane) {
                        pane.paused = false;
                    }
                }
                Some(Event::Reply {
                    ours: true,
                    ok,
                    lines,
                }) => {
                    let ask = self.commands.lock().asked.pop_front();
                    if let Some(ask) = ask.filter(|_| ok) {
                        self.answer(ask, lines);
                    }
                }
                Some(Event::SubscriptionChanged) => self.ask(LIST_PANES, Ask::Panes),
                _ => {}
            }
        }
        // Bounded: a process tmux started may hold stderr open past its exit.
        let said = last_said.recv_timeout(Duration::from_millis(500));
        let mut state = self.state.lock();
        for pane in state.panes.values() {
            pane.inbox.lock().close();
        }
        self.change(&mut state, Change::Exit(said.ok().flatten()));
        drop(state);
        let _ = child.wait();
    }

    fn output(&self, id: PaneId, bytes: &[u8]) {
        let mut state = self.state.lock();
        let pane = state.panes.entry(id).or_default();
        let mut inbox = pane.inbox.lock();
        inbox.push(bytes);
        let behind = inbox.bytes.len() > INBOX_LIMIT;
        drop(inbox);
        if behind && !pane.paused {
            pane.paused = true;
            self.send(&format!("refresh-client -A '%{id}:pause'"));
        }
    }

    fn paused(self: &Arc<Self>, id: PaneId) {
        let mut state = self.state.lock();
        let Some(pane) = state.panes.get_mut(&id) else {
            return;
        };
        pane.paused = true;
        let mut inbox = pane.inbox.lock();
        if inbox.bytes.is_empty() {
            drop(inbox);
            self.resume(id);
        } else {
            let shared = Arc::clone(self);
            inbox.drained = Some(Box::new(move || shared.resume(id)));
        }
    }

    fn resume(&self, id: PaneId) {
        self.send(&format!("refresh-client -A '%{id}:continue'"));
        // What the pane wrote while paused is gone.
        self.redraw(id);
    }

    fn redraw(&self, id: PaneId) {
        self.ask(&format!("capture-pane -p -e -t %{id}"), Ask::Capture(id));
        let cursor = format!("display-message -p -t %{id} '#{{cursor_x}} #{{cursor_y}}'");
        self.ask(&cursor, Ask::Cursor(id));
    }

    /// Claude Code splits each teammate from a pane of the lead's window and lays that window
    /// out itself: every pane but the one a window had goes to a window of its own, so the
    /// workspace sizes each.
    fn layout(&self, window: WindowId, layout: &Layout) {
        let ids: Vec<PaneId> = layout.panes().iter().map(|(id, _)| *id).collect();
        let mut state = self.state.lock();
        for id in &ids {
            state.panes.entry(*id).or_default();
        }
        let State {
            windows, breaking, ..
        } = &mut *state;
        let strays = strays(windows, breaking, window, &ids);
        drop(state);
        for id in strays {
            self.send(&format!("break-pane -d -s %{id}"));
        }
        self.ask(LIST_PANES, Ask::Panes);
    }

    fn answer(&self, ask: Ask, lines: Vec<Vec<u8>>) {
        let text = |line: &[u8]| String::from_utf8_lossy(line).into_owned();
        match ask {
            Ask::Nothing => {}
            Ask::Persists => self.state.lock().persists = lines.first().is_some_and(|l| l == b"1"),
            Ask::Windows => {
                let layouts = lines.iter().filter_map(|line| {
                    let line = text(line);
                    let (window, layout) = line.split_once(' ')?;
                    Some((
                        window.strip_prefix('@')?.parse().ok()?,
                        Layout::parse(layout)?,
                    ))
                });
                for (window, layout) in layouts {
                    // Control mode sends an attached session's screens no output.
                    let ids: Vec<PaneId> = layout.panes().iter().map(|(id, _)| *id).collect();
                    self.layout(window, &layout);
                    ids.into_iter().for_each(|id| self.redraw(id));
                }
            }
            Ask::Panes => {
                // Whether tmux still holds all of the pane's history: the view may keep more.
                let mut recorded = String::new();
                let (panes, whole): (Vec<PaneInfo>, Vec<bool>) = lines
                    .iter()
                    .filter_map(|line| {
                        let line = text(line);
                        // Status and signal stay empty until tmux reaps the pane's process,
                        // which can be after it lists the pane dead.
                        let mut fields = line.splitn(13, ' ');
                        let id = fields.next()?.strip_prefix('%')?.parse().ok()?;
                        let dead = fields.next()? == "1";
                        let status = fields.next()?.parse().ok();
                        let signaled = !fields.next()?.is_empty();
                        let history: usize = fields.next()?.parse().ok()?;
                        let limit: usize = fields.next()?.parse().ok()?;
                        let cols = fields.next()?.parse().ok()?;
                        let rows = fields.next()?.parse().ok()?;
                        // Claude Code starts each teammate with `failed`, which drops a clean
                        // exit unseen, and gives the lead's window a border row.
                        if fields.next()? != "on" {
                            self.send(&format!("set-option -p -t %{id} remain-on-exit on"));
                        }
                        if fields.next()? != "off" {
                            self.send(&format!("set-option -w -t %{id} pane-border-status off"));
                        }
                        let asks = fields.next()? == "needs-input";
                        fields.next()?.clone_into(&mut recorded);
                        let (title, command) =
                            fields.next().unwrap_or_default().split_once('\t')?;
                        let info = PaneInfo {
                            id,
                            name: pane_name(title, command),
                            asks,
                            dead,
                            exit: (dead && (status.is_some() || signaled)).then_some(status),
                            size: (cols, rows),
                        };
                        Some((info, history < limit))
                    })
                    .unzip();
                let mut state = self.state.lock();
                state.exits = recorded_exits(&recorded);
                // A pane tmux no longer lists has gone: a layout change only says which window
                // holds it.
                state.panes.retain(|id, pane| {
                    let listed = panes.iter().any(|p| p.id == *id);
                    if !listed {
                        pane.inbox.lock().close();
                    }
                    listed
                });
                for info in &panes {
                    if let Some(pane) = state.panes.get_mut(&info.id) {
                        pane.asks = info.asks;
                    }
                }
                // A pane that dies within milliseconds of starting (`echo boom; exit 3`) can lose
                // its output on the way to a control client, though not from tmux's screen. Only
                // a pane tmux holds whole is redrawn: the view's own scrollback is longer.
                // ponytail: a burst right before a crash can also be lost by tmux 3.4 itself, with
                // a control client attached; nothing to recover then.
                for (pane, whole) in panes.iter().zip(whole).filter(|(p, _)| p.exit.is_some()) {
                    if let Some(entry) = state.panes.get_mut(&pane.id)
                        && !std::mem::replace(&mut entry.recovered, true)
                        && whole
                    {
                        let id = pane.id;
                        self.ask(
                            &format!("capture-pane -p -e -S - -t %{id}"),
                            Ask::Recover(id),
                        );
                    }
                }
                self.change(&mut state, Change::Panes(panes));
            }
            Ask::Capture(id) => {
                if let Some(pane) = self.state.lock().panes.get_mut(&id) {
                    pane.capture = lines;
                }
            }
            Ask::Recover(id) => {
                if let Some(pane) = self.state.lock().panes.get(&id) {
                    pane.inbox.lock().push(&recovered(lines));
                }
            }
            Ask::Cursor(id) => {
                let cursor = lines.first().map(|l| text(l)).unwrap_or_default();
                let mut xy = cursor.split(' ').filter_map(|n| n.parse::<u16>().ok());
                let (x, y) = (xy.next().unwrap_or(0), xy.next().unwrap_or(0));
                if let Some(pane) = self.state.lock().panes.get_mut(&id) {
                    let screen = std::mem::take(&mut pane.capture);
                    pane.inbox.lock().push(&repaint(&screen, x, y));
                }
            }
        }
    }
}

/// The panes of `window`'s new layout `ids` to break out: all but the one it kept, else its first,
/// and but those already on their way out, which is where they are noted.
fn strays(
    windows: &mut HashMap<WindowId, PaneId>,
    breaking: &mut Vec<PaneId>,
    window: WindowId,
    ids: &[PaneId],
) -> Vec<PaneId> {
    let had = windows.get(&window).filter(|id| ids.contains(id));
    let Some(&kept) = had.or(ids.first()) else {
        return Vec::new();
    };
    windows.insert(window, kept);
    breaking.retain(|id| *id != kept);
    let strays: Vec<PaneId> = ids
        .iter()
        .copied()
        .filter(|id| *id != kept && !breaking.contains(id))
        .collect();
    breaking.extend(&strays);
    strays
}

/// Bytes that redraw a dead pane, minus the blank rows and the "Pane is dead" line tmux adds
/// below its output.
fn recovered(mut lines: Vec<Vec<u8>>) -> Vec<u8> {
    let blank = |line: &Vec<u8>| line.iter().all(u8::is_ascii_whitespace);
    while lines.last().is_some_and(blank) {
        lines.pop();
    }
    if lines.last().is_some_and(|l| l.starts_with(b"Pane is dead")) {
        lines.pop();
    }
    while lines.last().is_some_and(blank) {
        lines.pop();
    }
    // CAN drops a half sequence; then leave the alternate screen and wipe screen and history.
    let mut out = b"\x18\x1b[0m\x1b[?1049l\x1b[H\x1b[2J\x1b[3J".to_vec();
    for line in lines {
        out.extend_from_slice(&line);
        out.extend_from_slice(b"\x1b[0m\r\n");
    }
    out
}

fn repaint(lines: &[Vec<u8>], x: u16, y: u16) -> Vec<u8> {
    // CAN drops any escape sequence the pause cut in half.
    let mut out = b"\x18\x1b[0m\x1b[H\x1b[2J".to_vec();
    for (row, line) in lines.iter().enumerate() {
        let _ = write!(out, "\x1b[{};1H", row + 1);
        out.extend_from_slice(line);
        out.extend_from_slice(b"\x1b[0m");
    }
    let _ = write!(out, "\x1b[{};{}H", y + 1, x + 1);
    out
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod live;
