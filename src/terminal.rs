use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fs::File,
    future::{Future, poll_fn},
    io::{self, Read, Write},
    ops::Range,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::{Arc, mpsc},
    task::{Poll, Waker},
    time::{Duration, Instant},
};

use alacritty_terminal::{
    Term,
    event::{Event as TermEvent, EventListener, OnResize, WindowSize},
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point as GridPoint, Side},
    selection::{Selection, SelectionType},
    sync::FairMutex,
    term::{Config, TermMode, cell::Flags, test::TermSize},
    tty::{self, ChildEvent, EventedPty, Options, Pty, Shell},
    vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb},
};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;

use crate::theme::ANSI;

/// Where a terminal's typed and reported bytes go.
type Sink = Box<dyn Fn(&[u8])>;

pub struct TerminalView {
    emulator: Emulator,
    pty: Option<Pty>,
    writer: Option<Sink>,
    focus: FocusHandle,
    cell: Size<Pixels>,
    /// Window position of the grid's top-left cell, as last painted.
    origin: Point<Pixels>,
    /// Wheel travel not yet worth a whole line.
    scroll_rest: Pixels,
    selecting: bool,
    /// The last cell a motion report went out for, so moving within a cell sends nothing.
    mouse_cell: Option<(usize, usize)>,
    /// A tmux pane: tmux sizes it from the layout and answers terminal queries itself.
    tmux: bool,
    /// Rang the bell since the user last typed.
    waiting: bool,
    _reader: Option<Task<()>>,
    _keys: Subscription,
}

impl TerminalView {
    /// `command` is the argv to run; `None` runs the user's shell.
    pub fn new(
        cwd: PathBuf,
        command: Option<Vec<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (cols, rows) = (80, 24);
        let mut emulator = Emulator::new(cols, rows);
        let command = command.unwrap_or_else(|| vec![shell()]);
        let (program, args) = command.split_first().expect("non-empty command");
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let started = spawn(
            program,
            &args,
            &cwd,
            window_size(cols, rows, size(px(1.), px(1.))),
        )
        .and_then(|(pty, reader)| Ok((writer(pty.file().try_clone()?), pty, reader)));
        let (writer, pty, reader) = match started {
            Ok((writer, pty, reader)) => {
                let write: Sink = Box::new(move |bytes| {
                    // Fails only once the writer thread is gone with the child.
                    let _ = writer.send(bytes.to_vec());
                });
                (Some(write), Some(pty), Some(pump(read(reader), cx)))
            }
            Err(err) => {
                emulator.feed(format!("quay: cannot start {program}: {err}\r\n").as_bytes());
                (None, None, None)
            }
        };
        let view = Self::with(emulator, pty, writer, reader, false, cx);
        window.focus(&view.focus, cx);
        view
    }

    /// A tmux pane's view: output from `inbox`, input to `keys`, `cols` x `rows` until its
    /// owner sets the size tmux confirms.
    pub(crate) fn tmux_pane(
        inbox: Arc<FairMutex<Inbox>>,
        keys: impl Fn(&[u8]) + 'static,
        cols: usize,
        rows: usize,
        cx: &mut Context<Self>,
    ) -> Self {
        let reader = Some(pump(inbox, cx));
        let emulator = Emulator::new(cols, rows);
        Self::with(emulator, None, Some(Box::new(keys)), reader, true, cx)
    }

