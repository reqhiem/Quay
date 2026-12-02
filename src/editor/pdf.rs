use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};

use async_channel::{Receiver, Sender};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf, PdfData};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::{PixmapSettings, RenderCache};
use image::{Frame, RgbaImage};

use super::io::{self, Fetched};
use super::viewer::{
    MARGIN, MAX_SIDE, Zoomable, bgra, empty_state, fetching, human, opening, read_capped,
};
use super::*;

/// Larger PDFs open outside Quay: the whole file stays in memory while it shows, and over SSH
/// 128 MB takes about two minutes on a 10 Mbit/s link.
pub(super) const MAX_PDF_BYTES: u64 = 128 << 20;
/// Between pages, in points at 100%.
const GAP: f32 = 16.;
/// Left and right of the pages at fit width; above and below, `MARGIN`.
const SIDE: Pixels = px(40.);
/// A page's bitmap holds at most this many pixels, 64 MB. Zooming in further scales it up.
const MAX_PAGE_PIXELS: f32 = (16 << 20) as f32;
/// The largest page the PDF format allows, in points.
const MAX_PAGE: f32 = 14_400.;
/// Pages rendering at once across Quay. A render can't be stopped once it starts, so a page the
/// renderer never finishes holds a worker thread: at most this many can.
const RENDERS: usize = 2;
/// What a page of a malformed size shows as: US Letter.
const LETTER: Size<f32> = Size {
    width: 612.,
    height: 792.,
};

/// A PDF tab's content. It outlives a reload, which keeps the page, the zoom and the password.
pub(super) struct Document {
    /// The file's size, once known.
    pub(super) len: Option<u64>,
    pub(super) state: Doc,
    /// None fits the width.
    zoom: Option<f32>,
    /// The point of the pages at the pane's top-left margin, in points at 100%: a resize keeps it.
    pub(super) pos: Point<f32>,
    /// The page the header shows: the one jumped to, or the one at the top after a scroll.
    pub(super) page: usize,
    /// The pane, as last painted.
    pane: Rc<Cell<Bounds<Pixels>>>,
    /// What opened the file, tried again when it reloads.
    password: String,
    /// A remote file's local copy, which the system viewer opens once fetched. It's here from
    /// the fetch's start, so quitting midway deletes it too.
    pub(super) copy: Option<CacheCopy>,
    pub(super) page_field: Entity<InputState>,
    pub(super) password_field: Entity<InputState>,
    /// Trying a password, apart from loading so neither cancels the other.
    _unlock: Task<()>,
    _subscriptions: [Subscription; 2],
}

pub(super) enum Doc {
    /// Bytes fetched so far over SSH.
    Fetching(u64),
    Opening,
    /// Encrypted: the bytes wait for a password; `wrong` once one didn't open them.
    Locked {
        data: PdfData,
        wrong: bool,
    },
    Shown(Pages),
    /// Why it opens outside Quay instead.
    TooLarge(SharedString),
    Failed(SharedString),
}

pub(super) struct Pages {
    pdf: Arc<Pdf>,
    pub(super) layout: Arc<Layout>,
    /// The pages in view and next to it, as last rendered.
    bitmaps: HashMap<usize, Bitmap>,
    rendering: HashMap<usize, Task<()>>,
}

struct Bitmap {
    /// The device scale it was rendered for, even when the pixel budget capped it.
    scale: f32,
    /// `None` when the renderer failed on the page.
    image: Option<Arc<RenderImage>>,
}

impl Pages {
    fn images(&self) -> impl Iterator<Item = Arc<RenderImage>> + '_ {
        self.bitmaps
            .values()
            .filter_map(|bitmap| bitmap.image.clone())
    }
}

/// The pages stacked top to bottom, centred across, in points at 100%.
pub(super) struct Layout {
    sizes: Vec<Size<f32>>,
    tops: Vec<f32>,
    /// The widest page across, all of them down.
    size: Size<f32>,
}

