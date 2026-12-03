use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead as _, Read as _, Write as _};
use std::ops::Range;
use std::process::{Child, Command, Stdio};
use std::thread;

use async_channel::{Receiver, Sender};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use hayro::hayro_syntax::{DecryptionError, LoadPdfError, Pdf, PdfData};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::ImageAlphaType;
use hayro::{PixmapSettings, RenderCache};
use image::{Frame, RgbaImage};
use serde::{Deserialize, Serialize};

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
/// Workers running at once across Quay, opening files or rendering pages, each up to [`LIMITS`].
const WORKERS: usize = 2;
/// The argument that runs Quay as a PDF worker.
pub(crate) const WORKER: &str = "--pdf-worker";
/// What a worker may use: bytes of address space and seconds of CPU. Past either, the kernel ends
/// it, so a hostile PDF fails on its own instead of taking Quay down.
pub(super) const LIMITS: (u64, u64) = (2 << 30, 10);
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
    pub(super) _unlock: Task<()>,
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
    /// The file, which each page's worker opens again.
    data: PdfData,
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

/// A count of slots, each taken until its [`Slot`] drops. The app's global holds [`WORKERS`].
#[derive(Clone)]
pub(super) struct Slots(Sender<()>, Receiver<()>);

impl Global for Slots {}

