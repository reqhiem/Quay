use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Instant,
};

use alacritty_terminal::{
    Term,
    event::{Event as TermEvent, EventListener},
    grid::Dimensions,
    term::{Config, cell::Flags, test::TermSize},
    vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb},
};
use gpui_kit::*;

use super::links::HoveredLink;
use crate::theme::palette;

pub(crate) struct Emulator {
    pub(super) term: Term<Replies>,
    pub(super) parser: Processor,
    replies: Rc<RefCell<Vec<u8>>>,
    bell: Rc<Cell<bool>>,
    title: Rc<RefCell<Option<String>>>,
}

pub(super) struct Replies {
    bytes: Rc<RefCell<Vec<u8>>>,
    bell: Rc<Cell<bool>>,
    title: Rc<RefCell<Option<String>>>,
}

impl EventListener for Replies {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::PtyWrite(text) => self.bytes.borrow_mut().extend_from_slice(text.as_bytes()),
            TermEvent::Bell => self.bell.set(true),
            TermEvent::Title(title) => *self.title.borrow_mut() = Some(title),
            TermEvent::ResetTitle => *self.title.borrow_mut() = None,
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Style {
    pub(super) fg: Hsla,
    pub(super) bg: Option<Hsla>,
    bold: bool,
    italic: bool,
    pub(super) underline: bool,
}

pub(super) struct Run {
    pub(super) col: usize,
    cells: usize,
    pub(super) text: String,
    pub(super) style: Style,
}

impl Emulator {
    #[cfg(test)]
    pub(crate) fn text(&self) -> String {
        use alacritty_terminal::index::{Column, Line};

        let term = &self.term;
        (0..term.screen_lines() as i32)
            .map(|line| {
                let row = &term.grid()[Line(line)];
                (0..term.columns())
                    .map(|col| row[Column(col)].c)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) fn new(cols: usize, rows: usize) -> Self {
        let (replies, bell, title) = (Rc::default(), Rc::default(), Rc::default());
        let listener = Replies {
            bytes: Rc::clone(&replies),
            bell: Rc::clone(&bell),
            title: Rc::clone(&title),
        };
        Self {
            term: Term::new(Config::default(), &TermSize::new(cols, rows), listener),
            parser: Processor::new(),
            replies,
            bell,
            title,
        }
    }

    /// What the program last set with OSC 0 or 2.
    pub(crate) fn title(&self) -> Option<String> {
        self.title.borrow().clone()
    }

    pub(crate) fn take_bell(&self) -> bool {
        self.bell.take()
    }

    /// The grid size in cells, `(columns, rows)`.
    #[cfg(test)]
    pub(crate) fn size(&self) -> (usize, usize) {
        (self.term.columns(), self.term.screen_lines())
    }

    #[cfg(test)]
    pub(crate) fn resize(&mut self, cols: usize, rows: usize) {
        self.term.resize(TermSize::new(cols, rows));
    }

    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.parser.advance(&mut self.term, bytes);
        // vte holds output back during a synchronized update (ESC[?2026h) until the program
        // ends it. Ending one the program left open is the caller's job, or the screen freezes.
        if self
            .sync_deadline()
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            self.parser.stop_sync(&mut self.term);
        }
        self.replies.take()
    }

