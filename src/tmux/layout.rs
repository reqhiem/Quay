use std::fmt::Write as _;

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

pub(super) fn write_node(layout: &Layout, out: &mut String) {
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
pub(super) fn checksum(body: &str) -> u16 {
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
pub(super) fn collapse(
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
