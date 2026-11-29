//! tmux control mode (`tmux -C`) for the Teams view: a client on plain pipes, the parser for
//! its notifications and replies, and layout strings.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::future::poll_fn;
use std::io::{self, BufRead, BufReader, Write as _};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::task::{Poll, Waker};

use alacritty_terminal::sync::FairMutex;

use crate::terminal::{INBOX_LIMIT, INHERITED, Inbox};

pub type PaneId = u32;

#[derive(Debug, PartialEq)]
pub enum Event {
    Output(PaneId, Vec<u8>),
    LayoutChange(Layout),
    /// tmux stopped sending a pane's output; what the pane writes meanwhile is dropped.
    Pause(PaneId),
    Continue(PaneId),
    /// A command's reply. `ours` when this client sent the command.
    Reply {
        ours: bool,
        ok: bool,
        lines: Vec<Vec<u8>>,
    },
    SubscriptionChanged,
    Exit,
    /// A notification the view doesn't use (`%window-pane-changed`, `%session-changed`, ...).
    Other,
}

/// Splits the control stream into events, collecting command replies between `%begin` and `%end`.
#[derive(Default)]
pub struct Parser {
    /// The open reply: its `%begin` arguments, whether it is ours, and its lines so far.
    reply: Option<(Vec<u8>, bool, Vec<Vec<u8>>)>,
}

impl Parser {
    pub fn line(&mut self, line: &[u8]) -> Option<Event> {
        // `refresh-client -A` reports these inside its own reply.
        if let Some(rest) = line.strip_prefix(b"%pause ") {
            return Some(Event::Pause(pane_id(rest)?.0));
        }
        if let Some(rest) = line.strip_prefix(b"%continue ") {
            return Some(Event::Continue(pane_id(rest)?.0));
        }
        if let Some((args, _, lines)) = &mut self.reply {
            // Only the %end or %error repeating %begin's arguments closes it, so captured screen
            // text that looks like one can't.
            let end = match (line.strip_prefix(b"%end "), line.strip_prefix(b"%error ")) {
                (Some(rest), _) => Some((rest, true)),
                (_, Some(rest)) => Some((rest, false)),
                _ => None,
            };
            if let Some((rest, ok)) = end
                && rest == args.as_slice()
            {
                let (_, ours, lines) = self.reply.take()?;
                return Some(Event::Reply { ours, ok, lines });
            }
            lines.push(line.to_vec());
            return None;
        }
        if let Some(args) = line.strip_prefix(b"%begin ") {
            // `%begin time number flags`: flag 1 marks a command this client sent.
            let flags = args.rsplit(|&b| b == b' ').next().and_then(number);
            let ours = flags.is_some_and(|(flags, _)| flags & 1 == 1);
            self.reply = Some((args.to_vec(), ours, Vec::new()));
            return None;
        }
        if let Some(rest) = line.strip_prefix(b"%output ") {
            let (pane, data) = pane_id(rest)?;
            return Some(Event::Output(pane, unescape(data.strip_prefix(b" ")?)));
        }
        if let Some(rest) = line.strip_prefix(b"%extended-output ") {
            // `%extended-output %N age ... : data`
            let (pane, rest) = pane_id(rest)?;
            let colon = rest.windows(3).position(|w| w == b" : ")?;
            return Some(Event::Output(pane, unescape(&rest[colon + 3..])));
        }
        if let Some(rest) = line.strip_prefix(b"%layout-change ") {
            let rest = std::str::from_utf8(rest).ok()?;
            return Some(Event::LayoutChange(Layout::parse(rest.split(' ').nth(1)?)?));
        }
        if line.starts_with(b"%subscription-changed ") {
            return Some(Event::SubscriptionChanged);
        }
        if line.starts_with(b"%exit") {
            return Some(Event::Exit);
        }
        Some(Event::Other)
    }
}

/// `%N` and what follows it.
fn pane_id(s: &[u8]) -> Option<(PaneId, &[u8])> {
    number(s.strip_prefix(b"%")?)
}