    fn with(
        emulator: Emulator,
        pty: Option<Pty>,
        writer: Option<Sink>,
        reader: Option<Task<()>>,
        tmux: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        // An interceptor runs before key bindings, so Tab and Ctrl+C reach the shell
        // instead of gpui-base Root's focus-cycling and Copy bindings.
        let view = cx.weak_entity();
        let focused = focus.clone();
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            if !focused.is_focused(window) {
                return;
            }
            if view
                .update(cx, |view, cx| view.key(&event.keystroke, cx))
                .unwrap_or(false)
            {
                cx.stop_propagation();
            }
        });

        Self {
            emulator,
            pty,
            writer,
            focus,
            cell: size(px(8.), px(16.)),
            origin: Point::default(),
            scroll_rest: px(0.),
            mouse_cell: None,
            selecting: false,
            tmux,
            waiting: false,
            _reader: reader,
            _keys: keys,
        }
    }

    fn key(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        let held = keystroke.modifiers;
        let shortcut = held == Modifiers::control_shift() || held == Modifiers::command();
        if shortcut && keystroke.key == "v" {
            self.paste(cx);
            return true;
        }
        if shortcut && keystroke.key == "c" {
            if let Some(text) = self.emulator.term.selection_to_string() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
            return true;
        }
        let app_cursor = self.emulator.term.mode().contains(TermMode::APP_CURSOR);
        let Some(bytes) = key_bytes(keystroke, app_cursor) else {
            return false;
        };
        self.input(&bytes, cx);
        true
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.paste_text(&text, cx);
        }
    }

    fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let bracketed = self
            .emulator
            .term
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        self.input(&paste_bytes(text, bracketed), cx);
    }

    /// What the user types or pastes: it brings the view back to the newest output.
    fn input(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        if std::mem::take(&mut self.waiting) {
            cx.notify();
        }
        let term = &mut self.emulator.term;
        if term.grid().display_offset() != 0 || term.selection.is_some() {
            term.scroll_display(Scroll::Bottom);
            term.selection = None;
            cx.notify();
        }
        self.write(bytes);
    }

    /// The grid cell under a window position, and which half of it.
    fn cell_at(&self, position: Point<Pixels>) -> (GridPoint, Side) {
        let term = &self.emulator.term;
        let x = ((position.x - self.origin.x) / self.cell.width).max(0.);
        let y = ((position.y - self.origin.y) / self.cell.height).max(0.);
        let (col, row) = (x as usize, y as usize);
        let side = if x.fract() < 0.5 && col < term.columns() {
            Side::Left
        } else {
            Side::Right
        };
        let line = row.min(term.screen_lines() - 1) as i32 - term.grid().display_offset() as i32;
        let col = col.min(term.columns() - 1);
        (GridPoint::new(Line(line), Column(col)), side)
    }

    /// The 0-based viewport cell under a window position, clamped to the screen.
    fn viewport_cell(&self, position: Point<Pixels>) -> (usize, usize) {
        let term = &self.emulator.term;
        let x = ((position.x - self.origin.x) / self.cell.width).max(0.) as usize;
        let y = ((position.y - self.origin.y) / self.cell.height).max(0.) as usize;
        (x.min(term.columns() - 1), y.min(term.screen_lines() - 1))
    }

    /// Whether mouse events go to the program; Shift keeps them for local selection.
    fn reports_mouse(&self, modifiers: &Modifiers) -> bool {
        self.emulator.term.mode().intersects(TermMode::MOUSE_MODE) && !modifiers.shift
    }

    fn report(
        &mut self,
        button: u8,
        position: Point<Pixels>,
        modifiers: &Modifiers,
        pressed: bool,
    ) {
        let (col, row) = self.viewport_cell(position);
        let sgr = self.emulator.term.mode().contains(TermMode::SGR_MOUSE);
        if let Some(bytes) = mouse_report(button | modifier_bits(modifiers), col, row, pressed, sgr)
        {
            self.write(&bytes);
        }
    }

    fn press_any(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.reports_mouse(&event.modifiers) {
            if let Some(button) = button_code(event.button) {
                self.mouse_cell = Some(self.viewport_cell(event.position));
                self.report(button, event.position, &event.modifiers, true);
            }
        } else if event.button == MouseButton::Left {
            self.press(event, window, cx);
        }
    }

    fn release(&mut self, event: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        if self.reports_mouse(&event.modifiers)
            && let Some(button) = button_code(event.button)
        {
            self.report(button, event.position, &event.modifiers, false);
        }
    }

    fn press(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let (point, side) = self.cell_at(event.position);
        let kind = match event.click_count {
            2 => SelectionType::Semantic,
            3.. => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.emulator.term.selection = Some(Selection::new(kind, point, side));
        self.selecting = true;
        cx.notify();
    }

    fn drag(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.reports_mouse(&event.modifiers) {
            let mode = *self.emulator.term.mode();
            let held = event.pressed_button.and_then(button_code);
            // 1002 reports motion while a button is held, 1003 any motion (3 = no button).
            let button = match held {
                Some(button) if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) => {
                    button
                }
                None if mode.contains(TermMode::MOUSE_MOTION) => 3,
                _ => return,
            };
            let cell = self.viewport_cell(event.position);
            if self.mouse_cell != Some(cell) {
                self.mouse_cell = Some(cell);
                self.report(button + 32, event.position, &event.modifiers, true);
            }
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.selecting = false;
            return;
        }
        if !self.selecting {
            return;
        }
        let (point, side) = self.cell_at(event.position);
        if let Some(selection) = &mut self.emulator.term.selection {
            selection.update(point, side);
            cx.notify();
        }
    }

    fn wheel(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let mode = *self.emulator.term.mode();
        let line = self.cell.height;
        self.scroll_rest += event.delta.pixel_delta(line).y;
        let lines = (self.scroll_rest / line) as i32;
        if lines == 0 {
            return;
        }
        self.scroll_rest -= line * lines as f32;
        if self.reports_mouse(&event.modifiers) {
            let button = if lines > 0 { 64 } else { 65 };
            for _ in 0..lines.unsigned_abs() {
                self.report(button, event.position, &event.modifiers, true);
            }
            return;
        }
        // Full-screen programs have no scrollback: like xterm, scroll them with arrow keys.
        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            let arrow: &[u8] = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            self.write(&arrow.repeat(lines.unsigned_abs() as usize));
        } else {
            self.emulator.term.scroll_display(Scroll::Delta(lines));
            cx.notify();
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let replies = self.emulator.feed(bytes);
        if !replies.is_empty() && !self.tmux {
            self.write(&replies);
        }
        self.waiting |= self.emulator.take_bell();
    }

    #[cfg(test)]
    pub(crate) fn text(&self) -> String {
        self.emulator.text()
    }

    /// Whether the program rang the bell and the user hasn't answered since: Claude Code rings
    /// it when it waits for them. ponytail: output after the bell never clears it, as a TUI
    /// redraws constantly; only typing does.
    pub(crate) fn needs_input(&self) -> bool {
        self.waiting
    }

    /// Whether the user is typing into this terminal: it has keyboard focus in the window in front.
    pub(crate) fn has_focus(&self, window: &Window) -> bool {
        window.is_window_active() && self.focus.is_focused(window)
    }

    fn write(&mut self, bytes: &[u8]) {
        if let Some(write) = &self.writer {
            write(bytes);
        }
    }

    /// `Some` once the child has exited, with its exit code when it has one.
    fn exit_status(&mut self) -> Option<Option<i32>> {
        let Some(pty) = self.pty.as_mut() else {
            return Some(None);
        };
        let ChildEvent::Exited(status) = pty.next_child_event()?;
        Some(status.and_then(|status| status.code()))
    }

    /// Sets a tmux pane's size, as tmux confirmed it.
    pub(crate) fn set_size(&mut self, cols: usize, rows: usize, cx: &mut Context<Self>) {
        self.resize(cols, rows, self.cell);
        cx.notify();
    }

    fn resize(&mut self, cols: usize, rows: usize, cell: Size<Pixels>) {
        let term = &mut self.emulator.term;
        if (term.columns(), term.screen_lines()) == (cols, rows) {
            return;
        }
        term.resize(TermSize::new(cols, rows));
        if let Some(pty) = &mut self.pty {
            pty.on_resize(window_size(cols, rows, cell));
        }
    }
}