impl Layout {
    pub(super) fn new(sizes: Vec<Size<f32>>) -> Self {
        let tops = sizes
            .iter()
            .scan(0., |top, page| {
                let this = *top;
                *top += page.height + GAP;
                Some(this)
            })
            .collect::<Vec<_>>();
        let width = sizes.iter().map(|page| page.width).fold(0., f32::max);
        let height = sizes
            .last()
            .map_or(0., |page| tops[tops.len() - 1] + page.height);
        Self {
            sizes,
            tops,
            size: size(width, height),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.sizes.len()
    }

    /// The scale that fits the widest page in `pane`, margins aside.
    pub(super) fn fit(&self, pane: Size<Pixels>) -> f32 {
        // Before the first paint the pane is empty.
        ((pane.width - SIDE * 2.).as_f32() / self.size.width).max(0.01)
    }

    /// `pos` moved back as far as the pages overflow `pane` at `scale`.
    pub(super) fn clamp(&self, pos: Point<f32>, scale: f32, pane: Size<Pixels>) -> Point<f32> {
        let overflow = |len: f32, pane: Pixels, margin: Pixels| {
            ((len * scale + (margin * 2.).as_f32() - pane.as_f32()) / scale).max(0.)
        };
        point(
            pos.x.clamp(0., overflow(self.size.width, pane.width, SIDE)),
            pos.y
                .clamp(0., overflow(self.size.height, pane.height, MARGIN)),
        )
    }

    /// Where the first page's top-left paints: centred across when the pages fit the width.
    pub(super) fn origin(
        &self,
        pos: Point<f32>,
        scale: f32,
        pane: Bounds<Pixels>,
    ) -> Point<Pixels> {
        let width = px(self.size.width * scale);
        let x = if width + SIDE * 2. <= pane.size.width {
            (pane.size.width - width) / 2.
        } else {
            SIDE - px(pos.x * scale)
        };
        pane.origin + point(x, MARGIN - px(pos.y * scale))
    }

    pub(super) fn bounds(&self, page: usize, origin: Point<Pixels>, scale: f32) -> Bounds<Pixels> {
        let page_size = self.sizes[page];
        let x = (self.size.width - page_size.width) / 2.;
        Bounds::new(
            origin + point(px(x * scale), px(self.tops[page] * scale)),
            size(px(page_size.width * scale), px(page_size.height * scale)),
        )
    }

    /// The pages any part of which shows in `pane`.
    pub(super) fn visible(
        &self,
        pos: Point<f32>,
        scale: f32,
        pane: Bounds<Pixels>,
    ) -> Range<usize> {
        let origin = self.origin(pos, scale, pane);
        let at = |y: Pixels| (y - origin.y).as_f32() / scale;
        let (top, bottom) = (at(pane.top()), at(pane.bottom()));
        let first = self.page_at(top);
        first..self.tops.partition_point(|&page| page < bottom).max(first)
    }

    /// The page at `y` points down, or above it when `y` falls in a gap.
    pub(super) fn page_at(&self, y: f32) -> usize {
        self.tops.partition_point(|&top| top <= y).saturating_sub(1)
    }

    /// The page at the top of `pane`, or the last once scrolled to the end.
    pub(super) fn current(&self, pos: Point<f32>, scale: f32, pane: Size<Pixels>) -> usize {
        let end = self.clamp(point(0., f32::MAX), scale, pane).y;
        if end > 0. && pos.y >= end {
            self.len() - 1
        } else {
            self.page_at(pos.y)
        }
    }

    pub(super) fn top(&self, page: usize) -> f32 {
        self.tops[page]
    }
}

impl Document {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FileView>) -> Self {
        let page_field = cx.new(|cx| InputState::new(window, cx));
        let password_field = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Password")
        });
        let enter = |event: &InputEvent| matches!(event, InputEvent::PressEnter { .. });
        let subscriptions = [
            cx.subscribe_in(&page_field, window, move |this, _, event, window, cx| {
                if enter(event) {
                    this.go_to_typed(window, cx);
                }
            }),
            cx.subscribe_in(
                &password_field,
                window,
                move |this, _, event, window, cx| {
                    if enter(event) {
                        this.unlock(window, cx);
                    }
                },
            ),
        ];
        Self {
            len: None,
            state: Doc::Opening,
            zoom: None,
            pos: Point::default(),
            page: 0,
            pane: Rc::default(),
            password: String::new(),
            copy: None,
            page_field,
            password_field,
            _unlock: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn layout(&self) -> Option<&Arc<Layout>> {
        match &self.state {
            Doc::Shown(pages) => Some(&pages.layout),
            _ => None,
        }
    }

    /// The textures of the rendered pages.
    pub(super) fn images(&self) -> Vec<Arc<RenderImage>> {
        match &self.state {
            Doc::Shown(pages) => pages.images().collect(),
            _ => Vec::new(),
        }
    }

    /// Shows `state`, freeing the textures of the pages it replaces.
    pub(super) fn set_state(&mut self, state: Doc, window: &mut Window, cx: &mut App) {
        for image in self.images() {
            cx.drop_image(image, Some(window));
        }
        self.state = state;
        if let Some(layout) = self.layout() {
            self.page = self.page.min(layout.len() - 1);
        }
    }

    /// Jumps to the top of `page`, or of the last page past it.
    pub(super) fn go_to(&mut self, page: usize) {
        let Some(layout) = self.layout().cloned() else {
            return;
        };
        let page = page.min(layout.len() - 1);
        self.pos.y = layout.top(page);
        self.pan(Point::default());
        self.page = page;
    }

    fn scale_now(&self) -> Option<f32> {
        self.scale(self.zoom)
    }
}

