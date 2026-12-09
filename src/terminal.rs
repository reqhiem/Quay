use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use alacritty_terminal::{
    event::OnResize,
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point as GridPoint, Side},
    selection::{Selection, SelectionType},
    sync::FairMutex,
    term::{TermMode, test::TermSize},
    tty::{ChildEvent, EventedPty, Pty},
};
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::clipboard_image::{self, Pasted};
use crate::drag;
use crate::path_drop::path_text;
use crate::project::Host;
pub(crate) use emulator::Emulator;
use emulator::paint;
use keys::{button_code, key_bytes, modifier_bits, mouse_report, paste_bytes};
use links::{HoveredLink, link_at};
#[cfg(test)]
pub(crate) use pty::INHERITED;
pub use pty::shell;
pub(crate) use pty::{INBOX_LIMIT, Inbox, without_inherited_env};
use pty::{pump, read, spawn, window_size, writer};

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
    pending_link: Option<String>,
    hovered_link: Option<HoveredLink>,
    /// Where pasted clipboard images are saved; `None` ignores them.
    image_host: Option<Host>,
    #[cfg(test)]
    opened_links: Vec<String>,
    /// The last cell a motion report went out for, so moving within a cell sends nothing.
    mouse_cell: Option<(usize, usize)>,
    /// A tmux pane's: sizes its window to what fits, which tmux confirms with the pane's new
    /// size. tmux answers terminal queries itself.
    sizer: Option<Box<dyn Fn(u16, u16)>>,
    /// The size last asked of `sizer`.
    asked: (usize, usize),
    waiting: bool,
    /// A Claude Code hook said the program waits on the user.
    asks: bool,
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
        let view = Self::with(emulator, pty, writer, reader, None, cx);
        window.focus(&view.focus, cx);
        view
    }

    /// `cols` x `rows` until its owner sets the size tmux confirms.
    pub(crate) fn tmux_pane(
        inbox: Arc<FairMutex<Inbox>>,
        keys: impl Fn(&[u8]) + 'static,
        sizer: impl Fn(u16, u16) + 'static,
        (cols, rows): (u16, u16),
        cx: &mut Context<Self>,
    ) -> Self {
        let reader = Some(pump(inbox, cx));
        let emulator = Emulator::new(cols.into(), rows.into());
        let sizer: Option<Box<dyn Fn(u16, u16)>> = Some(Box::new(sizer));
        Self::with(emulator, None, Some(Box::new(keys)), reader, sizer, cx)
    }

    fn with(
        emulator: Emulator,
        pty: Option<Pty>,
        writer: Option<Sink>,
        reader: Option<Task<()>>,
        sizer: Option<Box<dyn Fn(u16, u16)>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        // An interceptor runs before key bindings, so Tab and Ctrl+C reach the shell
        // instead of gpui-base Root's focus-cycling and Copy bindings.
        let view = cx.weak_entity();
        let focused = focus.clone();
        let keys = cx.intercept_keystrokes(move |event, window, cx| {
            if !focused.is_focused(window) || drag::ends_drag(&event.keystroke, cx) {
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
            pending_link: None,
            hovered_link: None,
            image_host: None,
            #[cfg(test)]
            opened_links: Vec::new(),
            sizer,
            asked: (0, 0),
            waiting: false,
            asks: false,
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
        // The agent would read the clipboard itself, which fails over ssh or in a stale tmux.
        if held == Modifiers::control() && keystroke.key == "v" && self.image_host.is_some() {
            let item = cx.read_from_clipboard();
            if let Some(Pasted::Image(image)) = item.as_ref().and_then(clipboard_image::pick) {
                self.paste_image(image, cx);
                return true;
            }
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

    pub(crate) fn with_image_host(mut self, host: Option<Host>) -> Self {
        self.image_host = host;
        self
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            self.paste_item(&item, cx);
        }
    }

    fn paste_item(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) {
        match clipboard_image::pick(item) {
            Some(Pasted::Text(text)) => self.paste_text(&text, cx),
            Some(Pasted::Image(image)) => self.paste_image(image, cx),
            None => {}
        }
    }

    fn paste_image(&mut self, image: Image, cx: &mut Context<Self>) {
        let Some(host) = self.image_host.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_spawn(async move { clipboard_image::save(&image, &host) })
                .await;
            match saved {
                // No root, so the path stays absolute.
                Ok(path) => {
                    let text = path_text([path.as_path()], Path::new(""));
                    this.update(cx, |term, cx| term.paste_text(&text, cx)).ok();
                }
                Err(err) => eprintln!("pasting clipboard image: {err}"),
            }
        })
        .detach();
    }

    pub(crate) fn paste_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let bracketed = self
            .emulator
            .term
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        self.input(&paste_bytes(text, bracketed), cx);
    }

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

    fn viewport_cell(&self, position: Point<Pixels>) -> (usize, usize) {
        let term = &self.emulator.term;
        let x = ((position.x - self.origin.x) / self.cell.width).max(0.) as usize;
        let y = ((position.y - self.origin.y) / self.cell.height).max(0.) as usize;
        (x.min(term.columns() - 1), y.min(term.screen_lines() - 1))
    }

    fn grid_cell_at(&self, position: Point<Pixels>) -> Option<GridPoint> {
        if self.cell.width <= px(0.) || self.cell.height <= px(0.) {
            return None;
        }
        let rel_x = position.x - self.origin.x;
        let rel_y = position.y - self.origin.y;
        if rel_x < px(0.) || rel_y < px(0.) {
            return None;
        }
        let term = &self.emulator.term;
        let col = (rel_x / self.cell.width) as usize;
        let row = (rel_y / self.cell.height) as usize;
        if col >= term.columns() || row >= term.screen_lines() {
            return None;
        }
        let line = row as i32 - term.grid().display_offset() as i32;
        Some(GridPoint::new(Line(line), Column(col)))
    }

    fn hovered_link(&self, position: Point<Pixels>, modifiers: &Modifiers) -> Option<HoveredLink> {
        if !link_modifier(modifiers) {
            return None;
        }
        let point = self.grid_cell_at(position)?;
        link_at(&self.emulator.term, point)
    }

    fn update_hover(
        &mut self,
        position: Point<Pixels>,
        modifiers: &Modifiers,
        cx: &mut Context<Self>,
    ) {
        let next = self.hovered_link(position, modifiers);
        if next != self.hovered_link {
            self.hovered_link = next;
            cx.notify();
        }
    }

    fn open_link(&mut self, url: &str, cx: &mut Context<Self>) {
        #[cfg(not(test))]
        cx.open_url(url);
        #[cfg(test)]
        {
            let _ = cx;
            self.opened_links.push(url.to_owned());
        }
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
        self.pending_link = None;
        if event.button == MouseButton::Left
            && let Some(link) = self.hovered_link(event.position, &event.modifiers)
        {
            self.pending_link = Some(link.url);
            return;
        }
        if self.reports_mouse(&event.modifiers) {
            if let Some(button) = button_code(event.button) {
                self.mouse_cell = Some(self.viewport_cell(event.position));
                self.report(button, event.position, &event.modifiers, true);
            }
        } else if event.button == MouseButton::Left {
            self.press(event, window, cx);
        }
    }

    fn release(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let dragged = cx.has_active_drag() || drag::cancelled(cx);
        if event.button == MouseButton::Left
            && let Some(url) = self.pending_link.take()
        {
            if !dragged
                && self
                    .grid_cell_at(event.position)
                    .and_then(|point| link_at(&self.emulator.term, point))
                    .is_some_and(|link| link.url == url)
            {
                self.open_link(&url, cx);
            }
            return;
        }
        if !dragged
            && self.reports_mouse(&event.modifiers)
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
        if cx.has_active_drag() || (event.pressed_button.is_some() && drag::cancelled(cx)) {
            return;
        }
        self.update_hover(event.position, &event.modifiers, cx);
        if self.pending_link.is_some() {
            return;
        }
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
        if !replies.is_empty() && self.sizer.is_none() {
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
        self.waiting || self.asks
    }

    pub(crate) fn set_asks(&mut self, asks: bool, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.asks, asks) != asks {
            cx.notify();
        }
    }

    pub(crate) fn title(&self) -> Option<String> {
        self.emulator.title()
    }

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

    /// Whether the size changed.
    pub(crate) fn set_size(&mut self, cols: usize, rows: usize, cx: &mut Context<Self>) -> bool {
        let resized = self.resize(cols, rows, self.cell);
        if resized {
            cx.notify();
        }
        resized
    }

    /// Whether the size changed.
    fn resize(&mut self, cols: usize, rows: usize, cell: Size<Pixels>) -> bool {
        let term = &mut self.emulator.term;
        if (term.columns(), term.screen_lines()) == (cols, rows) {
            return false;
        }
        term.resize(TermSize::new(cols, rows));
        if let Some(pty) = &mut self.pty {
            pty.on_resize(window_size(cols, rows, cell));
        }
        true
    }

    /// Takes `cols` x `rows`, or asks tmux for them.
    fn fit(&mut self, cols: usize, rows: usize, cell: Size<Pixels>) {
        match &self.sizer {
            None => {
                self.resize(cols, rows, cell);
            }
            Some(sizer) if self.asked != (cols, rows) => {
                self.asked = (cols, rows);
                let clamp = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
                sizer(clamp(cols), clamp(rows));
            }
            Some(_) => {}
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
        self.paste_item(&item, cx);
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
        let hovered = self.hovered_link(window.mouse_position(), &window.modifiers());
        self.hovered_link = hovered.clone();
        let view = cx.entity();
        let focus = self.focus.clone();

        div()
            .id(("terminal", cx.entity_id()))
            .size_full()
            .pl(PADDING.width)
            .pt(PADDING.height)
            .bg(bg)
            .when(hovered.is_some(), |el| el.cursor(CursorStyle::PointingHand))
            .track_focus(&self.focus)
            .hover_listener_mode(HoverListenerMode::InputModalityIndependent)
            .on_hover(cx.listener(|this, is_hovered: &bool, window, cx| {
                if *is_hovered {
                    this.update_hover(window.mouse_position(), &window.modifiers(), cx);
                } else if this.hovered_link.take().is_some() {
                    cx.notify();
                }
            }))
            .on_modifiers_changed(
                cx.listener(|this, event: &ModifiersChangedEvent, window, cx| {
                    this.update_hover(window.mouse_position(), &event.modifiers, cx);
                }),
            )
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
                            view.fit(cols, rows, cell);
                            view.emulator
                                .frame(fg, bg, selected, focused, hovered.as_ref())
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

fn link_modifier(modifiers: &Modifiers) -> bool {
    (modifiers.control || modifiers.platform) && !modifiers.shift && !modifiers.alt
}

mod emulator;
mod keys;
mod links;
mod pty;

#[cfg(test)]
pub(crate) mod tests;
