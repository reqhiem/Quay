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
mod tests;

/// Runs real control clients against throwaway servers on sockets of their own.
#[cfg(test)]
mod live;
