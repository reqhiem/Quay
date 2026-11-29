use std::cell::Cell;
use std::fmt;
use std::fs;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::SystemTime;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::files::{FilesPanel, Tick};
use crate::project::{Host, Location};
use crate::workspace::HEADER_HEIGHT;
use crate::worktree;

actions!(editor, [Save]);

const CONTEXT: &str = "FileView";
/// Larger files show a notice: a 2 MB file stalls the UI for about 2 s while the editor lays it out.
const MAX_BYTES: u64 = 1024 * 1024;

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("ctrl-s", Save, Some(CONTEXT))]);
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Text,
    Markdown,
    Csv,
    Image,
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn kind(path: &Path) -> Kind {
    match extension(path).as_str() {
        "md" | "markdown" => Kind::Markdown,
        "csv" => Kind::Csv,
        ext if Img::extensions().contains(&ext) => Kind::Image,
        _ => Kind::Text,
    }
}

/// What the header names the language; syntect picks the grammar from the extension itself.
fn language_label(path: &Path) -> String {
    match extension(path).as_str() {
        "" | "txt" => "Plain text".into(),
        "rs" => "Rust".into(),
        "md" | "markdown" => "Markdown".into(),
        "yml" => "YAML".into(),
        "py" => "Python".into(),
        "js" => "JavaScript".into(),
        "ts" => "TypeScript".into(),
        "sh" => "Shell".into(),
        ext => ext.to_uppercase(),
    }
}

/// The file's text, or why it can't be shown. Never lossy: a decoded file may be saved back.
fn read(file: &Location) -> Result<String, String> {
    let path = &file.path;
    let Host::Ssh(dest) = &file.host else {
        return read_local(path);
    };
    let out = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "--", dest, &remote_read(path)])
        .output()
        .map_err(|e| format!("Can't open this file: {e}."))?;
    if !out.status.success() {
        let error = String::from_utf8_lossy(&out.stderr);
        return Err(format!("Can't open this file: {}", error.trim()));
    }
    if out.stdout.len() as u64 > MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    decode(out.stdout)
}

/// The shell command that prints a remote file, cut one byte past the size limit.
fn remote_read(path: &Path) -> String {
    format!(
        "head -c {} -- {}",
        MAX_BYTES + 1,
        worktree::quote(&path.to_string_lossy())
    )
}

const TOO_LARGE: &str = "Can't preview this file: it's larger than 1 MB.";

fn read_local(path: &Path) -> Result<String, String> {
    let len = fs::metadata(path)
        .map_err(|e| format!("Can't open this file: {e}."))?
        .len();
    if len > MAX_BYTES {
        return Err(TOO_LARGE.into());
    }
    decode(fs::read(path).map_err(|e| format!("Can't open this file: {e}."))?)
}

fn decode(bytes: Vec<u8>) -> Result<String, String> {
    const BINARY: &str = "Can't preview this file: it's binary or not UTF-8.";
    if bytes.contains(&0) {
        return Err(BINARY.into());
    }
    String::from_utf8(bytes).map_err(|_| BINARY.into())
}

/// Writes through a temp file in the same directory and renames it over `path`, keeping the
/// file's permissions. A symlink is followed, so the link survives and its target changes.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let permissions = fs::metadata(&path).ok().map(|m| m.permissions());
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("no file name"))?;
    let tmp = path.with_file_name(format!(".{}.quay-save", name.to_string_lossy()));
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// RFC 4180 records: quoted fields may hold commas, newlines and doubled quotes.
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut field) = (Vec::new(), Vec::new(), String::new());
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (true, '"') if chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            (true, '"') => quoted = false,
            (true, c) => field.push(c),
            (false, '"') if field.is_empty() => quoted = true,
            (false, ',') => row.push(std::mem::take(&mut field)),
            (false, '\n') => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            (false, '\r') => {}
            (false, c) => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

/// The first record is the header; rows may be ragged.
struct Csv {
    header: Vec<SharedString>,
    rows: Vec<Vec<SharedString>>,
    columns: usize,
}

impl Csv {
    fn new(text: &str) -> Self {
        let mut records = parse_csv(text)
            .into_iter()
            .map(|r| r.into_iter().map(SharedString::from).collect::<Vec<_>>());
        let header = records.next().unwrap_or_default();
        let rows: Vec<_> = records.collect();
        let columns = rows.iter().map(Vec::len).fold(header.len(), usize::max);
        Self {
            header,
            rows,
            columns,
        }
    }
}