/// Control mode writes bytes below 32 and `\` as `\ooo`; everything else, UTF-8 included, is raw.
fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let octal = data
            .get(i + 1..i + 4)
            .filter(|d| d.iter().all(|b| (b'0'..=b'7').contains(b)));
        match (data[i], octal) {
            (b'\\', Some(d)) => {
                out.push((d[0] - b'0') * 64 + (d[1] - b'0') * 8 + (d[2] - b'0'));
                i += 4;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

/// `send-keys` arguments that type `bytes` literally into `pane`.
pub fn send_keys(pane: PaneId, bytes: &[u8]) -> String {
    let mut cmd = format!("send-keys -t %{pane} -H");
    for b in bytes {
        let _ = write!(cmd, " {b:02x}");
    }
    cmd
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub width: u16,
    pub height: u16,
    pub x: u16,
    pub y: u16,
}

#[derive(Debug, PartialEq)]
pub enum Layout {
    Pane(Rect, PaneId),
    /// Children side by side (`{}` in tmux's syntax).
    Row(Rect, Vec<Layout>),
    /// Children stacked (`[]`).
    Column(Rect, Vec<Layout>),
}

impl Layout {
    /// Parses `csum,WxH,X,Y{...}` as found in `%layout-change` and `#{window_layout}`.
    pub fn parse(s: &str) -> Option<Layout> {
        let (_checksum, body) = s.split_once(',')?;
        let (layout, rest) = parse_node(body.as_bytes())?;
        rest.is_empty().then_some(layout)
    }

    /// The whole window's rectangle.
    pub fn rect(&self) -> Rect {
        match self {
            Layout::Pane(rect, _) | Layout::Row(rect, _) | Layout::Column(rect, _) => *rect,
        }
    }

    pub fn panes(&self) -> Vec<(PaneId, Rect)> {
        match self {
            Layout::Pane(rect, id) => vec![(*id, *rect)],
            Layout::Row(_, children) | Layout::Column(_, children) => {
                children.iter().flat_map(Layout::panes).collect()
            }
        }
    }

    /// The string `select-layout` takes, checksum included. tmux assigns panes to the leaves in
    /// window order and ignores the ids, so leaves must already be in that order.
    pub fn to_tmux(&self) -> String {
        let mut body = String::new();
        write_node(self, &mut body);
        format!("{:04x},{body}", checksum(&body))
    }
}

fn parse_node(s: &[u8]) -> Option<(Layout, &[u8])> {
    let (width, s) = number(s)?;
    let s = s.strip_prefix(b"x")?;
    let (height, s) = number(s)?;
    let s = s.strip_prefix(b",")?;
    let (x, s) = number(s)?;
    let s = s.strip_prefix(b",")?;
    let (y, s) = number(s)?;
    let rect = Rect {
        width: width.try_into().ok()?,
        height: height.try_into().ok()?,
        x: x.try_into().ok()?,
        y: y.try_into().ok()?,
    };
    match s.first() {
        Some(b',') => {
            let (id, s) = number(&s[1..])?;
            Some((Layout::Pane(rect, id), s))
        }
        Some(&open @ (b'{' | b'[')) => {
            let close = if open == b'{' { b'}' } else { b']' };
            let mut children = Vec::new();
            let mut s = &s[1..];
            loop {
                let (child, rest) = parse_node(s)?;
                children.push(child);
                match rest.first()? {
                    b',' => s = &rest[1..],
                    &c if c == close => {
                        s = &rest[1..];
                        break;
                    }
                    _ => return None,
                }
            }
            let layout = if open == b'{' {
                Layout::Row(rect, children)
            } else {
                Layout::Column(rect, children)
            };
            Some((layout, s))
        }
        _ => None,
    }
}

fn number(s: &[u8]) -> Option<(u32, &[u8])> {
    let end = s
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(s.len());
    let n = std::str::from_utf8(&s[..end]).ok()?.parse().ok()?;
    Some((n, &s[end..]))
}

fn write_node(layout: &Layout, out: &mut String) {
    let (rect, children, open, close) = match layout {
        Layout::Pane(r, id) => {
            let _ = write!(out, "{}x{},{},{},{id}", r.width, r.height, r.x, r.y);
            return;
        }
        Layout::Row(r, c) => (r, c, '{', '}'),
        Layout::Column(r, c) => (r, c, '[', ']'),
    };
    let _ = write!(
        out,
        "{}x{},{},{}{open}",
        rect.width, rect.height, rect.x, rect.y
    );
    for (i, child) in children.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_node(child, out);
    }
    out.push(close);
}

/// tmux's layout checksum (layout_checksum in layout-custom.c).
fn checksum(body: &str) -> u16 {
    body.bytes()
        .fold(0u16, |c, b| c.rotate_right(1).wrapping_add(b.into()))
}

/// The lead pane `lead_cols` x `rows` in a column on the left, teammates in a grid on the right:
/// `grid` holds each grid row's height and its panes' widths, top to bottom. tmux rejects sizes
/// that don't add up, so the heights plus 1-cell borders must make `rows`, and every grid row's
/// widths plus borders the same width. `panes` is in window order, lead first; `None` when their
/// count doesn't match.
pub fn lead_and_grid(
    panes: &[PaneId],
    lead_cols: u16,
    rows: u16,
    grid: &[(u16, Vec<u16>)],
) -> Option<Layout> {
    let rect = |width, height, x, y| Rect {
        width,
        height,
        x,
        y,
    };
    let (&lead, mates) = panes.split_first()?;
    let lead_pane = Layout::Pane(rect(lead_cols, rows, 0, 0), lead);
    let Some((_, first)) = grid.first() else {
        return mates.is_empty().then_some(lead_pane);
    };
    let grid_x = lead_cols + 1;
    let grid_w = first.iter().sum::<u16>() + first.len() as u16 - 1;
    let mut mates = mates.iter();
    let mut y = 0;
    let mut column = Vec::new();
    for (height, widths) in grid {
        let mut x = grid_x;
        let mut row = Vec::new();
        for &width in widths {
            row.push(Layout::Pane(rect(width, *height, x, y), *mates.next()?));
            x += width + 1;
        }
        column.push(collapse(Layout::Row, rect(grid_w, *height, grid_x, y), row));
        y += height + 1;
    }
    let grid = collapse(Layout::Column, rect(grid_w, rows, grid_x, 0), column);
    let window = rect(grid_x + grid_w, rows, 0, 0);
    (mates.len() == 0).then(|| Layout::Row(window, vec![lead_pane, grid]))
}

/// A container of one child is that child.
fn collapse(
    container: fn(Rect, Vec<Layout>) -> Layout,
    rect: Rect,
    mut children: Vec<Layout>,
) -> Layout {
    if children.len() == 1 {
        children.remove(0)
    } else {
        container(rect, children)
    }
}

/// What to do with a command's reply. Replies come back in the order the commands went out.
#[derive(Clone, Copy)]
enum Ask {
    Nothing,
    Layout,
    Panes,
    Capture(PaneId),
    Cursor(PaneId),
    /// A dead pane's whole history and screen.
    Recover(PaneId),
}

/// A pane as `list-panes` shows it.
#[derive(Debug, PartialEq)]
pub struct PaneInfo {
    pub id: PaneId,
    /// The teammate's `--agent-name`, else its title: Claude titles a pane with its task.
    pub name: String,
    /// A Claude Code hook said the pane waits on the user, who hasn't typed in it since.
    pub asks: bool,
    /// `Some` once the program exited, with its exit code unless a signal killed it.
    pub exit: Option<Option<i32>>,
}

/// What the view learns from the client.
#[derive(Debug)]
pub enum Change {
    /// tmux confirmed the window's layout.
    Layout(Layout),
    /// The panes in window order, the lead first.
    Panes(Vec<PaneInfo>),
    /// The client ended: the session is gone or tmux failed.
    Exit,
}

const LIST_PANES: &str = "list-panes -F '#{pane_id} #{pane_dead} #{pane_dead_status} #{history_size} #{history_limit} #{@quay_state} #{pane_title}\t#{pane_start_command}'";

/// What a pane's header calls it: the `--agent-name` Claude Code started it with, else its title
/// minus the status glyph Claude puts in front.
fn pane_name(title: &str, command: &str) -> String {
    let mut words = command.split_whitespace();
    let named = words.find(|w| *w == "--agent-name").and(words.next());
    match named.map(|w| w.trim_matches(['"', '\''])) {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => title
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .to_owned(),
    }
}

struct Pane {
    inbox: Arc<FairMutex<Inbox>>,
    paused: bool,
    /// The dead pane was looked at once: redrawn from tmux's own screen if that was whole.
    recovered: bool,
    /// The screen captured after a pause, waiting for the cursor position.
    capture: Vec<Vec<u8>>,
    /// [`PaneInfo::asks`] as last listed.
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

/// One `tmux -C` client on plain pipes, the only client of its session. Pane output goes to
/// per-pane inboxes, read by `TerminalView`s; layouts and pane lists come from [`changes`].
/// Dropping it ends the session.
///
/// [`changes`]: ControlClient::changes
pub struct ControlClient(Arc<Shared>);

impl ControlClient {
    /// Starts `command`, a tmux invocation ending in `-C new-session ...`.
    pub fn spawn(mut command: Command) -> io::Result<Self> {
        for var in INHERITED {
            command.env_remove(var);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::Error::other("tmux has no pipes"));
        };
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
        std::thread::spawn(move || reader.read(stdout, child));
        // Ends the session with its last client, so a Quay that quits or dies doesn't leave a team
        // running. ponytail: tmux 3.4 segfaults the whole server when this fires for a client
        // that died with its output pipe full (a crash mid-flood); revisit if that bites.
        shared.send("set-option destroy-unattached on");
        // tmux pauses a pane this far behind instead of buffering its output without bound.
        shared.send("refresh-client -f pause-after=5");
        // A pane that exits stays, dead, so its exit code can show; closing it is up to the user.
        shared.send("set-option -w remain-on-exit on");
        // A notification whenever a pane's title or hook state changes or it dies. Per pane
        // (`%*`): tmux 3.5 evaluates a `#{P:...}` loop in a session subscription to nothing.
        shared.send("refresh-client -B 'panes:%*:#{pane_title}#{pane_dead}#{@quay_state}'");
        // The first pane may never see a %layout-change, and pane ids are server-wide.
        shared.ask("display-message -p '#{window_layout}'", Ask::Layout);
        Ok(Self(shared))
    }

    /// Where `pane`'s output arrives.
    pub fn inbox(&self, pane: PaneId) -> Arc<FairMutex<Inbox>> {
        let mut state = self.0.state.lock();
        Arc::clone(&state.panes.entry(pane).or_default().inbox)
    }

    /// A sink that types bytes into `pane`.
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

    /// Declares the client's size in cells; tmux fits the window to it.
    pub fn resize(&self, cols: u16, rows: u16) {
        self.0.send(&format!("refresh-client -C {cols}x{rows}"));
    }

    /// Closes `pane`, dead or alive.
    pub fn kill_pane(&self, pane: PaneId) {
        self.0.send(&format!("kill-pane -t %{pane}"));
    }

    pub fn select_layout(&self, layout: &Layout) {
        self.0
            .send(&format!("select-layout '{}'", layout.to_tmux()));
    }

    /// Waits for what changed since the last call.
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
        self.0.send("kill-session");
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

    /// Drains tmux's stdout until it closes, whether or not anyone still listens.
    fn read(self: Arc<Self>, stdout: ChildStdout, mut child: Child) {
        let mut parser = Parser::default();
        for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
            match parser.line(&line) {
                Some(Event::Output(pane, bytes)) => self.output(pane, &bytes),
                Some(Event::LayoutChange(layout)) => self.layout(layout),
                Some(Event::Pause(pane)) => self.paused(pane),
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
        let mut state = self.state.lock();
        for pane in state.panes.values() {
            pane.inbox.lock().close();
        }
        self.change(&mut state, Change::Exit);
        drop(state);
        let _ = child.wait();
    }

    fn output(&self, id: PaneId, bytes: &[u8]) {
        let mut state = self.state.lock();
        let pane = state.panes.entry(id).or_default();
        let mut inbox = pane.inbox.lock();
        inbox.push(bytes);
        // The view fell this far behind: tmux holds the pane until it has caught up.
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
        // What the pane wrote while paused is gone: redraw it from what tmux shows now.
        self.ask(&format!("capture-pane -p -e -t %{id}"), Ask::Capture(id));
        let cursor = format!("display-message -p -t %{id} '#{{cursor_x}} #{{cursor_y}}'");
        self.ask(&cursor, Ask::Cursor(id));
    }

    fn layout(&self, layout: Layout) {
        let ids: Vec<PaneId> = layout.panes().iter().map(|(id, _)| *id).collect();
        let mut state = self.state.lock();
        // A pane gone from the layout has exited.
        state.panes.retain(|id, pane| {
            let alive = ids.contains(id);
            if !alive {
                pane.inbox.lock().close();
            }
            alive
        });
        for id in &ids {
            state.panes.entry(*id).or_default();
        }
        self.change(&mut state, Change::Layout(layout));
        drop(state);
        self.ask(LIST_PANES, Ask::Panes);
    }

    fn answer(&self, ask: Ask, lines: Vec<Vec<u8>>) {
        let text = |line: &[u8]| String::from_utf8_lossy(line).into_owned();
        match ask {
            Ask::Nothing => {}
            Ask::Layout => {
                if let Some(layout) = lines.first().and_then(|l| Layout::parse(&text(l))) {
                    self.layout(layout);
                }
            }
            Ask::Panes => {
                // Whether tmux still holds all of the pane's history: the view may keep more.
                let (panes, whole): (Vec<PaneInfo>, Vec<bool>) = lines
                    .iter()
                    .filter_map(|line| {
                        let line = text(line);
                        // The status is empty while the pane lives or after a signal.
                        let mut fields = line.splitn(7, ' ');
                        let id = fields.next()?.strip_prefix('%')?.parse().ok()?;
                        let dead = fields.next()? == "1";
                        let status = fields.next()?.parse().ok();
                        let history: usize = fields.next()?.parse().ok()?;
                        let limit: usize = fields.next()?.parse().ok()?;
                        let asks = fields.next()? == "needs-input";
                        let (title, command) =
                            fields.next().unwrap_or_default().split_once('\t')?;
                        let info = PaneInfo {
                            id,
                            name: pane_name(title, command),
                            asks,
                            exit: dead.then_some(status),
                        };
                        Some((info, history < limit))
                    })
                    .unzip();
                let mut state = self.state.lock();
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

/// Bytes that redraw a dead pane from what `capture-pane -S -` showed of it, history included,
/// minus the blank rows and the "Pane is dead" line tmux adds below its output.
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

/// Bytes that redraw a screen from `capture-pane -e` lines and put the cursor back at `x`, `y`.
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
mod tests {
    use super::*;

    #[test]
    fn pane_name_should_prefer_the_agent_name_over_the_title() {
        let command = "claude --agent-id a@t --agent-name helper --agent-color blue";
        assert_eq!(pane_name("✳ general-purpose", command), "helper");
        assert_eq!(pane_name("✳ general-purpose", "sh"), "general-purpose");
    }

    #[test]
    fn recovered_text_drops_tmuxs_dead_line_and_blank_rows() {
        let lines = ["boom", "", "Pane is dead (status 3, Sun)", ""];
        let lines = lines.iter().map(|l| l.as_bytes().to_vec()).collect();
        let drawn = recovered(lines);
        assert!(drawn.ends_with(b"boom\x1b[0m\r\n"), "{drawn:?}");
    }

    #[test]
    fn output_is_unescaped_and_replies_are_collected() {
        let mut p = Parser::default();
        assert_eq!(p.line(b"%begin 1 2 1"), None);
        assert_eq!(p.line(b"%output %9 looks like output"), None);
        assert_eq!(p.line(b"%end 1 3 1"), None, "another block's end is text");
        assert_eq!(
            p.line(b"%end 1 2 1"),
            Some(Event::Reply {
                ours: true,
                ok: true,
                lines: vec![
                    b"%output %9 looks like output".to_vec(),
                    b"%end 1 3 1".to_vec()
                ],
            })
        );
        assert_eq!(p.line(b"%begin 5 6 0"), None);
        assert_eq!(
            p.line(b"%error 5 6 0"),
            Some(Event::Reply {
                ours: false,
                ok: false,
                lines: vec![],
            })
        );
        assert_eq!(
            p.line(b"%output %3 hol\xc3\xa1\\015\\012\\134"),
            Some(Event::Output(3, b"hol\xc3\xa1\r\n\\".to_vec()))
        );
    }

    #[test]
    fn extended_output_and_flow_notifications_parse() {
        let mut p = Parser::default();
        assert_eq!(
            p.line(b"%extended-output %4 15 : a : b\\015"),
            Some(Event::Output(4, b"a : b\r".to_vec()))
        );
        assert_eq!(p.line(b"%begin 1 7 1"), None);
        assert_eq!(
            p.line(b"%pause %4"),
            Some(Event::Pause(4)),
            "inside its reply"
        );
        assert!(matches!(p.line(b"%end 1 7 1"), Some(Event::Reply { .. })));
        assert_eq!(p.line(b"%continue %4"), Some(Event::Continue(4)));
        assert_eq!(
            p.line(b"%subscription-changed titles $0 - - - : x"),
            Some(Event::SubscriptionChanged)
        );
    }

    #[test]
    fn layouts_round_trip_with_tmux_checksums() {
        let s = "d099,120x40,0,0{60x40,0,0,0,59x40,61,0[59x20,61,0,1,59x19,61,21{29x19,61,21,2,29x19,91,21,3}]}";
        let layout = Layout::parse(s).expect("parses");
        assert_eq!(layout.to_tmux(), s);
        assert_eq!(layout.panes().len(), 4);
    }

    #[test]
    fn lead_column_and_teammate_grid_tile_the_window() {
        // Three teammates: a 2x2 grid with the bottom pane spanning both columns.
        let grid = [(20, vec![34, 34]), (19, vec![69])];
        let layout = lead_and_grid(&[0, 1, 2, 3], 50, 40, &grid).expect("fits");
        assert_eq!(
            layout.to_tmux(),
            "4f6e,120x40,0,0{50x40,0,0,0,69x40,51,0[69x20,51,0{34x20,51,0,1,34x20,86,0,2},69x19,51,21,3]}"
        );
        assert!(
            lead_and_grid(&[0, 1], 50, 40, &grid).is_none(),
            "too few panes"
        );
        assert_eq!(
            lead_and_grid(&[7], 50, 40, &[]).map(|l| l.rect()),
            Some(Rect {
                width: 50,
                height: 40,
                x: 0,
                y: 0
            })
        );
    }

    #[test]
    fn repaint_clears_then_draws_rows_and_cursor() {
        let bytes = repaint(&[b"a".to_vec(), b"b".to_vec()], 3, 1);
        let mut screen = crate::terminal::Emulator::new(10, 3);
        let _ = screen.feed(b"old\x1b[3");
        let _ = screen.feed(&bytes);
        let _ = screen.feed(b"X");
        assert_eq!(
            screen.text().lines().take(2).collect::<Vec<_>>(),
            ["a         ", "b  X      "]
        );
    }
}

/// Runs real control clients against throwaway servers on sockets of their own.
#[cfg(test)]
mod live {
    use std::future::Future as _;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::terminal::Emulator;

    /// A throwaway tmux server, killed with its socket on drop. A detached session keeps it up
    /// while tests end theirs.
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

        /// A control client on a new session `t` running `argv`; `None` without tmux.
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

    /// `changes()` polled once: what is there, without waiting.
    fn take_changes(client: &ControlClient) -> Vec<Change> {
        let mut changes = std::pin::pin!(client.changes());
        let mut task = std::task::Context::from_waker(Waker::noop());
        match changes.as_mut().poll(&mut task) {
            Poll::Ready(changes) => changes,
            Poll::Pending => Vec::new(),
        }
    }

    /// Feeds each pane's inbox into its emulator, as a view's pump does.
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

    /// Follows layouts and output until `done` holds or 5 s pass; returns the last layout and
    /// pane list seen.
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
                    // Size every emulator from the layout tmux confirms, never from pixels.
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

        // The window follows the declared client size; tmux rescales the custom layout.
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

        // Dropping the client ends its session.
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(3);
        let alive = || {
            server
                .tmux()
                .args(["has-session", "-t", "t"])
                .output()
                .is_ok_and(|o| o.status.success())
        };
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(), "session outlived its client");
        let keep = server.tmux().args(["has-session", "-t", "keep"]).output();
        assert!(
            keep.is_ok_and(|o| o.status.success()),
            "killed another session"
        );
    }

    /// What the Teams view does: declare a client size, then a layout of exactly that size whose
    /// panes are smaller than an even split would make them. tmux must take it as is.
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

    /// tmux passes a pane's bell on in its output, for the emulator to report.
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

    /// A pane whose program exited stays, dead, with the code it exited with.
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
        std::thread::sleep(Duration::from_secs(2));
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
}
