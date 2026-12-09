use std::fmt::Write as _;

use super::{Layout, PaneId, WindowId, layout::number};

#[derive(Debug, PartialEq)]
pub enum Event {
    Output(PaneId, Vec<u8>),
    LayoutChange(WindowId, Layout),
    /// A window closed, and with it its last pane, which no layout change announces.
    WindowClose,
    /// tmux stopped sending a pane's output; what the pane writes meanwhile is dropped.
    Pause(PaneId),
    Continue(PaneId),
    /// This client's command began replying.
    Begin,
    /// `ours` when this client sent the command.
    Reply {
        ours: bool,
        ok: bool,
        lines: Vec<Vec<u8>>,
    },
    SubscriptionChanged,
    Exit,
    Other,
}

#[derive(Default)]
pub struct Parser {
    /// The open reply: its `%begin` arguments, whether it is ours, and its lines so far.
    reply: Option<(Vec<u8>, bool, Vec<Vec<u8>>)>,
    /// The open reply is captured screen text, in which no line is a notification.
    pub screen: bool,
}

impl Parser {
    pub fn line(&mut self, line: &[u8]) -> Option<Event> {
        // `refresh-client -A` reports these inside its own reply.
        if !self.screen {
            if let Some(rest) = line.strip_prefix(b"%pause ") {
                return Some(Event::Pause(pane_id(rest)?.0));
            }
            if let Some(rest) = line.strip_prefix(b"%continue ") {
                return Some(Event::Continue(pane_id(rest)?.0));
            }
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
                self.screen = false;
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
            return ours.then_some(Event::Begin);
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
            let mut words = std::str::from_utf8(rest).ok()?.split(' ');
            let window = words.next()?.strip_prefix('@')?.parse().ok()?;
            return Some(Event::LayoutChange(window, Layout::parse(words.next()?)?));
        }
        if line.starts_with(b"%window-close ") || line.starts_with(b"%unlinked-window-close ") {
            return Some(Event::WindowClose);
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

pub(super) fn pane_id(s: &[u8]) -> Option<(PaneId, &[u8])> {
    number(s.strip_prefix(b"%")?)
}

/// Control mode writes bytes below 32 and `\` as `\ooo`; everything else, UTF-8 included, is raw.
pub(super) fn unescape(data: &[u8]) -> Vec<u8> {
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

pub fn send_keys(pane: PaneId, bytes: &[u8]) -> String {
    let mut cmd = format!("send-keys -t %{pane} -H");
    for b in bytes {
        let _ = write!(cmd, " {b:02x}");
    }
    cmd
}