impl TableDelegate for Csv {
    fn columns_count(&self, _: &App) -> usize {
        self.columns
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, ix: usize, _: &App) -> Column {
        // Keyed by index: header names may repeat or be empty.
        Column::new(
            ix.to_string(),
            self.header.get(ix).cloned().unwrap_or_default(),
        )
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        self.rows[row].get(col).cloned().unwrap_or_default()
    }
}

/// A rendered stand-in for the source: Markdown as a document, CSV as a table.
enum Preview {
    Markdown(SharedString),
    Csv(Entity<TableState<Csv>>),
}

enum Body {
    Loading,
    Text {
        editor: Entity<EditorState>,
        /// `Some` while the rendered view shows instead of the source.
        preview: Option<Preview>,
        crlf: bool,
    },
    Image,
    Notice(SharedString),
}

/// A text's length and hash: what the buffer is compared to, to tell whether it is still the
/// loaded or saved text (an undo back to it clears the dirty dot).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Fingerprint {
    len: usize,
    hash: u64,
}

impl Fingerprint {
    fn of(text: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        Self {
            len: text.len(),
            hash: hasher.finish(),
        }
    }
}

/// What a file looked like on disk: enough to notice that someone else wrote it.
// ponytail: mtime and size; an edit that keeps the size within the filesystem's timestamp
// granularity goes unseen. A content hash would catch it, at a reread of every file per tick.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Identity {
    mtime: SystemTime,
    len: u64,
}

/// `None` when the file is missing or can't be inspected.
fn identity(path: &Path) -> Option<Identity> {
    let meta = fs::metadata(path).ok()?;
    Some(Identity {
        mtime: meta.modified().ok()?,
        len: meta.len(),
    })
}

/// Whether writing over `path` would lose someone else's changes: the file is there, and not as
/// it was loaded or last saved. A file deleted since then isn't one; saving recreates it.
fn conflicts(known: Option<Identity>, now: Option<Identity>) -> bool {
    now.is_some() && now != known
}

#[derive(Debug)]
pub enum SaveError {
    /// The file changed on disk since it was loaded or last saved.
    Changed,
    Io(io::Error),
}

impl From<io::Error> for SaveError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Changed => f.write_str("it changed on disk"),
            Self::Io(e) => e.fmt(f),
        }
    }
}

/// Writes `bytes` over `path` unless it changed since `known`, and returns how the file looks now.
fn save_file(
    path: &Path,
    bytes: &[u8],
    known: Option<Identity>,
    overwrite: bool,
) -> Result<Option<Identity>, SaveError> {
    if !overwrite && conflicts(known, identity(path)) {
        return Err(SaveError::Changed);
    }
    write_atomic(path, bytes)?;
    Ok(identity(path))
}

/// A label, whether it is destructive, and what it does once the dialog has closed.
pub(crate) type Choice = (&'static str, bool, Rc<dyn Fn(&mut Window, &mut App)>);

/// Asks before something that can't be undone. Enter never runs a choice: the dialog's focus
/// starts on its text, so Enter cancels, and only a click runs one.
pub(crate) fn confirm(
    window: &mut Window,
    cx: &mut App,
    title: SharedString,
    lines: Vec<SharedString>,
    choices: Vec<Choice>,
) {
    let focus = cx.focus_handle();
    let initial_focus = Cell::new(true);
    window.open_dialog(cx, move |modal, window, cx| {
        if initial_focus.replace(false) {
            focus.focus(window, cx);
        }
        let buttons = choices.iter().map(|(label, danger, run)| {
            let run = Rc::clone(run);
            let button = Button::new(*label)
                .label(*label)
                .on_click(move |_, window, cx| {
                    window.close_dialog(cx);
                    run(window, cx)
                });
            if *danger {
                button.danger()
            } else {
                button.primary()
            }
        });
        modal
            .title(title.clone())
            .close_button(false)
            .w(rems(26.).to_pixels(window.rem_size()))
            .child(
                v_flex()
                    .track_focus(&focus)
                    .text_color(cx.theme().muted_foreground)
                    .children(lines.clone()),
            )
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .children(buttons),
            )
    });
}

pub enum FileEvent {
    Saved,
}