impl Zoomable for Document {
    fn zoom(&self) -> Option<f32> {
        self.zoom
    }

    fn scale(&self, zoom: Option<f32>) -> Option<f32> {
        let layout = self.layout()?;
        Some(zoom.unwrap_or_else(|| layout.fit(self.pane.get().size)))
    }

    fn zoom_to(&mut self, zoom: Option<f32>, anchor: Point<Pixels>) {
        let (Some(old), Some(new), Some(layout)) =
            (self.scale_now(), self.scale(zoom), self.layout().cloned())
        else {
            return;
        };
        let pane = self.pane.get();
        let origin = layout.origin(layout.clamp(self.pos, old, pane.size), old, pane);
        let at = pane.center() + anchor;
        // The point of the pages under the anchor stays there.
        let kept = point(
            (at.x - origin.x).as_f32() / old,
            (at.y - origin.y).as_f32() / old,
        );
        let edge = pane.origin + point(SIDE, MARGIN) - at;
        self.zoom = zoom;
        self.pos = point(
            edge.x.as_f32() / new + kept.x,
            edge.y.as_f32() / new + kept.y,
        );
        self.pan(Point::default());
    }

    fn pan(&mut self, by: Point<Pixels>) {
        let (Some(scale), Some(layout)) = (self.scale_now(), self.layout().cloned()) else {
            return;
        };
        let pane = self.pane.get().size;
        let moved = point(
            self.pos.x - by.x.as_f32() / scale,
            self.pos.y - by.y.as_f32() / scale,
        );
        self.pos = layout.clamp(moved, scale, pane);
        self.page = layout.current(self.pos, scale, pane);
    }

    fn pane(&self) -> Bounds<Pixels> {
        self.pane.get()
    }
}

/// A count of slots, each taken until its [`Slot`] drops. The app's global holds [`RENDERS`].
#[derive(Clone)]
pub(super) struct Slots(Sender<()>, Receiver<()>);

impl Global for Slots {}

impl Default for Slots {
    fn default() -> Self {
        Self::new(RENDERS)
    }
}

impl Slots {
    pub(super) fn new(count: usize) -> Self {
        let (take, free) = async_channel::bounded(count);
        Self(take, free)
    }

    /// Waits for a free slot.
    pub(super) async fn take(&self) -> Slot {
        // Both ends live in `self`, so the channel never closes.
        let _ = self.0.send(()).await;
        Slot(self.1.clone())
    }
}

