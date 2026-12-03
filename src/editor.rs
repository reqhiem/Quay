use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::table::{DataTable, TableState};
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::files::{FilesPanel, Tick};
use crate::project::{Host, Location};
use crate::workspace::HEADER_HEIGHT;

actions!(
    editor,
    [
        Save,
        ZoomIn,
        ZoomOut,
        ZoomToFit,
        ZoomToActualSize,
        PanLeft,
        PanRight,
        PanUp,
        PanDown,
        NextPage,
        PreviousPage,
        FirstPage,
        LastPage
    ]
);

const CONTEXT: &str = "FileView";
/// Added to the file view's body while an image or a PDF's pages show.
const IMAGE_CONTEXT: &str = "ImageViewer";
/// Added with the image's context while a PDF's pages show.
const PDF_CONTEXT: &str = "PdfViewer";

pub fn init(cx: &mut App) {
    let image = Some(IMAGE_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("ctrl-s", Save, Some(CONTEXT)),
        KeyBinding::new("+", ZoomIn, image),
        KeyBinding::new("=", ZoomIn, image),
        KeyBinding::new("-", ZoomOut, image),
        KeyBinding::new("0", ZoomToFit, image),
        KeyBinding::new("1", ZoomToActualSize, image),
        KeyBinding::new("left", PanLeft, image),
        KeyBinding::new("right", PanRight, image),
        KeyBinding::new("up", PanUp, image),
        KeyBinding::new("down", PanDown, image),
        KeyBinding::new("pagedown", NextPage, Some(PDF_CONTEXT)),
        KeyBinding::new("pageup", PreviousPage, Some(PDF_CONTEXT)),
        KeyBinding::new("home", FirstPage, Some(PDF_CONTEXT)),
        KeyBinding::new("end", LastPage, Some(PDF_CONTEXT)),
    ]);
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Text,
    Markdown,
    Csv,
    Image,
    Svg,
    Pdf,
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
        "svg" => Kind::Svg,
        "pdf" => Kind::Pdf,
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

/// A rendered stand-in for the source: Markdown as a document, CSV as a table, SVG as an image.
enum Preview {
    Markdown(SharedString),
    Csv(Entity<TableState<Csv>>),
    Image(Viewer),
}