/// A file tab's content: a code editor, a rendered preview, an image, or why it can't be shown.
pub struct FileView {
    /// Files on a remote host open read-only.
    file: Location,
    /// The worktree the file is in; the header shows the path relative to it.
    root: PathBuf,
    kind: Kind,
    body: Body,
    dirty: bool,
    /// The text as loaded or last saved.
    saved: Fingerprint,
    /// The file on disk as loaded or last saved; `None` while not loaded.
    disk: Option<Identity>,
    /// The disk now, when it differs from `disk` and the buffer has unsaved edits or the file
    /// is gone: shown as a banner. `Some(None)` is a deleted file.
    stale: Option<Option<Identity>>,
    files: Entity<FilesPanel>,
    focus: FocusHandle,
    _load: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<FileEvent> for FileView {}

impl FileView {
    pub fn new(
        file: Location,
        root: PathBuf,
        files: Entity<FilesPanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let kind = kind(&file.path);
        let body = if kind == Kind::Image && file.host != Host::Local {
            Body::Notice("Images on remote hosts can't be previewed yet.".into())
        } else if kind == Kind::Image {
            Body::Image
        } else {
            Body::Loading
        };
        // The header shows the file's git status; the files panel's tick checks the file on disk.
        let status = cx.observe(&files, |_, _, cx| cx.notify());
        let tick = cx.subscribe_in(&files, window, |this, _, _: &Tick, window, cx| {
            this.check_disk(window, cx)
        });
        let mut this = Self {
            file,
            root,
            kind,
            body,
            dirty: false,
            saved: Fingerprint::default(),
            disk: None,
            stale: None,
            files,
            focus: cx.focus_handle(),
            _load: Task::ready(()),
            _subscriptions: vec![status, tick],
        };
        if matches!(this.body, Body::Loading) {
            this.load(false, window, cx);
        }
        this
    }

    pub fn file(&self) -> &Location {
        &self.file
    }

    pub fn is_readonly(&self) -> bool {
        self.file.host != Host::Local
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Reads the file in the background. Unsaved edits are kept, and flagged, unless `discard`.
    fn load(&mut self, discard: bool, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.file.clone();
        // Stat before reading: a change in between only costs one more reload.
        let read = cx.background_spawn(async move {
            let disk = (source.host == Host::Local)
                .then(|| identity(&source.path))
                .flatten();
            (disk, read(&source))
        });
        self._load = cx.spawn_in(window, async move |this, cx| {
            let (disk, result) = read.await;
            this.update_in(cx, |this, window, cx| {
                this.loaded(result, disk, discard, window, cx)
            })
            .ok();
        });
    }

    fn loaded(
        &mut self,
        result: Result<String, String>,
        disk: Option<Identity>,
        discard: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dirty && !discard {
            self.stale = Some(disk);
            return cx.notify();
        }
        let was_dirty = self.dirty;
        self.dirty = false;
        self.stale = None;
        let text = match result {
            Ok(text) => text,
            Err(notice) => {
                self.body = Body::Notice(notice.into());
                return cx.notify();
            }
        };
        self.disk = disk;
        // Rewritten with the same text (a touch, a formatter): keep the cursor, scroll and undo.
        if !was_dirty
            && matches!(self.body, Body::Text { .. })
            && Fingerprint::of(&text) == self.saved
        {
            return cx.notify();
        }
        let crlf = text.contains("\r\n");
        // A reload keeps showing the source, or the rendered view, the user was on.
        let preview = match &self.body {
            Body::Text { preview: None, .. } => None,
            _ => self.preview(&text, window, cx),
        };
        let current = match &self.body {
            Body::Text { editor, .. } => Some(editor.clone()),
            _ => None,
        };
        let editor = match current {
            Some(editor) => {
                let focused = editor.focus_handle(cx).is_focused(window);
                editor.update(cx, |editor, cx| {
                    let (cursor, scroll) = (editor.cursor_position(), editor.scroll_offset());
                    editor.set_value(text, window, cx);
                    editor.set_scroll_offset(scroll, cx);
                    // Setting the cursor takes focus, so only when the editor already has it.
                    if focused {
                        editor.set_cursor_position(cursor, window, cx);
                    }
                });
                editor
            }
            None => self.new_editor(text, preview.is_none(), window, cx),
        };
        self.saved = Fingerprint::of(&editor.read(cx).value());
        self.body = Body::Text {
            editor,
            preview,
            crlf,
        };
        cx.notify();
    }

    fn new_editor(
        &mut self,
        text: String,
        focusable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<EditorState> {
        // An extensionless file (Makefile, Dockerfile) is matched by its name.
        let language = match extension(&self.file.path) {
            ext if ext.is_empty() => self
                .file
                .path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            ext => ext,
        };
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(language)
                .default_value(text)
        });
        self._subscriptions.push(
            cx.subscribe(&editor, |this, editor, event: &InputEvent, cx| {
                if !matches!(event, InputEvent::Change) {
                    return;
                }
                // ponytail: hashes the whole buffer when the length matches; at the 1 MB cap
                // that is about a millisecond per keystroke, a rope-level diff would avoid it.
                let state = editor.read(cx);
                let dirty = state.text().len() != this.saved.len
                    || Fingerprint::of(&state.value()) != this.saved;
                if dirty != this.dirty {
                    this.dirty = dirty;
                    cx.notify();
                }
            }),
        );
        // Keep the keyboard where the user left it: on this tab if it had focus.
        if focusable && self.focus.is_focused(window) {
            editor.update(cx, |editor, cx| editor.focus(window, cx));
        }
        editor
    }