pub enum TerminalEvent {
    /// The program closed the terminal; carries its exit code when it exited normally.
    Exited(Option<i32>),
}

impl EventEmitter<TerminalEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// Typed text, including dead-key and IME compositions, arrives here as committed text.
/// The terminal holds no editable text of its own, so ranges are ignored and pre-edit text
/// is not drawn.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {}

    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text(&text, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Platforms also commit empty text when they clear a composition.
        if !text.is_empty() {
            self.input(text.as_bytes(), cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        _: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    /// The cursor cell, so the IME candidate window opens next to it.
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let term = &self.emulator.term;
        let cursor = term.grid().cursor.point;
        let row = cursor.line.0 + term.grid().display_offset() as i32;
        let at = point(
            self.cell.width * cursor.column.0 as f32,
            self.cell.height * row as f32,
        );
        Some(Bounds::new(self.origin + at, self.cell))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (font, font_size, cell) = mono(window, cx);
        let theme = cx.theme();
        let (fg, bg, selected) = (theme.foreground, theme.background, theme.selection);
        self.cell = cell;
        let view = cx.entity();
        let focus = self.focus.clone();
        let tmux = self.tmux;

        div()
            .size_full()
            .pl(PADDING.width)
            .pt(PADDING.height)
            .bg(bg)
            .track_focus(&self.focus)
            .on_scroll(cx.listener(Self::wheel))
            .on_any_mouse_down(cx.listener(Self::press_any))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::release))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::release))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::release))
            .on_mouse_move(cx.listener(Self::drag))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, cx| {
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, view.clone()),
                            cx,
                        );
                        let cols = ((bounds.size.width / cell.width) as usize).max(2);
                        let rows = ((bounds.size.height / cell.height) as usize).max(1);
                        let focused = focus.is_focused(window);
                        let (frame, hollow) = view.update(cx, |view, _| {
                            view.origin = bounds.origin;
                            if !tmux {
                                view.resize(cols, rows, cell);
                            }
                            view.emulator.frame(fg, bg, selected, focused)
                        });
                        paint(frame, bounds.origin, cell, &font, font_size, window, cx);
                        if let Some((row, col)) = hollow {
                            let at = point(cell.width * col as f32, cell.height * row as f32);
                            let block = Bounds::new(bounds.origin + at, cell);
                            window.paint_quad(outline(block, fg, BorderStyle::Solid));
                        }
                    },
                )
                .size_full(),
            )
    }
}

/// The terminal font, its size, and the size of one cell.
fn mono(window: &Window, cx: &App) -> (Font, Pixels, Size<Pixels>) {
    let theme = cx.theme();
    let font_size = theme.mono_font_size;
    let font = Font {
        features: FontFeatures::disable_ligatures(),
        ..font(theme.mono_font_family.clone())
    };
    let text = window.text_system();
    let cell_width = text
        .advance(text.resolve_font(&font), font_size, 'm')
        .map_or(font_size * 0.6, |advance| advance.width);
    // ponytail: fixed 1.3 leading; derive from font ascent/descent if box-drawing shows gaps.
    let cell = size(cell_width, (font_size * 1.3).round());
    (font, font_size, cell)
}

/// Space left of and above a terminal's grid.
pub(crate) const PADDING: Size<Rems> = Size {
    width: rems(1.),
    height: rems(0.75),
};

/// The size of one terminal cell, as every `TerminalView` paints it.
pub(crate) fn cell_size(window: &Window, cx: &App) -> Size<Pixels> {
    mono(window, cx).2
}