enum Body {
    Loading,
    Text {
        editor: Entity<EditorState>,
        /// `Some` while the rendered view shows instead of the source.
        preview: Option<Preview>,
        crlf: bool,
    },
    Image(Viewer),
    Pdf(Document),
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
    /// Where a drag to pan last was.
    drag: Option<Point<Pixels>>,
    files: Entity<FilesPanel>,
    focus: FocusHandle,
    pdf_wanted: bool,
    _load: Task<()>,
    _render: Task<()>,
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
        // The header shows the file's git status; the files panel's tick checks the file on disk.
        let status = cx.observe(&files, |_, _, cx| cx.notify());
        let tick = cx.subscribe_in(&files, window, |this, _, _: &Tick, window, cx| {
            this.check_disk(window, cx)
        });
        // The GPU keeps a texture per image until it's dropped.
        let release = cx.on_release(|this, cx| {
            for image in this.textures() {
                cx.drop_image(image, None);
            }
        });
        // Quitting doesn't release the view: delete a PDF's local copy here too.
        let quit = cx.on_app_quit(|this, _| {
            if let Some(doc) = this.document_mut() {
                doc.copy = None;
            }
            async {}
        });
        let mut this = Self {
            file,
            root,
            kind,
            body: Body::Loading,
            dirty: false,
            saved: Fingerprint::default(),
            disk: None,
            stale: None,
            drag: None,
            files,
            focus: cx.focus_handle(),
            pdf_wanted: false,
            _load: Task::ready(()),
            _render: Task::ready(()),
            _subscriptions: vec![status, tick, release, quit],
        };
        this.load(false, window, cx);
        this
    }

    pub fn file(&self) -> &Location {
        &self.file
    }

    pub fn set_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.file.path = path;
        if !self.dirty {
            self.kind = kind(&self.file.path);
            self.replace_body(Body::Loading, window, cx);
            self.load(true, window, cx);
        }
        cx.notify();
    }

    pub fn is_readonly(&self) -> bool {
        self.file.host != Host::Local
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Reads the file in the background. Unsaved edits are kept, and flagged, unless `discard`.
    fn load(&mut self, discard: bool, window: &mut Window, cx: &mut Context<Self>) {
        // Opened by the next render, so a tab nobody shows takes no worker.
        self.pdf_wanted = self.kind == Kind::Pdf;
        match self.kind {
            Kind::Image => return self.load_image(window, cx),
            Kind::Pdf => return cx.notify(),
            _ => {}
        }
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

    fn load_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let file = self.file.clone();
        let svg = (extension(&file.path) == "svg").then(|| cx.svg_renderer());
        if file.host != Host::Local {
            let fetching = Viewer::new(None, Err(State::Fetching(0)));
            self.replace_body(Body::Image(fetching), window, cx);
        }
        let (progress, fetched) = async_channel::unbounded();
        let read = cx.background_spawn(async move {
            match &file.host {
                Host::Local => (identity(&file.path), open_local(&file.path, svg.as_ref())),
                Host::Ssh(dest) => {
                    // Dropping the tab drops the receiver, which stops the copy.
                    let progress = |done, len| progress.try_send((done, len)).is_ok();
                    (None, open_remote(dest, &file.path, svg.as_ref(), progress))
                }
            }
        });
        self._load = cx.spawn_in(window, async move |this, cx| {
            while let Ok((done, len)) = fetched.recv().await {
                this.update(cx, |this, cx| {
                    if let Body::Image(viewer) = &mut this.body {
                        *viewer = Viewer::new(Some(len), Err(State::Fetching(done)));
                        cx.notify();
                    }
                })
                .ok();
            }
            let (disk, (len, picture)) = read.await;
            this.update_in(cx, |this, window, cx| {
                // Recorded on failure too: a half-written file is read again once it changes.
                this.disk = disk;
                this.stale = None;
                let mut viewer = Viewer::new(len, picture);
                if !cx.reduce_motion() {
                    viewer.toggle_play();
                }
                // An agent rewriting a screenshot shouldn't reset the view.
                if let Some(old) = this.viewer().filter(|_| this.picture().is_some()) {
                    viewer.keep_view(old);
                }
                this.replace_body(Body::Image(viewer), window, cx);
                cx.notify();
            })
            .ok();
        });
    }

    /// The image viewer on screen: an image's, or an SVG's preview.
    fn viewer(&self) -> Option<&Viewer> {
        match &self.body {
            Body::Image(viewer)
            | Body::Text {
                preview: Some(Preview::Image(viewer)),
                ..
            } => Some(viewer),
            _ => None,
        }
    }

    fn viewer_mut(&mut self) -> Option<&mut Viewer> {
        match &mut self.body {
            Body::Image(viewer)
            | Body::Text {
                preview: Some(Preview::Image(viewer)),
                ..
            } => Some(viewer),
            _ => None,
        }
    }

    /// The decoded image on screen, if any.
    fn picture(&self) -> Option<Arc<RenderImage>> {
        match &self.viewer()?.state {
            State::Shown(picture) => Some(picture.image.clone()),
            _ => None,
        }
    }

    /// The textures on screen: an image's, or a PDF's rendered pages.
    fn textures(&self) -> Vec<Arc<RenderImage>> {
        match self.document() {
            Some(doc) => doc.images(),
            None => self.picture().into_iter().collect(),
        }
    }

    /// Shows `body`, freeing the textures of what it replaces.
    fn replace_body(&mut self, body: Body, window: &mut Window, cx: &mut App) {
        for image in self.textures() {
            cx.drop_image(image, Some(window));
        }
        self.body = body;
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
            // Too large or not UTF-8 to edit, an SVG can still be viewed.
            Err(_) if self.kind == Kind::Svg => return self.load_image(window, cx),
            Err(notice) => {
                self.replace_body(Body::Notice(notice.into()), window, cx);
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
        let text = Body::Text {
            editor,
            preview,
            crlf,
        };
        self.replace_body(text, window, cx);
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

    /// Compares the file with the disk on every tick: a clean buffer or an image reloads
    /// silently, one with unsaved edits, or whose file is gone, gets the banner.
    fn check_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_readonly()
            || !matches!(self.body, Body::Text { .. } | Body::Image(_) | Body::Pdf(_))
        {
            return;
        }
        let now = identity(&self.file.path);
        if now == self.disk {
            if self.stale.take().is_some() {
                cx.notify();
            }
        } else if now.is_some() && !self.dirty {
            // Recorded now, a slow decode isn't started again on every tick. A text keeps the old
            // one until it loads: edits made meanwhile must still conflict with the disk.
            if matches!(self.body, Body::Image(_) | Body::Pdf(_)) {
                self.disk = now;
            }
            // Also when an undo made a flagged buffer clean again.
            self.load(false, window, cx);
        } else if self.stale != Some(now) {
            self.stale = Some(now);
            cx.notify();
        }
    }

    fn preview(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Preview> {
        match self.kind {
            Kind::Markdown => Some(Preview::Markdown(text.to_owned().into())),
            Kind::Csv => {
                let csv = Csv::new(text);
                Some(Preview::Csv(cx.new(|cx| TableState::new(csv, window, cx))))
            }
            Kind::Svg => Some(Preview::Image(self.render_svg(text, window, cx))),
            Kind::Text | Kind::Image | Kind::Pdf => None,
        }
    }

    /// Rasterizes the SVG `text` in the background, into the preview this returns.
    fn render_svg(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) -> Viewer {
        let (bytes, svg) = (text.to_owned().into_bytes(), cx.svg_renderer());
        let len = Some(bytes.len() as u64);
        let render = cx.background_spawn(async move { decode(&bytes, Some(&svg)) });
        self._render = cx.spawn_in(window, async move |this, cx| {
            let picture = render.await;
            this.update(cx, |this, cx| {
                if let Body::Text {
                    preview: Some(Preview::Image(viewer)),
                    ..
                } = &mut this.body
                {
                    let mut rendered = Viewer::new(len, picture);
                    rendered.keep_view(viewer);
                    *viewer = rendered;
                    cx.notify();
                }
            })
            .ok();
        });
        let mut rendering = Viewer::new(len, Err(State::Rendering));
        if let Some(old) = self.viewer() {
            rendering.keep_view(old);
        }
        rendering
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
                if let Some(image) = self.picture() {
                    cx.drop_image(image, Some(window));
                }
                None
            }
            None => {
                self.focus.focus(window, cx);
                let text = editor.read(cx).value();
                self.preview(&text, window, cx)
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
    /// Read-only files are never written.
    pub fn write(&mut self, overwrite: bool, cx: &mut Context<Self>) -> Result<(), SaveError> {
        let Body::Text { editor, .. } = &self.body else {
            return Ok(());
        };
        // The path is the remote's, and a local write would create it on this machine.
        if self.is_readonly() {
            return Ok(());
        }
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
        // Nothing to write, but a save still keeps an editable preview tab open.
        let clean = !self.dirty && !self.is_readonly() && matches!(self.body, Body::Text { .. });
        match self.write(false, cx) {
            Ok(()) if clean => cx.emit(FileEvent::Saved),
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
}

mod confirm;
mod csv;
mod io;
mod pdf;
mod view;
mod viewer;
pub(crate) use confirm::{Choice, confirm};
use csv::Csv;
use io::{Identity, SaveError, identity, read, save_file};
use pdf::Document;
pub(crate) use pdf::{WORKER as PDF_WORKER, serve as serve_pdf};
use viewer::{State, Viewer, decode, open_local, open_remote};

#[cfg(test)]
mod tests;
