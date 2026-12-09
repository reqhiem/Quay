use super::PaneId;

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
    Row(Rect, Vec<Layout>),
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
}

pub(super) fn parse_node(s: &[u8]) -> Option<(Layout, &[u8])> {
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

pub(super) fn number(s: &[u8]) -> Option<(u32, &[u8])> {
    let end = s
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(s.len());
    let n = std::str::from_utf8(&s[..end]).ok()?.parse().ok()?;
    Some((n, &s[end..]))
}