/// Byte-fed screen, fed from a PTY or a tmux pane.
pub(crate) struct Emulator {
    term: Term<Replies>,
    parser: Processor,
    replies: Rc<RefCell<Vec<u8>>>,
    bell: Rc<Cell<bool>>,
}

/// Collects what the terminal answers to queries (DA, DSR), to send back to the source, and
/// whether it rang the bell.
struct Replies {
    bytes: Rc<RefCell<Vec<u8>>>,
    bell: Rc<Cell<bool>>,
}

impl EventListener for Replies {
    fn send_event(&self, event: TermEvent) {
        match event {
            TermEvent::PtyWrite(text) => self.bytes.borrow_mut().extend_from_slice(text.as_bytes()),
            TermEvent::Bell => self.bell.set(true),
            _ => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Style {
    fg: Hsla,
    bg: Option<Hsla>,
    bold: bool,
    italic: bool,
    underline: bool,
}

struct Run {
    col: usize,
    cells: usize,
    text: String,
    style: Style,
}

impl Emulator {
    /// The visible grid as text, one line per row.
    #[cfg(test)]
    pub(crate) fn text(&self) -> String {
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
        let (replies, bell) = (Rc::default(), Rc::default());
        let listener = Replies {
            bytes: Rc::clone(&replies),
            bell: Rc::clone(&bell),
        };
        Self {
            term: Term::new(Config::default(), &TermSize::new(cols, rows), listener),
            parser: Processor::new(),
            replies,
            bell,
        }
    }

    /// Whether a bell rang since the last call.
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

    fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// The grid as styled runs per row, and where to outline the cursor when it isn't drawn
    /// as a block (the pane is unfocused).
    fn frame(
        &self,
        fg: Hsla,
        bg: Hsla,
        selected: Hsla,
        focused: bool,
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
                underline: flags.intersects(Flags::ALL_UNDERLINES),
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

fn paint(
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

fn color(color: Color, fg: Hsla, bg: Hsla) -> Hsla {
    match color {
        Color::Spec(Rgb { r, g, b }) => rgb(u32::from_be_bytes([0, r, g, b])).into(),
        Color::Indexed(index) => indexed(index),
        Color::Named(NamedColor::Background) => bg,
        Color::Named(name) => ANSI.get(name as usize).map_or(fg, |&hex| rgb(hex).into()),
    }
}

fn indexed(index: u8) -> Hsla {
    let hex = match index {
        0..16 => ANSI[usize::from(index)],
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

fn window_size(cols: usize, rows: usize, cell: Size<Pixels>) -> WindowSize {
    let clamp = |n: usize| n.min(usize::from(u16::MAX)) as u16;
    WindowSize {
        num_lines: clamp(rows),
        num_cols: clamp(cols),
        cell_width: f32::from(cell.width) as u16,
        cell_height: f32::from(cell.height) as u16,
    }
}

pub fn shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
}

/// Quay may run inside tmux or Claude Code: a stray tmux command in a child must not reach
/// that session, and an agent started here must not think it is nested in another one. Only
/// Claude's session markers go; users set CLAUDE_CODE_* config variables globally.
pub(crate) const INHERITED: [&str; 5] = [
    "TMUX",
    "TMUX_PANE",
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
];

fn spawn(program: &str, args: &[&str], cwd: &Path, size: WindowSize) -> io::Result<(Pty, File)> {
    // tty::Options can only add variables, so `env -u` removes them in the child.
    let argv = INHERITED
        .iter()
        .flat_map(|var| ["-u", var])
        .chain([program])
        .chain(args.iter().copied())
        .map(String::from)
        .collect();
    let options = Options {
        shell: Some(Shell::new("/usr/bin/env".into(), argv)),
        working_directory: Some(cwd.to_owned()),
        env: HashMap::from([
            ("TERM".into(), "xterm-256color".into()),
            ("COLORTERM".into(), "truecolor".into()),
        ]),
        ..Options::default()
    };
    let pty = tty::new(&options, size, 0)?;
    // tty::new leaves the master non-blocking for alacritty's poll loop. Without libc,
    // UnixStream::set_nonblocking (an fd-generic FIONBIO ioctl) is the std way to undo it.
    // The flag is shared by every clone, so writes block too: they go through `writer`.
    let reader = UnixStream::from(OwnedFd::from(pty.file().try_clone()?));
    reader.set_nonblocking(false)?;
    Ok((pty, File::from(OwnedFd::from(reader))))
}

/// Writes to the PTY on its own thread: a child that stops reading fills the kernel buffer,
/// and the blocking write that follows must not stall the UI.
fn writer(mut pty: File) -> mpsc::Sender<Vec<u8>> {
    let (sender, receiver) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        for bytes in receiver {
            // Fails only once the child is gone; there is no one left to tell.
            if pty.write_all(&bytes).is_err() {
                break;
            }
        }
    });
    sender
}

/// How much output a view may fall behind before its source holds back.
pub(crate) const INBOX_LIMIT: usize = 1 << 20;
const BATCH_GAP: Duration = Duration::from_millis(4);

/// Output waiting for a view, filled by a reader thread.
#[derive(Default)]
pub(crate) struct Inbox {
    pub(crate) bytes: Vec<u8>,
    waker: Option<Waker>,
    pub(crate) closed: bool,
    /// Runs once the view has taken and fed everything queued so far.
    pub(crate) drained: Option<Box<dyn FnOnce() + Send>>,
}

impl Inbox {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
        self.wake();
    }

    /// The source is gone: the view feeds what is left and reports the exit.
    pub(crate) fn close(&mut self) {
        self.closed = true;
        self.wake();
    }

    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

/// Reads the PTY on its own thread into an inbox for `pump`.
fn read(mut reader: File) -> Arc<FairMutex<Inbox>> {
    let inbox = Arc::new(FairMutex::new(Inbox::default()));
    let sink = Arc::clone(&inbox);
    std::thread::spawn(move || {
        let mut buf = vec![0; 1 << 16];
        loop {
            // Backpressure: leave output in the kernel buffer so a flooding child (`yes`) stalls
            // instead of growing the inbox without bound.
            // ponytail: sleep-polls while full; a condvar if this ever shows up in a profile.
            while sink.lock().bytes.len() > INBOX_LIMIT {
                std::thread::sleep(Duration::from_millis(1));
            }
            let read = reader.read(&mut buf);
            let mut inbox = sink.lock();
            match read {
                Ok(n) if n > 0 => inbox.push(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                // EIO (or EOF) once the child and everything it spawned closed the PTY.
                _ => {
                    inbox.close();
                    break;
                }
            }
        }
    });
    inbox
}

/// Feeds the view from `inbox`. Output piles up there until the view takes it, so each
/// wake feeds and repaints once per batch, not once per read.
fn pump(inbox: Arc<FairMutex<Inbox>>, cx: &mut Context<TerminalView>) -> Task<()> {
    cx.spawn(async move |view, cx| {
        loop {
            let Ok(deadline) = view.read_with(cx, |view, _| view.emulator.sync_deadline()) else {
                break;
            };
            // Wake at an open synchronized update's deadline even if no more output comes.
            let mut expiry = deadline.map(|deadline| {
                cx.background_executor()
                    .timer(deadline.saturating_duration_since(Instant::now()))
            });
            let (bytes, closed, drained) = poll_fn(|task| {
                let expired = expiry
                    .as_mut()
                    .is_some_and(|timer| Pin::new(timer).poll(task).is_ready());
                let mut inbox = inbox.lock();
                if inbox.bytes.is_empty() && !inbox.closed && !expired {
                    inbox.waker = Some(task.waker().clone());
                    Poll::Pending
                } else {
                    let bytes = std::mem::take(&mut inbox.bytes);
                    Poll::Ready((bytes, inbox.closed, inbox.drained.take()))
                }
            })
            .await;
            let fed = view.update(cx, |view, cx| {
                view.feed(&bytes);
                cx.notify();
            });
            if fed.is_err() {
                break;
            }
            if let Some(drained) = drained {
                drained();
            }
            if closed {
                // A program that died mid-update never ends it; show what it last drew.
                let _ = view.update(cx, |view, cx| {
                    view.emulator.parser.stop_sync(&mut view.emulator.term);
                    cx.notify();
                });
                // The PTY can close a moment before the SIGCHLD that carries the exit status.
                let mut code = None;
                for _ in 0..20 {
                    match view.update(cx, |view, _| view.exit_status()) {
                        Ok(Some(status)) => {
                            code = status;
                            break;
                        }
                        Ok(None) => {
                            cx.background_executor()
                                .timer(Duration::from_millis(10))
                                .await
                        }
                        Err(_) => return,
                    }
                }
                let _ = view.update(cx, |_, cx| cx.emit(TerminalEvent::Exited(code)));
                break;
            }
            // The poll above never pends under sustained output; yield so frames and keys get through.
            cx.background_executor().timer(BATCH_GAP).await;
        }
    })
}

fn button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        _ => None,
    }
}

fn modifier_bits(modifiers: &Modifiers) -> u8 {
    4 * u8::from(modifiers.shift) + 8 * u8::from(modifiers.alt) + 16 * u8::from(modifiers.control)
}

/// An xterm mouse report for 0-based `col`/`row`: SGR (1006) when `sgr`, else the X10 encoding,
/// which can't address cells past 222 and marks every release as button 3.
fn mouse_report(button: u8, col: usize, row: usize, pressed: bool, sgr: bool) -> Option<Vec<u8>> {
    if sgr {
        let end = if pressed { 'M' } else { 'm' };
        return Some(format!("\x1b[<{button};{};{}{end}", col + 1, row + 1).into_bytes());
    }
    let button = if pressed {
        button
    } else {
        3 | (button & !3 & !64)
    };
    let coord = |n: usize| u8::try_from(n + 33).ok().filter(|&b| b < 255);
    Some(vec![
        0x1b,
        b'[',
        b'M',
        32 + button,
        coord(col)?,
        coord(row)?,
    ])
}

fn key_bytes(keystroke: &Keystroke, app_cursor: bool) -> Option<Vec<u8>> {
    let held = &keystroke.modifiers;
    if held.platform {
        return None;
    }
    let code = 1 + u8::from(held.shift) + 2 * u8::from(held.alt) + 4 * u8::from(held.control);
    let cursor = |end: char| match (code, app_cursor) {
        (1, true) => format!("\x1bO{end}"),
        (1, false) => format!("\x1b[{end}"),
        _ => format!("\x1b[1;{code}{end}"),
    };
    let tilde = |number: u8| match code {
        1 => format!("\x1b[{number}~"),
        _ => format!("\x1b[{number};{code}~"),
    };
    let function = |end: char| match code {
        1 => format!("\x1bO{end}"),
        _ => format!("\x1b[1;{code}{end}"),
    };
    let key = keystroke.key.as_str();
    let modified = match key {
        "up" => Some(cursor('A')),
        "down" => Some(cursor('B')),
        "right" => Some(cursor('C')),
        "left" => Some(cursor('D')),
        "home" => Some(cursor('H')),
        "end" => Some(cursor('F')),
        "insert" => Some(tilde(2)),
        "delete" => Some(tilde(3)),
        "pageup" => Some(tilde(5)),
        "pagedown" => Some(tilde(6)),
        "f1" => Some(function('P')),
        "f2" => Some(function('Q')),
        "f3" => Some(function('R')),
        "f4" => Some(function('S')),
        "f5" => Some(tilde(15)),
        "f6" => Some(tilde(17)),
        "f7" => Some(tilde(18)),
        "f8" => Some(tilde(19)),
        "f9" => Some(tilde(20)),
        "f10" => Some(tilde(21)),
        "f11" => Some(tilde(23)),
        "f12" => Some(tilde(24)),
        _ => None,
    };
    if let Some(sequence) = modified {
        return Some(sequence.into_bytes());
    }
    let mut bytes = match key {
        "enter" => vec![b'\r'],
        "backspace" => vec![0x7f],
        "tab" if held.shift => b"\x1b[Z".to_vec(),
        "tab" => vec![b'\t'],
        "escape" => vec![0x1b],
        // Ctrl+Shift+letter is left to the app (copy, paste, inspector), as in most terminals.
        _ if held.control && held.shift => return None,
        _ if held.control => vec![control(key)?],
        _ if held.alt => keystroke.key_char.clone()?.into_bytes(),
        // Text goes through the input handler instead, which also gets dead keys and IME commits.
        _ => return None,
    };
    // Alt as Meta: xterm's ESC prefix.
    if held.alt {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

/// Pasted text as a typed shell expects it: line ends as Enter, and wrapped when the program
/// asked for bracketed paste. ESC is dropped there so the text can't end the bracket early.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        text.into_bytes()
    }
}

fn control(key: &str) -> Option<u8> {
    match key {
        "space" | "@" => Some(0),
        "[" => Some(0x1b),
        "\\" => Some(0x1c),
        "]" => Some(0x1d),
        "^" => Some(0x1e),
        "_" | "-" => Some(0x1f),
        _ => match key.as_bytes() {
            [letter @ b'a'..=b'z'] => Some(letter - b'a' + 1),
            _ => None,
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        cell::RefCell,
        io::Read,
        path::Path,
        rc::Rc,
        sync::{Mutex, MutexGuard},
        thread,
        time::Duration,
    };

    use alacritty_terminal::{
        index::{Column, Line, Point, Side},
        selection::{Selection, SelectionType},
    };
    use gpui_kit::{
        AppContext as _, Keystroke, Modifiers, WindowOptions, WindowingRequest, px, size,
    };

    // Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
    use super::{
        Emulator, TerminalEvent, TerminalView, key_bytes, paste_bytes, spawn, window_size, writer,
    };

    fn screen_text(emulator: &Emulator) -> String {
        emulator.text()
    }

    #[test]
    fn pty_output_reaches_the_grid_without_session_env() {
        let (pty, mut reader) = spawn(
            "/bin/sh",
            &[
                "-c",
                "printf 'hi%s' \"${TMUX+leak}${TMUX_PANE+leak}${CLAUDECODE+leak}\
                 ${CLAUDE_CODE_CHILD_SESSION+leak}${CLAUDE_CODE_ENTRYPOINT+leak}\"",
            ],
            Path::new("/"),
            window_size(20, 3, size(px(8.), px(16.))),
        )
        .expect("sh starts");
        let mut output = Vec::new();
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            output.extend_from_slice(&buf[..n]);
        }
        drop(pty);
        let mut emulator = Emulator::new(20, 3);
        emulator.feed(&output);
        let text = screen_text(&emulator);
        assert!(text.starts_with("hi"), "grid: {text:?}");
        assert!(
            !text.contains("leak"),
            "session variables leaked into the child: {text:?}"
        );
    }

    #[test]
    fn writer_thread_reaches_the_child() {
        let (pty, mut reader) = spawn(
            "/bin/sh",
            &["-c", "read line; echo \"got:$line\""],
            Path::new("/"),
            window_size(20, 3, size(px(8.), px(16.))),
        )
        .expect("sh starts");
        let writer = writer(pty.file().try_clone().expect("clone"));
        writer.send(b"hi\r".to_vec()).expect("writer alive");
        let mut output = Vec::new();
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            output.extend_from_slice(&buf[..n]);
        }
        drop(pty);
        assert!(String::from_utf8_lossy(&output).contains("got:hi"));
    }

    #[test]
    fn keys_send_xterm_bytes() {
        let sent = |keys: &'static str, app_cursor| {
            key_bytes(&Keystroke::parse(keys).expect("keystroke"), app_cursor)
        };
        assert_eq!(sent("enter", false), Some(b"\r".to_vec()));
        assert_eq!(sent("ctrl-c", false), Some(vec![3]));
        assert_eq!(sent("ctrl-shift-c", false), None);
        assert_eq!(sent("up", false), Some(b"\x1b[A".to_vec()));
        assert_eq!(sent("up", true), Some(b"\x1bOA".to_vec()));
        assert_eq!(sent("f1", true), Some(b"\x1bOP".to_vec()));
        assert_eq!(sent("shift-f4", false), Some(b"\x1b[1;2S".to_vec()));
        assert_eq!(sent("f5", false), Some(b"\x1b[15~".to_vec()));
        assert_eq!(sent("ctrl-f12", false), Some(b"\x1b[24;5~".to_vec()));
        let with_text = |modifiers, text: &str| Keystroke {
            modifiers,
            key: text.into(),
            key_char: Some(text.into()),
        };
        // Plain text is left to the input handler; Alt as Meta still prefixes ESC.
        assert_eq!(key_bytes(&with_text(Modifiers::none(), "a"), false), None);
        assert_eq!(
            key_bytes(&with_text(Modifiers::alt(), "a"), false),
            Some(b"\x1ba".to_vec())
        );
    }

    #[test]
    fn selection_copies_and_highlights_its_cells() {
        let mut emulator = Emulator::new(20, 3);
        emulator.feed(b"hello world");
        let mut selection = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        );
        selection.update(Point::new(Line(0), Column(4)), Side::Right);
        emulator.term.selection = Some(selection);
        assert_eq!(
            emulator.term.selection_to_string().as_deref(),
            Some("hello")
        );
        let (fg, bg, selected) = (gpui_kit::black(), gpui_kit::white(), gpui_kit::red());
        let first = &emulator.frame(fg, bg, selected, true).0[0][0];
        assert_eq!(
            (first.text.as_str(), first.style.bg),
            ("hello", Some(selected))
        );
    }

    #[test]
    fn cursor_is_a_block_only_when_focused() {
        let mut emulator = Emulator::new(20, 3);
        emulator.feed(b"ab");
        let (fg, bg, selected) = (gpui_kit::black(), gpui_kit::white(), gpui_kit::red());
        let (rows, hollow) = emulator.frame(fg, bg, selected, true);
        assert_eq!(hollow, None);
        assert!(
            rows[0]
                .iter()
                .any(|run| run.col == 2 && run.style.bg == Some(fg))
        );
        let (rows, hollow) = emulator.frame(fg, bg, selected, false);
        assert_eq!(hollow, Some((0, 2)));
        assert!(rows[0].iter().all(|run| run.style.bg.is_none()));
    }

    #[test]
    fn bell_rings_once_and_a_title_ended_by_bel_is_not_one() {
        let mut emulator = Emulator::new(20, 3);
        emulator.feed(b"\x1b]0;title\x07");
        assert!(!emulator.take_bell());
        emulator.feed(b"a\x07b");
        assert!(emulator.take_bell());
        assert!(!emulator.take_bell(), "taken");
    }

    #[test]
    fn paste_brackets_only_when_asked() {
        assert_eq!(paste_bytes("a\nb", false), b"a\rb".to_vec());
        assert_eq!(
            paste_bytes("a\x1b[201~b", true),
            b"\x1b[200~a[201~b\x1b[201~".to_vec()
        );
    }

    #[test]
    fn open_synchronized_update_flushes_after_its_timeout() {
        let mut emulator = Emulator::new(20, 3);
        emulator.feed(b"\x1b[?2026hhidden");
        assert!(!screen_text(&emulator).contains("hidden"));
        thread::sleep(Duration::from_millis(200));
        emulator.feed(b"");
        assert!(screen_text(&emulator).starts_with("hidden"));
    }

    /// Held by every test that runs a GPUI app: only one may run at a time.
    pub(crate) fn one_app_at_a_time() -> MutexGuard<'static, ()> {
        static APP: Mutex<()> = Mutex::new(());
        APP.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn exit_is_reported_with_its_code() {
        let _app = one_app_at_a_time();
        let argv = ["/bin/sh", "-c", "exit 3"].map(String::from).to_vec();
        let exited = Rc::new(RefCell::new(None));
        let seen = Rc::clone(&exited);
        gpui_kit::application()
            .with_windowing(WindowingRequest::Headless)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (_, view) =
                    gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                        cx.new(|cx| TerminalView::new("/".into(), Some(argv), window, cx))
                    })
                    .expect("headless window");
                cx.subscribe(&view, move |_, TerminalEvent::Exited(code), cx| {
                    *seen.borrow_mut() = Some(*code);
                    cx.quit();
                })
                .detach();
                cx.spawn(async |cx| {
                    cx.background_executor().timer(Duration::from_secs(3)).await;
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        assert_eq!(*exited.borrow(), Some(Some(3)));
    }

    #[test]
    fn bell_needs_input_until_the_user_types() {
        let _app = one_app_at_a_time();
        let argv = ["/bin/sh", "-c", "printf 'ding\\a'; exec cat"]
            .map(String::from)
            .to_vec();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = Rc::clone(&seen);
        gpui_kit::application()
            .with_windowing(WindowingRequest::Headless)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (window, view) =
                    gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                        cx.new(|cx| TerminalView::new("/".into(), Some(argv), window, cx))
                    })
                    .expect("headless window");
                cx.spawn(async move |cx| {
                    let half_second = Duration::from_millis(500);
                    cx.background_executor().timer(half_second).await;
                    log.borrow_mut()
                        .push(cx.update(|cx| view.read(cx).needs_input()));
                    let key = Keystroke::parse("x").expect("keystroke");
                    let _ = cx
                        .update_window(window, |_, window, cx| window.dispatch_keystroke(key, cx));
                    cx.background_executor().timer(half_second).await;
                    log.borrow_mut()
                        .push(cx.update(|cx| view.read(cx).needs_input()));
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        assert_eq!(*seen.borrow(), [true, false]);
    }

    /// Runs `script` in the whole view on a headless GPUI app (real PTY, reader thread, pump,
    /// key dispatch), types `keys`, and returns the grid once `done` holds or time runs out.
    fn headless(script: &str, keys: Vec<Keystroke>, done: fn(&str) -> bool) -> String {
        let _app = one_app_at_a_time();
        let argv = ["/bin/sh", "-c", script].map(String::from).to_vec();
        let shown = Rc::new(RefCell::new(String::new()));
        let seen = Rc::clone(&shown);
        gpui_kit::application()
            .with_windowing(WindowingRequest::Headless)
            .run(move |cx| {
                gpui_kit::init(cx);
                let (window, view) =
                    gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                        cx.new(|cx| TerminalView::new("/".into(), Some(argv), window, cx))
                    })
                    .expect("headless window");
                cx.spawn(async move |cx| {
                    for tick in 0..60 {
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                        if tick == 2 {
                            for key in &keys {
                                let _ = cx.update_window(window, |_, window, cx| {
                                    window.dispatch_keystroke(key.clone(), cx)
                                });
                            }
                        }
                        let text = cx.update(|cx| screen_text(&view.read(cx).emulator));
                        let finished = done(&text);
                        *seen.borrow_mut() = text;
                        if finished {
                            break;
                        }
                    }
                    cx.update(|cx| cx.quit());
                })
                .detach();
            });
        shown.take()
    }

    #[test]
    fn pump_keeps_feeding_after_alt_screen_and_open_sync() {
        let text = headless(
            "printf '\\033[?1049h\\033[?1hALT'; sleep 0.2; printf '\\033[?1l\\033[?1049l'; \
             echo after; printf '\\033[?2026hsynced'; sleep 5",
            Vec::new(),
            |text| text.contains("after") && text.contains("synced"),
        );
        assert!(
            text.contains("after") && text.contains("synced"),
            "grid: {text:?}"
        );
        assert!(!text.contains("ALT"), "alt screen not restored: {text:?}");
    }

    #[test]
    fn mouse_reports_use_sgr_or_x10() {
        use super::mouse_report;
        assert_eq!(
            mouse_report(0, 4, 2, true, true),
            Some(b"\x1b[<0;5;3M".to_vec())
        );
        assert_eq!(
            mouse_report(0, 4, 2, false, true),
            Some(b"\x1b[<0;5;3m".to_vec())
        );
        assert_eq!(
            mouse_report(65, 0, 0, true, true),
            Some(b"\x1b[<65;1;1M".to_vec())
        );
        assert_eq!(
            mouse_report(0, 4, 2, true, false),
            Some(vec![0x1b, b'[', b'M', 32, 37, 35])
        );
        assert_eq!(
            mouse_report(2, 4, 2, false, false),
            Some(vec![0x1b, b'[', b'M', 35, 37, 35])
        );
        assert_eq!(mouse_report(0, 300, 0, true, false), None);
    }

    #[test]
    fn output_of_a_program_that_dies_mid_update_is_shown() {
        let text = headless("printf '\\033[?2026hlast'", Vec::new(), |text| {
            text.contains("last")
        });
        assert!(text.contains("last"), "grid: {text:?}");
    }

    #[test]
    fn typed_and_composed_text_reaches_the_child_once() {
        let typed = |key: &str, text: &str| Keystroke {
            modifiers: Modifiers::default(),
            key: key.into(),
            key_char: Some(text.into()),
        };
        // A dead-key composition arrives as one keystroke carrying the composed text.
        let keys = vec![
            typed("a", "a"),
            typed("aacute", "á"),
            typed("ntilde", "ñ"),
            Keystroke::parse("enter").expect("keystroke"),
        ];
        let text = headless(
            "stty -echo; read -r line; echo \"[$line]\"; sleep 5",
            keys,
            |text| text.contains(']'),
        );
        assert!(text.contains("[aáñ]"), "grid: {text:?}");
    }
}
