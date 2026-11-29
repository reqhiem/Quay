use std::ops::Range;

use alacritty_terminal::{
    Term,
    grid::Dimensions,
    index::{Column, Line, Point as GridPoint},
    term::cell::{Cell, Flags, Hyperlink},
};

const MAX_WRAP_LINES: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HoveredLink {
    pub(super) url: String,
    span: LinkSpan,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LinkSpan {
    Osc8(Hyperlink),
    Rows(Vec<(Line, Range<usize>)>),
}

impl HoveredLink {
    pub(super) fn contains(&self, point: GridPoint, cell: &Cell) -> bool {
        match &self.span {
            LinkSpan::Osc8(target) => cell.hyperlink().as_ref() == Some(target),
            LinkSpan::Rows(rows) => rows
                .iter()
                .any(|(line, cols)| *line == point.line && cols.contains(&point.column.0)),
        }
    }
}

pub(super) fn is_allowed_scheme(url: &str) -> bool {
    if url.chars().any(char::is_control) {
        return false;
    }
    ["https://", "http://", "mailto:"]
        .into_iter()
        .any(|prefix| {
            url.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
                && url[prefix.len()..].chars().any(|c| !c.is_whitespace())
        })
}

pub(super) fn link_at<T>(term: &Term<T>, point: GridPoint) -> Option<HoveredLink> {
    let cols = term.columns();
    if cols == 0
        || point.line < term.topmost_line()
        || point.line > term.bottommost_line()
        || point.column.0 >= cols
    {
        return None;
    }

    let grid = term.grid();
    let clicked = &grid[point];
    if clicked.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        return None;
    }
    let target = if clicked.flags.contains(Flags::WIDE_CHAR_SPACER) && point.column.0 > 0 {
        GridPoint::new(point.line, Column(point.column.0 - 1))
    } else {
        point
    };

    if let Some(hyperlink) = grid[target].hyperlink() {
        return is_allowed_scheme(hyperlink.uri()).then(|| HoveredLink {
            url: hyperlink.uri().to_owned(),
            span: LinkSpan::Osc8(hyperlink),
        });
    }

    let wraps = |line: Line| grid[line][Column(cols - 1)].flags.contains(Flags::WRAPLINE);
    let topmost = term.topmost_line();
    let bottommost = term.bottommost_line();

    let mut start = target.line;
    let mut back = 0;
    while start > topmost && back < MAX_WRAP_LINES && wraps(start - 1) {
        start -= 1;
        back += 1;
    }

    let mut end = target.line;
    let mut forward = 0;
    while end < bottommost && forward < MAX_WRAP_LINES && wraps(end) {
        end += 1;
        forward += 1;
    }

    let mut text = String::new();
    let mut cells = Vec::new();
    let mut target_byte = None;
    for line_num in start.0..=end.0 {
        let line = Line(line_num);
        let row = &grid[line];
        for col in 0..cols {
            let cell = &row[Column(col)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let p = GridPoint::new(line, Column(col));
            let byte_offset = text.len();
            if p == target {
                target_byte = Some(byte_offset);
            }
            let ch = match cell.c {
                '\t' | '\0' => ' ',
                c => c,
            };
            text.push(ch);
            cells.push((byte_offset, p));
        }
    }

    let target_byte = target_byte?;
    let (range, url) = extract_urls(&text)
        .into_iter()
        .find(|(range, _)| range.contains(&target_byte))?;

    let mut rows: Vec<(Line, Range<usize>)> = Vec::new();
    for &(byte_offset, p) in &cells {
        if byte_offset < range.start || byte_offset >= range.end {
            continue;
        }
        let col_end = p.column.0 + 1 + usize::from(grid[p].flags.contains(Flags::WIDE_CHAR));
        match rows.last_mut() {
            Some((line, span)) if *line == p.line && span.end == p.column.0 => {
                span.end = col_end;
            }
            _ => rows.push((p.line, p.column.0..col_end)),
        }
    }

    Some(HoveredLink {
        url: url.to_owned(),
        span: LinkSpan::Rows(rows),
    })
}

pub(super) fn extract_urls(text: &str) -> Vec<(Range<usize>, &str)> {
    let mut urls = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let Some((rel, scheme_len)) = find_scheme_start(rest) else {
            break;
        };
        let start = i + rel;
        let prev_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        if !prev_ok {
            i = start + scheme_len;
            continue;
        }
        let mut end = start + scheme_len;
        for (off, ch) in text[end..].char_indices() {
            if !is_url_char(ch) {
                break;
            }
            end = start + scheme_len + off + ch.len_utf8();
        }
        let trimmed = trim_trailing_punctuation(&text[start..end]);
        if trimmed.len() > scheme_len
            && trimmed[scheme_len..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '[')
        {
            urls.push((start..start + trimmed.len(), trimmed));
        }
        i = end.max(start + scheme_len);
    }
    urls
}

fn find_scheme_start(text: &str) -> Option<(usize, usize)> {
    for (idx, &b) in text.as_bytes().iter().enumerate() {
        if !matches!(b, b'h' | b'H') {
            continue;
        }
        if text
            .get(idx..idx + 8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
        {
            return Some((idx, 8));
        }
        if text
            .get(idx..idx + 7)
            .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        {
            return Some((idx, 7));
        }
    }
    None
}

fn is_url_char(ch: char) -> bool {
    !ch.is_whitespace()
        && !ch.is_control()
        && !matches!(ch, '<' | '>' | '"' | '`' | '\\' | '|')
        && !('\u{2500}'..='\u{257f}').contains(&ch)
}

fn trim_trailing_punctuation(mut url: &str) -> &str {
    let count = |s: &str, needle: char| s.bytes().filter(|&b| b == needle as u8).count();
    while let Some(last) = url.chars().next_back() {
        let strip = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '"' | '…' | '*' => true,
            ')' => count(url, ')') > count(url, '('),
            ']' => count(url, ']') > count(url, '['),
            '}' => count(url, '}') > count(url, '{'),
            _ => false,
        };
        if !strip {
            break;
        }
        url = &url[..url.len() - last.len_utf8()];
    }
    url
}