pub(super) struct Slot(Receiver<()>);

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = self.0.try_recv();
    }
}

/// A remote file's local copy, deleted with it.
pub(super) struct CacheCopy(pub(super) PathBuf);

impl Drop for CacheCopy {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Reads a local PDF and opens it, refusing one over the size limit before reading it.
pub(super) fn read(path: &Path, password: &str) -> (Option<u64>, Doc) {
    match read_capped(path, MAX_PDF_BYTES) {
        Err(e) => (None, failed(e)),
        Ok((len, _)) if len > MAX_PDF_BYTES => (Some(len), too_large(len)),
        Ok((len, bytes)) => (Some(len), open(bytes.into(), password)),
    }
}

/// Fetches a remote PDF into `local` and opens it; `true` keeps the copy for the system viewer.
pub(super) fn fetch(
    dest: &str,
    path: &Path,
    local: &Path,
    password: &str,
    progress: impl FnMut(u64, u64) -> bool,
) -> (Option<u64>, bool, Doc) {
    let result = io::fetch(dest, path, local, MAX_PDF_BYTES, progress);
    fetched(result, local, password)
}

/// Opens what a fetch copied into `local`, and keeps the copy unless the fetch failed or the file
/// is over the cap. Otherwise it's deleted here, even if the tab that wanted it has closed.
pub(super) fn fetched(
    result: Result<Fetched, String>,
    local: &Path,
    password: &str,
) -> (Option<u64>, bool, Doc) {
    let copied = matches!(result, Ok(Fetched::Copied(_)));
    let (len, doc) = match result {
        Ok(Fetched::Copied(_)) => read(local, password),
        Ok(Fetched::TooLarge(len)) => (Some(len), too_large(len)),
        Err(e) => (None, failed(e)),
    };
    let keep = copied && !matches!(doc, Doc::TooLarge(_));
    if !keep {
        let _ = fs::remove_file(local);
    }
    (len, keep, doc)
}

/// Opens `data` with `password`, or says why it can't.
pub(super) fn open(data: PdfData, password: &str) -> Doc {
    // A malformed file may panic the parser: it fails, not the app.
    let opened = panic::catch_unwind(AssertUnwindSafe(|| {
        Pdf::new_with_password(data.clone(), password)
    }));
    let pdf = match opened {
        Err(_) => return failed("Quay's PDF reader failed on it."),
        Ok(Err(error)) => {
            return match why(error) {
                Some(why) => failed(why),
                None => Doc::Locked {
                    data,
                    wrong: !password.is_empty(),
                },
            };
        }
        Ok(Ok(pdf)) => pdf,
    };
    let sizes = pdf
        .pages()
        .iter()
        .map(|page| page_size(page.render_dimensions()))
        .collect::<Vec<_>>();
    if sizes.is_empty() {
        return failed("It has no pages.");
    }
    Doc::Shown(Pages {
        pdf: Arc::new(pdf),
        layout: Arc::new(Layout::new(sizes)),
        bitmaps: HashMap::new(),
        rendering: HashMap::new(),
    })
}

/// Why a PDF won't open, or `None` when a password would open it.
pub(super) fn why(error: LoadPdfError) -> Option<&'static str> {
    match error {
        LoadPdfError::Decryption(DecryptionError::PasswordProtected) => None,
        LoadPdfError::Decryption(DecryptionError::UnsupportedAlgorithm) => {
            Some("It's encrypted in a way Quay can't read.")
        }
        LoadPdfError::Decryption(_) => Some("Its encryption is damaged."),
        LoadPdfError::Invalid => Some("It isn't a valid PDF, or it's damaged."),
    }
}

/// A page's size in points, scaled down whole to the largest the format allows. hayro makes each
/// side at least 1 point; one too large for `f32` shows as US Letter.
pub(super) fn page_size((width, height): (f32, f32)) -> Size<f32> {
    if !(width.is_finite() && height.is_finite()) {
        return LETTER;
    }
    let fit = (MAX_PAGE / width.max(height)).min(1.);
    size(width * fit, height * fit)
}