    pub(super) fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// The grid as styled runs per row, and where to outline the cursor when it isn't drawn
    /// as a block (the pane is unfocused).
    pub(super) fn frame(
        &self,
        fg: Hsla,
        bg: Hsla,
        selected: Hsla,
        focused: bool,
        hovered: Option<&HoveredLink>,
    ) -> (Vec<Vec<Run>>, Option<(usize, usize)>) {
        let content = self.term.renderable_content();
        let selection = content.selection;
        let cursor = (content.cursor.shape != CursorShape::Hidden).then_some(content.cursor.point);
        let offset = content.display_offset as i32;
        let mut rows: Vec<Vec<Run>> = std::iter::repeat_with(Vec::new)
            .take(self.term.screen_lines())
            .collect();
        let mut hollow = None;
        for cell in content.display_iter {
            let y = (cell.point.line.0 + offset) as usize;
            let Some(row) = rows.get_mut(y) else {
                continue;
            };
            let flags = cell.flags;
            let (mut ink, mut ground) = (color(cell.fg, fg, bg), color(cell.bg, fg, bg));
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut ink, &mut ground);
            }
            if selection.is_some_and(|range| range.contains(cell.point)) {
                ground = selected;
            }
            if Some(cell.point) == cursor {
                if focused {
                    (ink, ground) = (bg, fg);
                } else {
                    hollow = Some((y, cell.point.column.0));
                }
            }
            let style = Style {
                fg: ink,
                bg: (ground != bg).then_some(ground),
                bold: flags.contains(Flags::BOLD),
                italic: flags.contains(Flags::ITALIC),
                underline: flags.intersects(Flags::ALL_UNDERLINES)
                    || hovered.is_some_and(|link| link.contains(cell.point, cell.cell)),
            };
            // Spacers keep the cell count, so force_width lands later glyphs on their columns.
            // Tab stops store a literal '\t', which must not reach the shaper.
            let spacer =
                flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
            let c = if spacer || cell.c == '\t' {
                ' '
            } else {
                cell.c
            };
            match row.last_mut() {
                Some(run) if run.style == style => {
                    run.text.push(c);
                    run.cells += 1;
                }
                _ => row.push(Run {
                    col: cell.point.column.0,
                    cells: 1,
                    text: c.to_string(),
                    style,
                }),
            }
        }
        (rows, hollow)
    }
}

pub(super) fn paint(
    frame: Vec<Vec<Run>>,
    origin: Point<Pixels>,
    cell: Size<Pixels>,
    font: &Font,
    font_size: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let at =
        |row: usize, col: usize| origin + point(cell.width * col as f32, cell.height * row as f32);
    for (y, row) in frame.iter().enumerate() {
        for run in row {
            if let Some(bg) = run.style.bg {
                let extent = size(cell.width * run.cells as f32, cell.height);
                window.paint_quad(fill(Bounds::new(at(y, run.col), extent), bg));
            }
        }
    }
    for (y, row) in frame.into_iter().enumerate() {
        for run in row {
            let style = run.style;
            if run.text.trim().is_empty() && !style.underline {
                continue;
            }
            let text_run = TextRun {
                len: run.text.len(),
                font: Font {
                    weight: if style.bold {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    },
                    style: if style.italic {
                        FontStyle::Italic
                    } else {
                        FontStyle::Normal
                    },
                    ..font.clone()
                },
                color: style.fg,
                background_color: None,
                underline: style.underline.then_some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(style.fg),
                    wavy: false,
                }),
                strikethrough: None,
            };
            // force_width pins each glyph to its cell, so fallback and CJK glyphs can't drift.
            let line = window.text_system().shape_line(
                run.text.into(),
                font_size,
                &[text_run],
                Some(cell.width),
            );
            let _ = line.paint(
                at(y, run.col),
                cell.height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }
}

pub(super) fn color(color: Color, fg: Hsla, bg: Hsla) -> Hsla {
    match color {
        Color::Spec(Rgb { r, g, b }) => rgb(u32::from_be_bytes([0, r, g, b])).into(),
        Color::Indexed(index) => indexed(index),
        Color::Named(NamedColor::Background) => bg,
        Color::Named(name) => palette()
            .ansi
            .get(name as usize)
            .map_or(fg, |&hex| rgb(hex).into()),
    }
}

pub(super) fn indexed(index: u8) -> Hsla {
    let hex = match index {
        0..16 => palette().ansi[usize::from(index)],
        16..232 => {
            let cube = index - 16;
            let level = |step: u8| if step == 0 { 0 } else { 55 + 40 * step };
            u32::from_be_bytes([0, level(cube / 36), level(cube / 6 % 6), level(cube % 6)])
        }
        _ => {
            let gray = 8 + 10 * (index - 232);
            u32::from_be_bytes([0, gray, gray, gray])
        }
    };
    rgb(hex).into()
}