    /// Compares the file with the disk on every tick: a clean buffer reloads silently, one with
    /// unsaved edits, or whose file is gone, gets the banner.
    fn check_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_readonly() || !matches!(self.body, Body::Text { .. }) {
            return;
        }
        let now = identity(&self.file.path);
        if now == self.disk {
            if self.stale.take().is_some() {
                cx.notify();
            }
        } else if now.is_some() && !self.dirty {
            // Also when an undo made a flagged buffer clean again.
            self.load(false, window, cx);
        } else if self.stale != Some(now) {
            self.stale = Some(now);
            cx.notify();
        }
    }

    /// The banner for a file that differs from the disk.
    fn banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let found = self.stale?;
        let theme = cx.theme();
        let warning = theme.warning;
        Some(
            h_flex()
                .flex_shrink_0()
                .px_4()
                .py_1p5()
                .gap_2()
                .border_b_1()
                .border_color(theme.border)
                .bg(warning.opacity(0.12))
                .text_xs()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size_3p5()
                        .text_color(warning),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(if found.is_some() {
                            "Changed on disk"
                        } else {
                            "Deleted on disk"
                        }),
                )
                .when(found.is_some(), |row| {
                    row.child(
                        Button::new("reload")
                            .label("Reload")
                            .outline()
                            .xsmall()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.load(true, window, cx)),
                            ),
                    )
                })
                .child(
                    Button::new("keep-mine")
                        .label("Keep mine")
                        .outline()
                        .xsmall()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            // Acknowledged: the disk's state is now the baseline.
                            this.disk = found;
                            this.stale = None;
                            cx.notify();
                        })),
                ),
        )
    }

    fn preview(&self, text: &str, window: &mut Window, cx: &mut Context<Self>) -> Option<Preview> {
        match self.kind {
            Kind::Markdown => Some(Preview::Markdown(text.to_owned().into())),
            Kind::Csv => {
                let csv = Csv::new(text);
                Some(Preview::Csv(cx.new(|cx| TableState::new(csv, window, cx))))
            }
            Kind::Text | Kind::Image => None,
        }
    }

    fn toggle_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Body::Text {
            editor, preview, ..
        } = &self.body
        else {
            return;
        };
        let editor = editor.clone();
        let next = match preview {
            Some(_) => {
                editor.update(cx, |editor, cx| editor.focus(window, cx));
                None
            }
            None => {
                self.focus.focus(window, cx);
                self.preview(&editor.read(cx).value(), window, cx)
            }
        };
        if let Body::Text { preview, .. } = &mut self.body {
            *preview = next;
        }
        cx.notify();
    }

    /// The file's name, for dialogs and messages.
    pub fn name(&self) -> String {
        self.file
            .path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    }

    /// The path relative to the worktree.
    pub fn relative_path(&self) -> String {
        let path = self.file.path.strip_prefix(&self.root);
        path.unwrap_or(&self.file.path).display().to_string()
    }

    /// Saves the editor's text if it changed since it was loaded or last saved. Refuses with
    /// [`SaveError::Changed`] to overwrite a file that changed on disk, unless `overwrite`.
    pub fn write(&mut self, overwrite: bool, cx: &mut Context<Self>) -> Result<(), SaveError> {
        let Body::Text { editor, .. } = &self.body else {
            return Ok(());
        };
        // A clean buffer is written only to recreate a file deleted on disk.
        if !self.dirty && identity(&self.file.path).is_some() {
            return Ok(());
        }
        let text = editor.read(cx).value();
        self.disk = save_file(&self.file.path, text.as_bytes(), self.disk, overwrite)?;
        self.saved = Fingerprint::of(&text);
        self.stale = None;
        self.dirty = false;
        cx.emit(FileEvent::Saved);
        cx.notify();
        Ok(())
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        match self.write(false, cx) {
            Ok(()) => {}
            Err(SaveError::Changed) => {
                let view = cx.entity();
                let overwrite = Rc::new(move |window: &mut Window, cx: &mut App| {
                    view.update(cx, |view, cx| {
                        if let Err(e) = view.write(true, cx) {
                            view.save_failed(&e, window, cx);
                        }
                    })
                });
                confirm(
                    window,
                    cx,
                    format!("Overwrite \"{}\"?", self.name()).into(),
                    vec!["It changed on disk since you opened it.".into()],
                    vec![("Overwrite", true, overwrite)],
                );
            }
            Err(e) => self.save_failed(&e, window, cx),
        }
    }

    fn save_failed(&self, error: &SaveError, window: &mut Window, cx: &mut App) {
        let message = format!("Couldn't save {}: {error}", self.file.path.display());
        window.push_notification(Notification::error(message), cx);
    }

    /// Breadcrumb, git status, then the preview toggle and the file's format.
    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let relative = self
            .file
            .path
            .strip_prefix(&self.root)
            .unwrap_or(&self.file.path);
        let mut parts: Vec<String> = relative
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let name = parts.pop().unwrap_or_default();
        let status = self
            .files
            .read(cx)
            .status(&self.file)
            .map(|status| match status {
                'A' => ("Added", theme.success),
                '?' => ("Untracked", theme.success),
                'D' => ("Deleted", theme.danger),
                'U' => ("Conflict", theme.danger),
                'R' => ("Renamed", theme.warning),
                _ => ("Modified", theme.warning),
            });
        let format = match &self.body {
            Body::Text { crlf, .. } => Some(format!(
                "{} · UTF-8 · {}",
                language_label(&self.file.path),
                if *crlf { "CRLF" } else { "LF" }
            )),
            _ => None,
        };
        let toggle = match &self.body {
            Body::Text {
                preview: Some(_), ..
            } => Some("Edit source"),
            Body::Text { preview: None, .. } if self.kind != Kind::Text => Some("Preview"),
            _ => None,
        };
        h_flex()
            .h(HEADER_HEIGHT)
            .flex_shrink_0()
            .pl_5()
            .pr_4()
            .gap_1p5()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .children(parts.into_iter().flat_map(|part| {
                [
                    div().text_color(muted).child(part),
                    div().text_color(muted).child("/"),
                ]
            }))
            .child(div().min_w_0().truncate().child(name))
            .when_some(status, |row, (word, color)| {
                row.child(div().text_color(color).child(word))
            })
            .child(div().flex_1())
            .when_some(toggle, |row, label| {
                row.child(
                    Button::new("toggle-preview")
                        .label(label)
                        .ghost()
                        .xsmall()
                        .on_click(
                            cx.listener(|this, _, window, cx| this.toggle_preview(window, cx)),
                        ),
                )
            })
            .when_some(format, |row, format| {
                row.child(div().text_color(muted).child(format))
            })
            .when(self.is_readonly(), |row| {
                row.child(Icon::new(IconName::Lock).size_3p5().text_color(muted))
                    .child(div().text_color(muted).child("Read-only"))
            })
    }
}