/// The page typed in the go-to field, numbered from 1 and clamped to the `count` pages; `None`
/// for anything but digits.
pub(super) fn parse_page(text: &str, count: usize) -> Option<usize> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let page = text.parse::<usize>().unwrap_or(usize::MAX);
    Some(page.clamp(1, count) - 1)
}

/// Rasterizes page `index` at `scale`, or smaller to stay within the GPU's limit and the pixel
/// budget; `None` when the renderer fails on it.
fn render_page(pdf: &Pdf, index: usize, scale: f32) -> Option<Arc<RenderImage>> {
    let page = pdf.pages().get(index)?;
    let pixmap = panic::catch_unwind(AssertUnwindSafe(|| {
        // The page's own size, not the one shown: the renderer sizes the bitmap from it.
        let (width, height) = page.render_dimensions();
        let scale = (scale * page_size((width, height)).width / width)
            .min(MAX_SIDE as f32 / width.max(height))
            .min((MAX_PAGE_PIXELS / (width * height)).sqrt());
        let settings = PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: WHITE,
        };
        hayro::render(
            page,
            &RenderCache::new(),
            &Default::default(),
            &Default::default(),
            &settings,
        )
    }))
    .ok()?;
    let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    if width == 0 || height == 0 {
        return None;
    }
    // The background is opaque, so premultiplied or not is the same.
    let mut pixels = pixmap.take_rgba8(ImageAlphaType::AlphaPremultiplied);
    bgra(&mut pixels);
    let image = RgbaImage::from_raw(width, height, pixels)?;
    Some(Arc::new(RenderImage::new(vec![Frame::new(image)])))
}

fn too_large(len: u64) -> Doc {
    Doc::TooLarge(
        format!(
            "{}. PDFs over {} open outside Quay.",
            human(len),
            human(MAX_PDF_BYTES)
        )
        .into(),
    )
}

fn failed(error: impl std::fmt::Display) -> Doc {
    Doc::Failed(error.to_string().into())
}

impl FileView {
    pub(super) fn document(&self) -> Option<&Document> {
        match &self.body {
            Body::Pdf(doc) => Some(doc),
            _ => None,
        }
    }

    pub(super) fn document_mut(&mut self) -> Option<&mut Document> {
        match &mut self.body {
            Body::Pdf(doc) => Some(doc),
            _ => None,
        }
    }

    /// Reads, or fetches, the PDF in the background. A local one keeps showing until the new
    /// read is ready.
    pub(super) fn load_pdf(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.document().is_none() {
            let doc = Document::new(window, cx);
            self.replace_body(Body::Pdf(doc), window, cx);
        }
        let file = self.file.clone();
        let Some(doc) = self.document_mut() else {
            return;
        };
        let password = doc.password.clone();
        let mut local = None;
        if file.host != Host::Local {
            doc.copy = None;
            match io::cache_file(&file.path) {
                Ok(path) => local = Some(path),
                Err(e) => {
                    doc.set_state(failed(e), window, cx);
                    return;
                }
            }
            doc.copy = local.clone().map(CacheCopy);
            doc.set_state(Doc::Fetching(0), window, cx);
        }
        let (progress, fetched) = async_channel::unbounded();
        let read = cx.background_spawn(async move {
            match (&file.host, local) {
                (Host::Ssh(dest), Some(local)) => {
                    // Dropping the tab drops the receiver, which stops the copy.
                    let progress = |done, len| progress.try_send((done, len)).is_ok();
                    let (len, keep, doc) = fetch(dest, &file.path, &local, &password, progress);
                    (None, len, keep, doc)
                }
                _ => {
                    let disk = identity(&file.path);
                    let (len, doc) = read(&file.path, &password);
                    (disk, len, true, doc)
                }
            }
        });
        self._load = cx.spawn_in(window, async move |this, cx| {
            while let Ok((done, len)) = fetched.recv().await {
                this.update_in(cx, |this, window, cx| {
                    if let Some(doc) = this.document_mut() {
                        doc.len = Some(len);
                        doc.set_state(Doc::Fetching(done), window, cx);
                        cx.notify();
                    }
                })
                .ok();
            }
            let (disk, len, keep, state) = read.await;
            this.update_in(cx, |this, window, cx| {
                // Recorded on failure too: a half-written file is read again once it changes.
                this.disk = disk;
                this.stale = None;
                if let Some(doc) = this.document_mut() {
                    doc.len = len;
                    if !keep {
                        doc.copy = None;
                    }
                    doc.set_state(state, window, cx);
                    cx.notify();
                }
            })
            .ok();
        });
    }

