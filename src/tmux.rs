//! Spike: tmux control mode (`tmux -C`) for the Teams view.
//! Parses notifications, octal-unescapes pane output, and reads and writes layout strings.

use std::fmt::Write as _;

pub type PaneId = u32;

#[derive(Debug, PartialEq)]
pub enum Event {
    Output(PaneId, Vec<u8>),
    LayoutChange {
        window: String,
        layout: Layout,
    },
    Exit,
    /// A notification the view doesn't use yet (`%window-pane-changed`, `%session-changed`, ...).
    Other,
}

/// Splits the control stream into events, skipping command replies between `%begin` and `%end`.
#[derive(Default)]
pub struct Parser {
    in_reply: bool,
}

impl Parser {
    pub fn line(&mut self, line: &[u8]) -> Option<Event> {
        if self.in_reply {
            if line.starts_with(b"%end ") || line.starts_with(b"%error ") {
                self.in_reply = false;
            }
            return None;
        }
        if line.starts_with(b"%begin ") {
            self.in_reply = true;
            return None;
        }
        if let Some(rest) = line.strip_prefix(b"%output %") {
            let space = rest.iter().position(|&b| b == b' ')?;
            let pane = std::str::from_utf8(&rest[..space]).ok()?.parse().ok()?;
            return Some(Event::Output(pane, unescape(&rest[space + 1..])));
        }
        if let Some(rest) = line.strip_prefix(b"%layout-change ") {
            let rest = std::str::from_utf8(rest).ok()?;
            let mut fields = rest.split(' ');
            let window = fields.next()?.to_owned();
            let layout = Layout::parse(fields.next()?)?;
            return Some(Event::LayoutChange { window, layout });
        }
        if line.starts_with(b"%exit") {
            return Some(Event::Exit);
        }
        Some(Event::Other)
    }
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

/// Splits `total` cells into `n` parts separated by 1-cell borders, as tmux does.
fn split(total: u16, n: u16) -> Vec<u16> {
    let usable = total - (n - 1);
    (0..n)
        .map(|i| usable / n + u16::from(i < usable % n))
        .collect()
}

/// Lead pane in a full-height column on the left (`lead_cols` wide), teammates in a grid on the
/// right, filled row by row. `panes` is in window order, lead first.
pub fn lead_and_grid(panes: &[PaneId], cols: u16, rows: u16, lead_cols: u16) -> Layout {
    let window = Rect {
        width: cols,
        height: rows,
        x: 0,
        y: 0,
    };
    let (lead, mates) = match panes {
        [] | [_] => return Layout::Pane(window, panes.first().copied().unwrap_or(0)),
        [lead, mates @ ..] => (*lead, mates),
    };
    let grid_x = lead_cols + 1;
    let grid_w = cols - grid_x;
    let n = mates.len() as u16;
    let grid_cols = (1..=n).find(|c| c * c >= n).unwrap_or(1);
    let grid_rows = n.div_ceil(grid_cols);
    let mut mates = mates.iter();
    let mut y = 0;
    let mut grid = Vec::new();
    for height in split(rows, grid_rows) {
        let in_row = (mates.len() as u16).min(grid_cols);
        let mut x = grid_x;
        let mut row = Vec::new();
        for width in split(grid_w, in_row) {
            let rect = Rect {
                width,
                height,
                x,
                y,
            };
            row.push(Layout::Pane(rect, *mates.next().expect("counted")));
            x += width + 1;
        }
        let rect = Rect {
            width: grid_w,
            height,
            x: grid_x,
            y,
        };
        grid.push(if row.len() == 1 {
            row.remove(0)
        } else {
            Layout::Row(rect, row)
        });
        y += height + 1;
    }
    let grid_rect = Rect {
        width: grid_w,
        height: rows,
        x: grid_x,
        y: 0,
    };
    let grid = if grid.len() == 1 {
        grid.remove(0)
    } else {
        Layout::Column(grid_rect, grid)
    };
    let lead = Layout::Pane(
        Rect {
            width: lead_cols,
            height: rows,
            x: 0,
            y: 0,
        },
        lead,
    );
    Layout::Row(window, vec![lead, grid])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_unescaped_and_replies_are_skipped() {
        let mut p = Parser::default();
        assert_eq!(p.line(b"%begin 1 2 0"), None);
        assert_eq!(p.line(b"%output %9 looks like output"), None);
        assert_eq!(p.line(b"%end 1 2 0"), None);
        assert_eq!(
            p.line(b"%output %3 hol\xc3\xa1\\015\\012\\134"),
            Some(Event::Output(3, b"hol\xc3\xa1\r\n\\".to_vec()))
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
        let layout = lead_and_grid(&[0, 1, 2, 3], 120, 40, 50);
        let panes = layout.panes();
        assert_eq!(
            panes[0].1,
            Rect {
                width: 50,
                height: 40,
                x: 0,
                y: 0
            }
        );
        // Three teammates: a 2x2 grid with one cell left empty, so the bottom pane spans it.
        assert_eq!(
            panes[1].1,
            Rect {
                width: 34,
                height: 20,
                x: 51,
                y: 0
            }
        );
        assert_eq!(
            panes[2].1,
            Rect {
                width: 34,
                height: 20,
                x: 86,
                y: 0
            }
        );
        assert_eq!(
            panes[3].1,
            Rect {
                width: 69,
                height: 19,
                x: 51,
                y: 21
            }
        );
        let area: u32 = panes
            .iter()
            .map(|(_, r)| r.width as u32 * r.height as u32)
            .sum();
        let borders = 40 + 69 + 20; // lead|grid column, row border, cell border
        assert_eq!(area + borders, 120 * 40);
    }
}

/// Runs a real control client against a throwaway server on its own socket.
#[cfg(test)]
mod live {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::terminal::Emulator;

    struct Server {
        socket: String,
        client: Child,
        input: ChildStdin,
        events: mpsc::Receiver<Event>,
    }

    impl Server {
        fn tmux(socket: &str) -> Command {
            let mut cmd = Command::new("tmux");
            // Never the team's own servers: a socket of our own, no config, no TMUX inherited.
            cmd.args(["-L", socket, "-f", "/dev/null"])
                .env_remove("TMUX")
                .env_remove("TMUX_PANE");
            cmd
        }

        fn start(cols: u16, rows: u16) -> Option<Server> {
            let socket = format!("quay-spike-{}", std::process::id());
            let mut client = Self::tmux(&socket)
                .args(["-C", "new-session", "-s", "spike"])
                .args(["-x", &cols.to_string(), "-y", &rows.to_string()])
                .arg("sh")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .ok()?;
            let input = client.stdin.take()?;
            let stdout = client.stdout.take()?;
            let (tx, events) = mpsc::channel();
            std::thread::spawn(move || {
                let mut parser = Parser::default();
                for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
                    if let Some(event) = parser.line(&line)
                        && tx.send(event).is_err()
                    {
                        break;
                    }
                }
            });
            Some(Server {
                socket,
                client,
                input,
                events,
            })
        }

        fn send(&mut self, command: &str) {
            writeln!(self.input, "{command}").expect("control client alive");
        }

        /// Feeds output into one emulator per pane until `done` holds or 3 s pass.
        fn pump(
            &self,
            emulators: &mut Vec<(PaneId, Emulator)>,
            done: impl Fn(&[(PaneId, Emulator)]) -> bool,
        ) -> Option<Layout> {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut last_layout = None;
            while Instant::now() < deadline && !done(emulators) {
                let Ok(event) = self.events.recv_timeout(Duration::from_millis(50)) else {
                    continue;
                };
                match event {
                    Event::Output(pane, bytes) => {
                        if let Some((_, e)) = emulators.iter_mut().find(|(p, _)| *p == pane) {
                            // tmux already answered any query; a second reply would reach the program.
                            let _ = e.feed(&bytes);
                        }
                    }
                    Event::LayoutChange { layout, .. } => {
                        // Size every emulator from the layout tmux confirms, never from pixels.
                        let panes = layout.panes();
                        emulators.retain(|(p, _)| panes.iter().any(|(q, _)| q == p));
                        for (pane, rect) in panes {
                            let (cols, rows) = (rect.width.into(), rect.height.into());
                            match emulators.iter_mut().find(|(p, _)| *p == pane) {
                                Some((_, e)) => e.resize(cols, rows),
                                None => emulators.push((pane, Emulator::new(cols, rows))),
                            }
                        }
                        last_layout = Some(layout);
                    }
                    _ => {}
                }
            }
            last_layout
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let path = Self::tmux(&self.socket)
                .args(["display", "-p", "#{socket_path}"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
            let _ = Self::tmux(&self.socket).arg("kill-server").status();
            let _ = self.client.wait();
            if let Ok(path) = path.as_deref()
                && !path.is_empty()
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[test]
    fn control_client_drives_emulators_and_layouts() {
        let Some(mut server) = Server::start(120, 40) else {
            eprintln!("tmux not installed; skipping");
            return;
        };
        server.send("refresh-client -C 120x40");
        let mut emulators = vec![(0, Emulator::new(120, 40))];

        server.send(&send_keys(0, "echo hol\u{e1}-$((40+2))\r".as_bytes()));
        server.pump(&mut emulators, |e| e[0].1.text().contains("holá-42"));
        assert!(
            emulators[0].1.text().contains("holá-42"),
            "{}",
            emulators[0].1.text()
        );

        server.send("split-window -h -t %0 sh");
        server.send("split-window -v -t %1 sh");
        server.send("split-window -h -t %2 sh");
        server.pump(&mut emulators, |e| e.len() == 4);
        assert_eq!(emulators.len(), 4);

        let wanted = lead_and_grid(&[0, 1, 2, 3], 120, 40, 50);
        server.send(&format!("select-layout -t spike '{}'", wanted.to_tmux()));
        let confirmed = server
            .pump(&mut emulators, |_| false)
            .expect("layout confirmed");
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

        server.send(&send_keys(3, b"echo in-pane-three\r"));
        server.pump(&mut emulators, |e| {
            e.iter()
                .any(|(p, e)| *p == 3 && e.text().contains("in-pane-three"))
        });
        let three = &emulators.iter().find(|(p, _)| *p == 3).expect("pane 3").1;
        assert!(three.text().contains("in-pane-three"), "{}", three.text());

        // The window follows the declared client size; tmux rescales the custom layout.
        server.send("refresh-client -C 90x30");
        let shrunk = server
            .pump(&mut emulators, |_| false)
            .expect("resize confirmed");
        assert!(
            shrunk
                .panes()
                .iter()
                .all(|(_, r)| r.x + r.width <= 90 && r.y + r.height <= 30),
            "panes fit the 90x30 client: {:?}",
            shrunk.panes()
        );

        server.send("kill-pane -t %2");
        server.pump(&mut emulators, |e| e.len() == 3);
        assert!(
            emulators.iter().all(|(p, _)| *p != 2),
            "closed pane dropped"
        );
    }
}