impl Focusable for FileView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.body {
            Body::Text {
                editor,
                preview: None,
                ..
            } => editor.focus_handle(cx),
            _ => self.focus.clone(),
        }
    }
}

impl Render for FileView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let body = match &self.body {
            Body::Loading => div().into_any_element(),
            Body::Notice(notice) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .text_color(muted)
                .child(Icon::new(IconName::File).size_8())
                .child(notice.clone())
                .into_any_element(),
            Body::Image => div()
                .size_full()
                .p_4()
                .child(
                    img(self.file.path.clone())
                        .size_full()
                        .object_fit(ObjectFit::Contain)
                        .with_fallback(move || {
                            div()
                                .text_color(muted)
                                .child("Can't preview this image.")
                                .into_any_element()
                        }),
                )
                .into_any_element(),
            Body::Text {
                editor,
                preview: None,
                ..
            } => Editor::new(editor)
                .readonly(self.is_readonly())
                .appearance(false)
                .size_full()
                .into_any_element(),
            Body::Text {
                preview: Some(Preview::Markdown(text)),
                ..
            } => TextView::markdown(("markdown", cx.entity_id().as_u64() as usize), text.clone())
                .scrollable(true)
                .size_full()
                .p_5()
                .into_any_element(),
            Body::Text {
                preview: Some(Preview::Csv(table)),
                ..
            } => DataTable::new(table).stripe(true).into_any_element(),
        };
        v_flex()
            .size_full()
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::save))
            .child(self.header(cx))
            .children(self.banner(cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Fingerprint, Kind, SaveError, conflicts, decode, identity, kind, parse_csv, remote_read,
        save_file, write_atomic,
    };
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    #[test]
    fn kind_should_follow_the_extension() {
        assert_eq!(kind(Path::new("src/main.rs")), Kind::Text);
        assert_eq!(kind(Path::new("README.MD")), Kind::Markdown);
        assert_eq!(kind(Path::new("data.csv")), Kind::Csv);
        assert_eq!(kind(Path::new("logo.svg")), Kind::Image);
        assert_eq!(kind(Path::new("Makefile")), Kind::Text);
    }

    #[test]
    fn decode_should_refuse_binary_and_non_utf8() {
        assert!(decode(b"a\0b".to_vec()).is_err());
        assert!(decode(vec![0xff, 0xfe]).is_err());
        assert_eq!(decode(b"a\r\nb".to_vec()).unwrap(), "a\r\nb");
    }

    #[test]
    fn fingerprint_should_match_only_the_same_text() {
        let saved = Fingerprint::of("fn main() {}\n");
        assert_eq!(saved, Fingerprint::of("fn main() {}\n"));
        assert_ne!(saved, Fingerprint::of("fn main() {}"));
        assert_ne!(saved, Fingerprint::of("fn main() {}\r\n"));
        assert_ne!(Fingerprint::of("ab"), Fingerprint::of("ba"));
    }

    #[test]
    fn identity_should_change_with_the_file_and_vanish_with_it() {
        let dir = std::env::temp_dir().join(format!("quay-identity-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let loaded = identity(&file);
        assert!(loaded.is_some());
        assert_eq!(identity(&file), loaded);
        std::fs::write(&file, "bb").unwrap();
        assert_ne!(identity(&file), loaded);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(identity(&file), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn conflicts_should_ignore_deleted_files() {
        let dir = std::env::temp_dir().join(format!("quay-conflict-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let known = identity(&file);
        assert!(!conflicts(known, known));
        std::fs::write(&file, "bb").unwrap();
        assert!(conflicts(known, identity(&file)));
        assert!(!conflicts(known, None));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_file_should_refuse_a_changed_file_unless_told_to_overwrite() {
        let dir = std::env::temp_dir().join(format!("quay-guard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let known = identity(&file);

        // Someone else writes a different length in between.
        std::fs::write(&file, "theirs").unwrap();
        let refused = save_file(&file, b"mine", known, false);
        assert!(matches!(refused, Err(SaveError::Changed)));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs");

        let saved = save_file(&file, b"mine", known, true).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
        assert_eq!(saved, identity(&file));
        // Saved: the new identity is the baseline, so the next save goes through.
        assert!(save_file(&file, b"again", saved, false).is_ok());

        // A deleted file is recreated without asking.
        std::fs::remove_file(&file).unwrap();
        assert!(save_file(&file, b"back", saved, false).is_ok());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "back");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parse_csv_should_handle_quotes_and_newlines() {
        let rows = parse_csv("a,\"b,c\"\r\n\"say \"\"hi\"\"\",\"two\nlines\"\n,last");
        assert_eq!(
            rows,
            [
                vec!["a", "b,c"],
                vec!["say \"hi\"", "two\nlines"],
                vec!["", "last"]
            ]
        );
    }

    #[test]
    fn remote_read_should_print_a_quoted_path_through_a_shell() {
        let dir = std::env::temp_dir().join(format!("quay-read-{}'s", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a b.txt");
        std::fs::write(&file, "hi").unwrap();
        let out = std::process::Command::new("sh")
            .args(["-c", &remote_read(&file)])
            .output()
            .unwrap();
        assert_eq!(out.stdout, b"hi");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn write_atomic_should_keep_permissions_and_symlinks() {
        let dir = std::env::temp_dir().join(format!("quay-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("run.sh");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();
        let link = dir.join("link.sh");
        std::os::unix::fs::symlink(&file, &link).unwrap();

        write_atomic(&link, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert!(link.symlink_metadata().unwrap().is_symlink());
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            2,
            "temp file left behind"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