    /// Tries the typed password in the background, without reading the file again.
    pub(super) fn unlock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc) = self.document_mut() else {
            return;
        };
        let Doc::Locked { data, .. } = &doc.state else {
            return;
        };
        let (data, bytes) = (data.clone(), data.clone());
        let password = doc.password_field.read(cx).value().to_string();
        let tried = password.clone();
        let open = cx.background_spawn(async move { open(bytes, &tried) });
        doc._unlock = cx.spawn_in(window, async move |this, cx| {
            let state = open.await;
            this.update_in(cx, |this, window, cx| {
                let Some(doc) = this.document_mut() else {
                    return;
                };
                // A reload brought other bytes meanwhile.
                let same = |now: &PdfData| std::ptr::eq::<[u8]>(now.as_ref(), data.as_ref());
                if !matches!(&doc.state, Doc::Locked { data: now, .. } if same(now)) {
                    return;
                }
                let shown = matches!(state, Doc::Shown(_));
                if shown {
                    doc.password = password;
                }
                doc.set_state(state, window, cx);
                // The password field is gone: give the keys to the pages.
                if shown {
                    this.focus.focus(window, cx);
                }
                cx.notify();
            })
            .ok();
        });
    }

    /// Jumps to the page typed in the header, then gives the keys back to the pages.
    fn go_to_typed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc) = self.document_mut() else {
            return;
        };
        let Some(count) = doc.layout().map(|layout| layout.len()) else {
            return;
        };
        if let Some(page) = parse_page(&doc.page_field.read(cx).value(), count) {
            doc.go_to(page);
        }
        let text = (doc.page + 1).to_string();
        doc.page_field
            .update(cx, |field, cx| field.set_value(text, window, cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Shows the page in view in the go-to field, unless it's being typed in.
    pub(super) fn sync_page_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc) = self.document().filter(|doc| doc.layout().is_some()) else {
            return;
        };
        let (field, text) = (doc.page_field.clone(), (doc.page + 1).to_string());
        if !field.focus_handle(cx).is_focused(window) && field.read(cx).value() != text {
            field.update(cx, |field, cx| field.set_value(text, window, cx));
        }
    }

    fn turn(&mut self, cx: &mut Context<Self>, to: impl FnOnce(&Document) -> usize) {
        if let Some(doc) = self.document_mut() {
            let page = to(doc);
            doc.go_to(page);
            cx.notify();
        }
    }

    /// Page by page, and to either end, by key.
    pub(super) fn on_pdf_actions(root: Div, cx: &mut Context<Self>) -> Div {
        root.on_action(cx.listener(|this, _: &NextPage, _, cx| this.turn(cx, |doc| doc.page + 1)))
            .on_action(cx.listener(|this, _: &PreviousPage, _, cx| {
                this.turn(cx, |doc| doc.page.saturating_sub(1))
            }))
            .on_action(cx.listener(|this, _: &FirstPage, _, cx| this.turn(cx, |_| 0)))
            .on_action(cx.listener(|this, _: &LastPage, _, cx| this.turn(cx, |_| usize::MAX)))
    }

    /// Renders the pages in view, and one on each side, in the background, and frees the others.
    pub(super) fn render_pages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc) = self.document_mut() else {
            return;
        };
        let (pane, pos) = (doc.pane.get(), doc.pos);
        let Some(scale) = doc.scale_now() else {
            return;
        };
        let Doc::Shown(pages) = &mut doc.state else {
            return;
        };
        // The pages in view aren't known until the first paint.
        if pane.size.width <= px(0.) || pane.size.height <= px(0.) {
            return;
        }
        let layout = &pages.layout;
        let view = layout.visible(layout.clamp(pos, scale, pane.size), scale, pane);
        let near = view.start.saturating_sub(1)..(view.end + 1).min(layout.len());
        let device = scale * window.scale_factor();
        pages.bitmaps.retain(|page, bitmap| {
            let keep = near.contains(page);
            if !keep && let Some(image) = bitmap.image.take() {
                cx.drop_image(image, Some(&mut *window));
            }
            keep
        });
        pages.rendering.retain(|page, _| near.contains(page));
        let slots = cx.default_global::<Slots>().clone();
        for page in near {
            let current = pages
                .bitmaps
                .get(&page)
                .is_some_and(|bitmap| (bitmap.scale - device).abs() <= device * 0.01);
            if current || pages.rendering.contains_key(&page) {
                continue;
            }
            let (pdf, slots) = (pages.pdf.clone(), slots.clone());
            let task = cx.spawn_in(window, async move |this, cx| {
                // Dropping the task frees a waiting slot; a running render keeps its slot.
                let slot = slots.take().await;
                let image = cx
                    .background_spawn(async move {
                        let _slot = slot;
                        render_page(&pdf, page, device)
                    })
                    .await;
                this.update_in(cx, |this, window, cx| {
                    this.rendered(
                        page,
                        Bitmap {
                            scale: device,
                            image,
                        },
                        window,
                        cx,
                    )
                })
                .ok();
            });
            pages.rendering.insert(page, task);
        }
    }

    fn rendered(
        &mut self,
        page: usize,
        bitmap: Bitmap,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Document {
            state: Doc::Shown(pages),
            ..
        }) = self.document_mut()
        else {
            return;
        };
        pages.rendering.remove(&page);
        // The old bitmap showed, scaled, until this one was ready.
        if let Some(old) = pages.bitmaps.insert(page, bitmap).and_then(|old| old.image) {
            cx.drop_image(old, Some(window));
        }
        cx.notify();
    }

    /// "Page [3] of 12", once the pages show.
    pub(super) fn page_nav(&self, cx: &App) -> Option<Div> {
        let doc = self.document()?;
        let count = doc.layout()?.len();
        let muted = cx.theme().muted_foreground;
        Some(
            h_flex()
                .gap_1p5()
                .child(div().text_color(muted).child("Page"))
                .child(
                    Input::new(&doc.page_field)
                        .xsmall()
                        .w(rems(2.25))
                        .aria_label(format!("Page, of {count}")),
                )
                .child(div().text_color(muted).child(format!("of {count}"))),
        )
    }

    /// The copy the system viewer opens: the file itself, or a remote file's local copy once
    /// fetched.
    pub(super) fn system_copy(&self) -> Option<Option<PathBuf>> {
        let doc = self.document()?;
        Some(match &self.file.host {
            Host::Local => Some(self.file.path.clone()),
            Host::Ssh(_) => doc
                .copy
                .as_ref()
                .filter(|_| !matches!(doc.state, Doc::Fetching(_)))
                .map(|copy| copy.0.clone()),
        })
    }

    pub(super) fn pdf_body(
        &self,
        doc: &Document,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let body = div().size_full().bg(theme.sidebar);
        match &doc.state {
            Doc::Opening => body.child(opening(self.name(), cx)),
            Doc::Fetching(done) => {
                let Host::Ssh(dest) = &self.file.host else {
                    return body.into_any_element();
                };
                body.child(fetching(dest, *done, doc.len, cx))
            }
            Doc::Locked { wrong, .. } => {
                let danger = theme.danger;
                let field = v_flex()
                    .w(rems(13.75))
                    .gap_1p5()
                    .child(
                        Input::new(&doc.password_field)
                            .prefix(
                                Icon::new(IconName::Lock)
                                    .size_3p5()
                                    .text_color(theme.muted_foreground),
                            )
                            .aria_label("Password")
                            .when(*wrong, |input| {
                                input.focus_bordered(false).border_color(danger)
                            }),
                    )
                    .when(*wrong, |field| {
                        field.child(div().text_xs().text_color(danger).child("Wrong password"))
                    });
                let unlock = Button::new("unlock")
                    .primary()
                    .label("Unlock")
                    .on_click(cx.listener(|this, _, window, cx| this.unlock(window, cx)));
                body.child(
                    empty_state(
                        IconName::FileLock,
                        "Password required",
                        format!("{} is encrypted.", self.name()).into(),
                        cx,
                    )
                    .child(h_flex().gap_2().items_start().child(field).child(unlock)),
                )
            }
            Doc::Shown(pages) => self.pages(doc, pages, body, window, cx),
            Doc::TooLarge(why) => body.child(self.too_large(IconName::FileText, why.clone(), cx)),
            Doc::Failed(why) => body.child(empty_state(
                IconName::TriangleAlert,
                "Can't open this PDF",
                why.clone(),
                cx,
            )),
        }
        .into_any_element()
    }

    fn pages(
        &self,
        doc: &Document,
        pages: &Pages,
        body: Div,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = cx.theme();
        let (surface, border, muted) = (theme.group_box, theme.border, theme.muted_foreground);
        let ring = self.focus.is_focused(window) && window.last_input_was_keyboard();
        let layout = pages.layout.clone();
        let images = pages
            .bitmaps
            .iter()
            .map(|(page, bitmap)| (*page, bitmap.image.clone()))
            .collect::<HashMap<_, _>>();
        let (zoom, pos, pane) = (doc.zoom, doc.pos, doc.pane.clone());
        body.border_1()
            .when(ring, |body| body.border_color(theme.ring))
            .when(self.drag.is_some(), |body| body.cursor_grabbing())
            .on_scroll(cx.listener(Self::scroll_image))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::start_drag))
            .on_mouse_move(cx.listener(Self::drag_image))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::end_drag))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, cx| {
                        // The fitted scale, and so the pages to render, change with the pane.
                        if pane.replace(bounds).size != bounds.size {
                            window.request_animation_frame();
                        }
                        let scale = zoom.unwrap_or_else(|| layout.fit(bounds.size));
                        let pos = layout.clamp(pos, scale, bounds.size);
                        let origin = layout.origin(pos, scale, bounds);
                        let mask = Some(ContentMask { bounds });
                        window.with_content_mask(mask, |window| {
                            for page in layout.visible(pos, scale, bounds) {
                                let at = layout.bounds(page, origin, scale);
                                let at = Bounds::new(
                                    point(at.origin.x.round(), at.origin.y.round()),
                                    at.size,
                                );
                                if let Some(Some(image)) = images.get(&page) {
                                    let painted = window.paint_image(
                                        bounds,
                                        at,
                                        Corners::default(),
                                        image.clone(),
                                        0,
                                        false,
                                    );
                                    painted.ok();
                                    continue;
                                }
                                window.paint_quad(quad(
                                    at,
                                    px(0.),
                                    surface,
                                    px(1.),
                                    border,
                                    BorderStyle::default(),
                                ));
                                // Rendering, or failed on this page.
                                let icon = match images.get(&page) {
                                    Some(None) => IconName::TriangleAlert,
                                    _ => IconName::Loader,
                                };
                                let side = px(20.);
                                let center = at.intersect(&bounds).center();
                                let icon_at = Bounds::new(
                                    center - point(side / 2., side / 2.),
                                    size(side, side),
                                );
                                let painted = window.paint_svg(
                                    icon_at,
                                    icon.path(),
                                    None,
                                    TransformationMatrix::unit(),
                                    muted,
                                    cx,
                                );
                                painted.ok();
                            }
                        });
                    },
                )
                .size_full(),
            )
    }
}