impl Default for Slots {
    fn default() -> Self {
        Self::new(WORKERS)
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

/// Reads a local PDF, refusing one over the size limit before reading it: its bytes to open, or
/// what shows instead.
pub(super) fn read(path: &Path) -> (Option<u64>, Result<PdfData, Doc>) {
    match read_capped(path, MAX_PDF_BYTES) {
        Err(e) => (None, Err(failed(e))),
        Ok((len, _)) if len > MAX_PDF_BYTES => (Some(len), Err(too_large(len))),
        Ok((len, bytes)) => (Some(len), Ok(bytes.into())),
    }
}

/// Fetches a remote PDF into `local` and reads it; `true` keeps the copy for the system viewer.
pub(super) fn fetch(
    dest: &str,
    path: &Path,
    local: &Path,
    progress: impl FnMut(u64, u64) -> bool,
) -> (Option<u64>, bool, Result<PdfData, Doc>) {
    let result = io::fetch(dest, path, local, MAX_PDF_BYTES, progress);
    fetched(result, local)
}

/// Reads what a fetch copied into `local`, and keeps the copy unless the fetch failed or the file
/// is over the cap. Otherwise it's deleted here, even if the tab that wanted it has closed.
pub(super) fn fetched(
    result: Result<Fetched, String>,
    local: &Path,
) -> (Option<u64>, bool, Result<PdfData, Doc>) {
    let copied = matches!(result, Ok(Fetched::Copied(_)));
    let (len, read) = match result {
        Ok(Fetched::Copied(_)) => read(local),
        Ok(Fetched::TooLarge(len)) => (Some(len), Err(too_large(len))),
        Err(e) => (None, Err(failed(e))),
    };
    let keep = copied && !matches!(read, Err(Doc::TooLarge(_)));
    if !keep {
        let _ = fs::remove_file(local);
    }
    (len, keep, read)
}

/// Opens `data` with `password` in a worker held to `limits`, or says why it can't.
pub(super) async fn open(data: PdfData, password: String, limits: (u64, u64)) -> Doc {
    let request = Request {
        password,
        page: None,
        limits,
    };
    let opened = run(&request, data.clone())
        .await
        .and_then(|reply| serde_json::from_slice::<Opened>(&reply).ok());
    match opened {
        None => failed("Quay's PDF reader failed on it, or ran out of memory or time."),
        Some(Err(None)) => Doc::Locked {
            data,
            wrong: !request.password.is_empty(),
        },
        Some(Err(Some(why))) => failed(why),
        Some(Ok(sizes)) if sizes.is_empty() => failed("It has no pages."),
        Some(Ok(sizes)) => Doc::Shown(Pages {
            data,
            layout: Arc::new(Layout::new(
                sizes.into_iter().map(|(w, h)| size(w, h)).collect(),
            )),
            bitmaps: HashMap::new(),
            rendering: HashMap::new(),
        }),
    }
}

/// Renders page `index` at `scale` in a worker held to `limits`; `None` when it fails on the page.
pub(super) async fn render(
    data: PdfData,
    password: String,
    index: usize,
    scale: f32,
    limits: (u64, u64),
) -> Option<Arc<RenderImage>> {
    let request = Request {
        password,
        page: Some((index, scale)),
        limits,
    };
    let mut pixels = run(&request, data).await?;
    let size = pixels.split_off(pixels.len().checked_sub(8)?);
    let (width, height) = size.split_at(4);
    let image = RgbaImage::from_raw(
        u32::from_le_bytes(width.try_into().ok()?),
        u32::from_le_bytes(height.try_into().ok()?),
        pixels,
    )?;
    Some(Arc::new(RenderImage::new(vec![Frame::new(image)])))
}

/// What a worker does with the PDF that follows it on stdin.
#[derive(Serialize, Deserialize)]
struct Request {
    password: String,
    /// The page to render and its scale; `None` opens the file.
    page: Option<(usize, f32)>,
    /// See [`LIMITS`].
    limits: (u64, u64),
}

/// A worker's answer to opening a file: its pages' sizes, or why it won't open, `None` when a
/// password would open it.
type Opened = Result<Vec<(f32, f32)>, Option<String>>;

/// A worker process, killed and reaped when dropped.
pub(super) struct Worker(pub(super) Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Quay run again as a PDF worker; under test, the test binary's own worker test.
fn worker() -> Command {
    // Not `current_exe()`: once an upgrade replaces Quay on disk, that path is the new build.
    let mut command = Command::new("/proc/self/exe");
    if cfg!(test) {
        command
            .args(["--exact", "editor::tests::pdf_worker", "--nocapture"])
            .env("QUAY_PDF_WORKER", "1");
    } else {
        command.arg(WORKER);
    }
    command
}

/// Runs `request` on `data` in a worker and returns its answer. Dropping the future kills the
/// worker.
async fn run(request: &Request, data: PdfData) -> Option<Vec<u8>> {
    let mut header = serde_json::to_vec(request).ok()?;
    header.push(b'\n');
    let child = worker()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let mut worker = Worker(child.ok()?);
    let (mut stdin, mut stdout) = (worker.0.stdin.take()?, worker.0.stdout.take()?);
    let (send, answer) = async_channel::bounded(1);
    // The pipes block, so they get a thread: the future stays free to be dropped.
    thread::Builder::new()
        .spawn(move || {
            let sent = stdin
                .write_all(&header)
                .and_then(|()| stdin.write_all(data.as_ref()));
            drop(stdin);
            let mut out = Vec::new();
            let read = sent.and_then(|()| stdout.read_to_end(&mut out));
            let _ = send.send_blocking(read.map(|_| out));
        })
        .ok()?;
    let mut out = answer.recv().await.ok()?.ok()?;
    worker.0.wait().ok()?.success().then_some(())?;
    // The length comes last: a test binary run as the worker prints its banner first.
    let len = usize::try_from(u64::from_le_bytes(*out.last_chunk()?)).ok()?;
    let end = out.len() - 8;
    out.truncate(end);
    out.drain(..end.checked_sub(len)?);
    Some(out)
}

/// Runs Quay as a PDF worker: a [`Request`] and the PDF on stdin, the answer on stdout with its
/// length last.
pub(crate) fn serve() -> ! {
    let mut input = std::io::stdin().lock();
    let mut header = Vec::new();
    let answer = input
        .read_until(b'\n', &mut header)
        .ok()
        .and_then(|_| serde_json::from_slice::<Request>(&header).ok())
        .and_then(|request| {
            limit(request.limits).ok()?;
            let mut data = Vec::new();
            input.read_to_end(&mut data).ok()?;
            match request.page {
                None => serde_json::to_vec(&opened(data, &request.password)).ok(),
                Some((index, scale)) => rasterize(data, &request.password, index, scale),
            }
        });
    let mut out = std::io::stdout().lock();
    let written = answer.is_some_and(|answer| {
        out.write_all(&answer)
            .and_then(|()| out.write_all(&(answer.len() as u64).to_le_bytes()))
            .and_then(|()| out.flush())
            .is_ok()
    });
    std::process::exit(if written { 0 } else { 1 })
}

/// Holds the worker to `limits`, makes it the first process the kernel kills when memory runs
/// short, and keeps a crash from dumping core.
fn limit((memory, cpu): (u64, u64)) -> rustix::io::Result<()> {
    use rustix::process::{
        DumpableBehavior, Resource, getrlimit, set_dumpable_behavior, setrlimit,
    };
    // Before going non-dumpable, which makes `/proc/self` root's and this write fail.
    let _ = fs::write("/proc/self/oom_score_adj", "1000");
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    for (resource, cap) in [(Resource::As, memory), (Resource::Cpu, cpu)] {
        let mut limit = getrlimit(resource);
        limit.current = Some(limit.maximum.map_or(cap, |max| max.min(cap)));
        setrlimit(resource, limit)?;
    }
    Ok(())
}

fn opened(data: Vec<u8>, password: &str) -> Opened {
    let pdf =
        Pdf::new_with_password(data, password).map_err(|error| why(error).map(String::from))?;
    Ok(pdf
        .pages()
        .iter()
        .map(|page| {
            let size = page_size(page.render_dimensions());
            (size.width, size.height)
        })
        .collect())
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

/// Page `index` at `scale`, or smaller to stay within the GPU's limit and the pixel budget, as
/// BGRA followed by its width and height.
fn rasterize(data: Vec<u8>, password: &str, index: usize, scale: f32) -> Option<Vec<u8>> {
    let pdf = Pdf::new_with_password(data, password).ok()?;
    let page = pdf.pages().get(index)?;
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
    let pixmap = hayro::render(
        page,
        &RenderCache::new(),
        &Default::default(),
        &Default::default(),
        &settings,
    );
    let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
    if width == 0 || height == 0 {
        return None;
    }
    // The background is opaque, so premultiplied or not is the same.
    let mut pixels = pixmap.take_rgba8(ImageAlphaType::AlphaPremultiplied);
    bgra(&mut pixels);
    pixels.extend(width.to_le_bytes());
    pixels.extend(height.to_le_bytes());
    Some(pixels)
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
                    let (len, keep, read) = fetch(dest, &file.path, &local, progress);
                    (None, len, keep, read)
                }
                _ => {
                    let disk = identity(&file.path);
                    let (len, read) = read(&file.path);
                    (disk, len, true, read)
                }
            }
        });
        let slots = cx.default_global::<Slots>().clone();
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
            let (disk, len, keep, read) = read.await;
            let state = match read {
                Ok(data) => {
                    let _slot = slots.take().await;
                    cx.background_spawn(open(data, password, LIMITS)).await
                }
                Err(state) => state,
            };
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
        let slots = cx.default_global::<Slots>().clone();
        doc._unlock = cx.spawn_in(window, async move |this, cx| {
            let state = {
                let _slot = slots.take().await;
                cx.background_spawn(open(bytes, password.clone(), LIMITS))
                    .await
            };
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
        let password = doc.password.clone();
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
            let (data, password, slots) = (pages.data.clone(), password.clone(), slots.clone());
            let task = cx.spawn_in(window, async move |this, cx| {
                // Dropping the task frees a waiting slot, or kills the worker holding one.
                let slot = slots.take().await;
                let image = cx
                    .background_spawn(async move {
                        let _slot = slot;
                        render(data, password, page, device, LIMITS).await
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
