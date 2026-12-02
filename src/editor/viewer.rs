use std::cell::Cell;
use std::fs;
use std::io::{Cursor, Read as _};
use std::sync::Arc;
use std::time::{Duration, Instant};

use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageReader, Rgba};

use gpui_kit::component::StyledExt as _;
use gpui_kit::component::progress::Progress;

use super::io::{self, Fetched};
use super::*;
use crate::files::{FileOp, FileRequest};
use crate::preferences::segmented;

/// Larger files open outside Quay: reading one stalls the tab, and over SSH a 32 MB fetch takes
/// about half a minute on a 10 Mbit/s link.
pub(super) const MAX_IMAGE_BYTES: u64 = 32 << 20;
/// Decoded pixels, across all frames of an animation: 256 MB at 4 bytes each.
const MAX_PIXELS: u64 = 64 << 20;
/// The longest side the GPU atlas takes everywhere; gpui caps SVGs the same. Longer images are
/// scaled down to it.
pub(super) const MAX_SIDE: u32 = 8192;
/// Between the pane's edge and a fitted image.
pub(super) const MARGIN: Pixels = px(16.);
const ZOOM_STEP: f32 = 1.25;
/// Zooming out stops here, or at what fits if that's smaller.
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 32.;
const PAN_STEP: Pixels = px(40.);

/// An image tab's content.
pub(super) struct Viewer {
    /// The file's size, once known.
    pub(super) len: Option<u64>,
    pub(super) state: State,
    /// None fits the image to the pane.
    pub(super) zoom: Option<f32>,
    /// The image centre's distance from the pane's.
    pub(super) offset: Point<Pixels>,
    /// The pane, as last painted.
    pub(super) pane: Rc<Cell<Bounds<Pixels>>>,
    clock: Clock,
}

/// An animation's place in its loop.
#[derive(Clone, Copy)]
enum Clock {
    Playing(Instant),
    Paused(Duration),
}

pub(super) enum State {
    /// Bytes fetched so far over SSH.
    Fetching(u64),
    /// An SVG's source, being rasterized.
    Rendering,
    Shown(Picture),
    /// Why it opens outside Quay instead.
    TooLarge(SharedString),
    Failed(SharedString),
}

pub(super) struct Picture {
    pub(super) image: Arc<RenderImage>,
    /// Its size at 100%; an SVG's, or a scaled-down image's, isn't its pixel count.
    size: Size<Pixels>,
    /// How long each frame shows.
    delays: Vec<Duration>,
}

impl Picture {
    fn new(image: Arc<RenderImage>, size: Size<Pixels>) -> Self {
        let delays = (0..image.frame_count())
            .map(|i| image.delay(i).into())
            .collect();
        Self {
            image,
            size,
            delays,
        }
    }
}

impl Viewer {
    pub(super) fn new(len: Option<u64>, picture: Result<Picture, State>) -> Self {
        let state = picture.map_or_else(|state| state, State::Shown);
        Self {
            len,
            state,
            zoom: None,
            offset: Point::default(),
            pane: Rc::default(),
            clock: Clock::Paused(Duration::ZERO),
        }
    }

    pub(super) fn animated(&self) -> bool {
        self.picture()
            .is_some_and(|picture| picture.delays.len() > 1)
    }

    pub(super) fn playing(&self) -> bool {
        self.animated() && matches!(self.clock, Clock::Playing(_))
    }

    /// Takes over `old`'s zoom, pan and playback, for the same file read again.
    pub(super) fn keep_view(&mut self, old: &Viewer) {
        self.zoom = old.zoom;
        self.offset = old.offset;
        self.clock = old.clock;
        self.pane = old.pane.clone();
    }

    pub(super) fn toggle_play(&mut self) {
        self.clock = match self.clock {
            Clock::Playing(start) => Clock::Paused(start.elapsed()),
            Clock::Paused(elapsed) => Clock::Playing(Instant::now() - elapsed),
        };
    }

    fn frame(&self) -> usize {
        let elapsed = match self.clock {
            Clock::Playing(start) => start.elapsed(),
            Clock::Paused(elapsed) => elapsed,
        };
        self.picture()
            .map_or(0, |picture| frame_at(&picture.delays, elapsed))
    }

    /// The header's "1920 × 1080 · 248 KB", or only the size until the image shows.
    pub(super) fn label(&self) -> Option<String> {
        let len = self.len.map(human);
        let State::Shown(picture) = &self.state else {
            return len;
        };
        let (w, h) = (picture.size.width.as_f32(), picture.size.height.as_f32());
        let pixels = format!("{w:.0} × {h:.0}");
        Some(len.map_or_else(|| pixels.clone(), |len| format!("{pixels} · {len}")))
    }

    fn picture(&self) -> Option<&Picture> {
        match &self.state {
            State::Shown(picture) => Some(picture),
            _ => None,
        }
    }

    fn pannable(&self) -> bool {
        let pane = self.pane.get().size;
        self.picture().is_some_and(|picture| {
            let shown = place(picture.size, self.zoom, self.offset, self.pane.get()).size;
            shown.width > pane.width || shown.height > pane.height
        })
    }
}

/// What the zoom controls, keys and pointer act on.
pub(super) trait Zoomable {
    /// None fits.
    fn zoom(&self) -> Option<f32>;

    /// The scale at `zoom`, once something shows.
    fn scale(&self, zoom: Option<f32>) -> Option<f32>;

    /// Zooms to `zoom`, or to fit, keeping still the point under `anchor`, which is relative to
    /// the pane's centre.
    fn zoom_to(&mut self, zoom: Option<f32>, anchor: Point<Pixels>);

    /// Moves the content by `by`, as far as it overflows the pane.
    fn pan(&mut self, by: Point<Pixels>);

    /// The pane, as last painted.
    fn pane(&self) -> Bounds<Pixels>;

    /// Zooms by `factor`, at most down to what fits or the minimum, whichever is smaller.
    fn zoom_by(&mut self, factor: f32, anchor: Point<Pixels>) {
        let (Some(scale), Some(fitted)) = (self.scale(self.zoom()), self.scale(None)) else {
            return;
        };
        let zoom = (scale * factor).clamp(MIN_ZOOM.min(fitted), MAX_ZOOM.max(fitted));
        self.zoom_to(Some(zoom), anchor);
    }
}

impl Zoomable for Viewer {
    fn zoom(&self) -> Option<f32> {
        self.zoom
    }

    fn scale(&self, zoom: Option<f32>) -> Option<f32> {
        let picture = self.picture()?;
        Some(zoom.unwrap_or_else(|| fit(picture.size, room(self.pane.get().size))))
    }

    fn zoom_to(&mut self, zoom: Option<f32>, anchor: Point<Pixels>) {
        let (Some(old), Some(new)) = (self.scale(self.zoom), self.scale(zoom)) else {
            return;
        };
        if old <= 0. {
            return;
        }
        self.zoom = zoom;
        self.offset = anchor - (anchor - self.offset) * (new / old);
        self.pan(Point::default());
    }

    fn pan(&mut self, by: Point<Pixels>) {
        let Some(picture) = self.picture() else {
            return;
        };
        let pane = self.pane.get();
        let placed = place(picture.size, self.zoom, self.offset + by, pane);
        self.offset = placed.center() - pane.center();
    }

    fn pane(&self) -> Bounds<Pixels> {
        self.pane.get()
    }
}

/// Reads and decodes a local image, refusing one over the size limit before reading it.
pub(super) fn open_local(
    path: &Path,
    svg: Option<&SvgRenderer>,
) -> (Option<u64>, Result<Picture, State>) {
    match read_capped(path, MAX_IMAGE_BYTES) {
        Err(e) => (None, Err(failed(e))),
        Ok((len, _)) if len > MAX_IMAGE_BYTES => (Some(len), Err(too_large(len))),
        Ok((len, bytes)) => (Some(len), decode(&bytes, svg)),
    }
}

/// The file's length and, within `cap`, its bytes.
pub(super) fn read_capped(path: &Path, cap: u64) -> std::io::Result<(u64, Vec<u8>)> {
    let file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len > cap {
        return Ok((len, Vec::new()));
    }
    let mut bytes = Vec::new();
    // One byte past the cap catches a file that grew since its size was read.
    file.take(cap + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64, bytes))
}

/// Fetches a remote image into the cache, then decodes it.
pub(super) fn open_remote(
    dest: &str,
    path: &Path,
    svg: Option<&SvgRenderer>,
    progress: impl FnMut(u64, u64) -> bool,
) -> (Option<u64>, Result<Picture, State>) {
    let local = match io::cache_file(path) {
        Ok(local) => local,
        Err(e) => return (None, Err(failed(e))),
    };
    let fetched = io::fetch(dest, path, &local, MAX_IMAGE_BYTES, progress);
    let bytes = fs::read(&local);
    let _ = fs::remove_file(&local);
    match fetched {
        Ok(Fetched::Copied(len)) => (
            Some(len),
            bytes.map_err(failed).and_then(|bytes| decode(&bytes, svg)),
        ),
        Ok(Fetched::TooLarge(len)) => (Some(len), Err(too_large(len))),
        Err(e) => (None, Err(failed(e))),
    }
}

pub(super) fn too_large(len: u64) -> State {
    State::TooLarge(
        format!(
            "{}. Images over {} open outside Quay.",
            human(len),
            human(MAX_IMAGE_BYTES)
        )
        .into(),
    )
}

fn failed(error: impl std::fmt::Display) -> State {
    State::Failed(error.to_string().into())
}

/// Decodes `bytes` into BGRA frames as gpui's `img` does, within the pixel budget. An SVG is
/// rasterized with `svg`.
pub(super) fn decode(bytes: &[u8], svg: Option<&SvgRenderer>) -> Result<Picture, State> {
    let (format, picture) = match svg {
        Some(svg) => ("SVG".to_owned(), rasterize(bytes, svg)),
        None => {
            let format = image::guess_format(bytes)
                .map_err(|_| failed("It isn't in an image format Quay can read."))?;
            let name = format.extensions_str().first().copied().unwrap_or("image");
            (name.to_uppercase(), decode_as(bytes, format))
        }
    };
    picture.map_err(|state| match state {
        State::Failed(why) => failed(format!(
            "Not a valid {format}: {}.",
            why.trim_end_matches('.')
        )),
        state => state,
    })
}

fn rasterize(bytes: &[u8], svg: &SvgRenderer) -> Result<Picture, State> {
    let image = svg.render_single_frame(bytes, 1.).map_err(failed)?;
    // Rasterized at twice its size, for a sharp result on HiDPI screens.
    let device = image.size(0);
    let size = size(
        px(device.width.0 as f32 / SMOOTH_SVG_SCALE_FACTOR),
        px(device.height.0 as f32 / SMOOTH_SVG_SCALE_FACTOR),
    );
    Ok(Picture::new(image, size))
}

fn decode_as(bytes: &[u8], format: image::ImageFormat) -> Result<Picture, State> {
    let (frames, size) = match format {
        image::ImageFormat::Gif => animation(GifDecoder::new(Cursor::new(bytes)).map_err(failed)?)?,
        image::ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(Cursor::new(bytes)).map_err(failed)?;
            if decoder.has_animation() {
                decoder
                    .set_background_color(Rgba([0, 0, 0, 0]))
                    .map_err(failed)?;
                animation(decoder)?
            } else {
                still(decoder)?
            }
        }
        format => still(
            ImageReader::with_format(Cursor::new(bytes), format)
                .into_decoder()
                .map_err(failed)?,
        )?,
    };
    Ok(Picture::new(Arc::new(RenderImage::new(frames)), size))
}

fn still(mut decoder: impl ImageDecoder) -> Result<(Vec<Frame>, Size<Pixels>), State> {
    let (w, h) = decoder.dimensions();
    within(w, h, 1)?;
    let orientation = decoder.orientation().map_err(failed)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(failed)?;
    image.apply_orientation(orientation);
    let size = size(px(image.width() as f32), px(image.height() as f32));
    if image.width().max(image.height()) > MAX_SIDE {
        image = image.resize(MAX_SIDE, MAX_SIDE, FilterType::Triangle);
    }
    let mut pixels = image.into_rgba8();
    bgra(&mut pixels);
    Ok((vec![Frame::new(pixels)], size))
}

fn animation<'a>(
    decoder: impl AnimationDecoder<'a> + ImageDecoder,
) -> Result<(Vec<Frame>, Size<Pixels>), State> {
    let (w, h) = decoder.dimensions();
    // Unlike a still, frames aren't scaled down to what the GPU takes.
    if w.max(h) > MAX_SIDE {
        return Err(State::TooLarge(
            format!("{w} × {h}. Animations over {MAX_SIDE} pixels on a side open outside Quay.")
                .into(),
        ));
    }
    let mut frames = Vec::new();
    // A bad frame ends the animation: the GIF decoder can't step past one, and yields its error
    // again forever.
    for mut frame in decoder.into_frames().map_while(Result::ok) {
        within(w, h, frames.len() + 1)?;
        bgra(frame.buffer_mut());
        frames.push(frame);
    }
    if frames.is_empty() {
        return Err(failed("None of its frames could be decoded."));
    }
    Ok((frames, size(px(w as f32), px(h as f32))))
}

/// Refuses `frames` frames of `w` × `h` over the pixel budget.
pub(super) fn within(w: u32, h: u32, frames: usize) -> Result<(), State> {
    if u64::from(w) * u64::from(h) * frames as u64 <= MAX_PIXELS {
        return Ok(());
    }
    let what = match frames {
        1 => format!("{w} × {h}"),
        n => format!("{w} × {h}, {n} frames or more"),
    };
    Err(State::TooLarge(
        format!("{what}. Images over 64 megapixels open outside Quay.").into(),
    ))
}

pub(super) fn bgra(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
}

/// "248 KB", "8.4 MB", "212 MB".
pub(super) fn human(bytes: u64) -> String {
    const KB: u64 = 1 << 10;
    const MB: u64 = 1 << 20;
    match bytes {
        ..KB => format!("{bytes} B"),
        KB..MB => format!("{:.0} KB", bytes as f64 / KB as f64),
        _ => {
            let mb = bytes as f64 / MB as f64;
            if mb < 10. {
                format!("{mb:.1} MB")
            } else {
                format!("{mb:.0} MB")
            }
        }
    }
}

/// "3.2 of 8.4 MB": the unit once when both share it.
fn progress(done: u64, total: u64) -> String {
    let (done, total) = (human(done), human(total));
    match done.split_once(' ') {
        Some((n, unit)) if total.ends_with(unit) => format!("{n} of {total}"),
        _ => format!("{done} of {total}"),
    }
}

/// The scale that fits `image` in `room`, never enlarging it.
pub(super) fn fit(image: Size<Pixels>, room: Size<Pixels>) -> f32 {
    (room.width / image.width)
        .min(room.height / image.height)
        .clamp(0., 1.)
}

/// The frame showing `elapsed` into an animation's loop. Like browsers, a delay of 10 ms or less
/// counts as 100 ms.
pub(super) fn frame_at(delays: &[Duration], elapsed: Duration) -> usize {
    let delay = |&delay: &Duration| {
        if delay <= Duration::from_millis(10) {
            Duration::from_millis(100)
        } else {
            delay
        }
    };
    let total = delays.iter().map(delay).sum::<Duration>().as_nanos();
    if total == 0 {
        return 0;
    }
    let mut left = elapsed.as_nanos() % total;
    for (i, delay) in delays.iter().map(delay).enumerate() {
        if left < delay.as_nanos() {
            return i;
        }
        left -= delay.as_nanos();
    }
    0
}

fn room(pane: Size<Pixels>) -> Size<Pixels> {
    size(pane.width - MARGIN * 2., pane.height - MARGIN * 2.)
}

/// Where an image of `natural` size paints in `pane`: at `zoom` or fitted, centred, then moved by
/// `offset` as far as it overflows the pane.
pub(super) fn place(
    natural: Size<Pixels>,
    zoom: Option<f32>,
    offset: Point<Pixels>,
    pane: Bounds<Pixels>,
) -> Bounds<Pixels> {
    let scale = zoom.unwrap_or_else(|| fit(natural, room(pane.size)));
    let shown = size(natural.width * scale, natural.height * scale);
    let slack = |shown: Pixels, pane: Pixels| ((shown - pane) / 2.).max(px(0.));
    let (x, y) = (
        slack(shown.width, pane.size.width),
        slack(shown.height, pane.size.height),
    );
    let offset = point(offset.x.clamp(-x, x), offset.y.clamp(-y, y));
    let origin = pane.center() + offset - point(shown.width / 2., shown.height / 2.);
    Bounds::new(origin, shown)
}

impl FileView {
    pub(super) fn zoomable(&self) -> Option<&dyn Zoomable> {
        match &self.body {
            Body::Pdf(doc) => Some(doc),
            _ => self.viewer().map(|viewer| viewer as _),
        }
    }

    fn zoomable_mut(&mut self) -> Option<&mut dyn Zoomable> {
        match &mut self.body {
            Body::Pdf(doc) => Some(doc),
            Body::Image(viewer)
            | Body::Text {
                preview: Some(Preview::Image(viewer)),
                ..
            } => Some(viewer),
            _ => None,
        }
    }

    fn update_viewer(&mut self, cx: &mut Context<Self>, update: impl FnOnce(&mut dyn Zoomable)) {
        if let Some(viewer) = self.zoomable_mut() {
            update(viewer);
            cx.notify();
        }
    }

    /// Zoom and pan by key, while an image shows.
    pub(super) fn on_image_actions(root: Div, cx: &mut Context<Self>) -> Div {
        let center = Point::default();
        let pan = |by: Point<Pixels>| move |viewer: &mut dyn Zoomable| viewer.pan(by);
        root.on_action(cx.listener(move |this, _: &ZoomIn, _, cx| {
            this.update_viewer(cx, |v| v.zoom_by(ZOOM_STEP, center))
        }))
        .on_action(cx.listener(move |this, _: &ZoomOut, _, cx| {
            this.update_viewer(cx, |v| v.zoom_by(ZOOM_STEP.recip(), center))
        }))
        .on_action(cx.listener(move |this, _: &ZoomToFit, _, cx| {
            this.update_viewer(cx, |v| v.zoom_to(None, center))
        }))
        .on_action(cx.listener(move |this, _: &ZoomToActualSize, _, cx| {
            this.update_viewer(cx, |v| v.zoom_to(Some(1.), center))
        }))
        .on_action(cx.listener(move |this, _: &PanLeft, _, cx| {
            this.update_viewer(cx, pan(point(PAN_STEP, px(0.))))
        }))
        .on_action(cx.listener(move |this, _: &PanRight, _, cx| {
            this.update_viewer(cx, pan(point(-PAN_STEP, px(0.))))
        }))
        .on_action(cx.listener(move |this, _: &PanUp, _, cx| {
            this.update_viewer(cx, pan(point(px(0.), PAN_STEP)))
        }))
        .on_action(cx.listener(move |this, _: &PanDown, _, cx| {
            this.update_viewer(cx, pan(point(px(0.), -PAN_STEP)))
        }))
    }

    /// Play or pause, Fit | 100%, then − 66% +, once something shows.
    pub(super) fn image_controls(&self, cx: &mut Context<Self>) -> Option<Div> {
        let zoomable = self.zoomable()?;
        let (zoom, scale) = (zoomable.zoom(), zoomable.scale(zoomable.zoom())?);
        let (animated, playing) = self
            .viewer()
            .map_or((false, false), |v| (v.animated(), v.playing()));
        let entity = cx.entity();
        let presets = [(None, "Fit", None), (Some(1.), "100%", None)];
        let center = Point::default();
        let (icon, play) = if playing {
            (IconName::Pause, "Pause")
        } else {
            (IconName::Play, "Play")
        };
        Some(
            h_flex()
                .gap_1()
                .when(animated, |row| {
                    row.child(
                        Button::new("play")
                            .icon(icon)
                            .ghost()
                            .xsmall()
                            .accessibility_label(play)
                            .tooltip(play)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(viewer) = this.viewer_mut() {
                                    viewer.toggle_play();
                                    cx.notify();
                                }
                            })),
                    )
                })
                .child(
                    segmented("zoom", None, &presets, zoom, false, cx, move |zoom, cx| {
                        entity.update(cx, |this, cx| {
                            this.update_viewer(cx, |v| v.zoom_to(zoom, center))
                        })
                    })
                    .h_6()
                    .w(rems(6.5)),
                )
                .child(
                    Button::new("zoom-out")
                        .icon(IconName::Minus)
                        .ghost()
                        .xsmall()
                        .accessibility_label("Zoom out")
                        .tooltip_with_action("Zoom out", &ZoomOut, Some(IMAGE_CONTEXT))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_viewer(cx, |v| v.zoom_by(ZOOM_STEP.recip(), center))
                        })),
                )
                .child(
                    div()
                        .w(rems(2.25))
                        .text_center()
                        .child(format!("{:.0}%", scale * 100.)),
                )
                .child(
                    Button::new("zoom-in")
                        .icon(IconName::Plus)
                        .ghost()
                        .xsmall()
                        .accessibility_label("Zoom in")
                        .tooltip_with_action("Zoom in", &ZoomIn, Some(IMAGE_CONTEXT))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_viewer(cx, |v| v.zoom_by(ZOOM_STEP, center))
                        })),
                ),
        )
    }

    /// Ctrl+scroll zooms at the pointer; scrolling alone pans.
    pub(super) fn scroll_image(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = event.delta.pixel_delta(window.line_height());
        self.update_viewer(cx, |viewer| {
            if event.modifiers.control {
                let anchor = event.position - viewer.pane().center();
                viewer.zoom_by(2f32.powf(delta.y.as_f32() / 200.), anchor);
            } else {
                viewer.pan(delta);
            }
        });
    }

    pub(super) fn drag_image(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(last) = self.drag else {
            return;
        };
        if event.pressed_button == Some(MouseButton::Left) {
            self.drag = Some(event.position);
            self.update_viewer(cx, |viewer| viewer.pan(event.position - last));
        } else {
            self.drag = None;
            cx.notify();
        }
    }

    pub(super) fn start_drag(
        &mut self,
        event: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drag = Some(event.position);
        cx.notify();
    }

    pub(super) fn end_drag(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.drag = None;
        cx.notify();
    }

    /// "Too large to preview", and a way to open the file outside Quay.
    pub(super) fn too_large(
        &self,
        icon: IconName,
        why: SharedString,
        cx: &mut Context<Self>,
    ) -> Div {
        let action = match self.file.host {
            Host::Local => Button::new("open-outside")
                .icon(IconName::ExternalLink)
                .label("Open in system viewer")
                .on_click(cx.listener(|this, _, _, cx| cx.open_with_system(&this.file.path))),
            Host::Ssh(_) => Button::new("download")
                .icon(IconName::Download)
                .label("Download…")
                .on_click(cx.listener(|this, _, _, cx| {
                    let request = FileRequest {
                        op: FileOp::Download,
                        path: this.file.path.clone(),
                        is_dir: false,
                    };
                    this.files.update(cx, |_, cx| cx.emit(request));
                })),
        };
        empty_state(icon, "Too large to preview", why, cx).child(action.outline())
    }

    pub(super) fn image_body(
        &self,
        viewer: &Viewer,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body = div().size_full().bg(cx.theme().sidebar);
        match &viewer.state {
            State::Rendering => body.child(opening(self.name(), cx)),
            State::Fetching(done) => {
                let Host::Ssh(dest) = &self.file.host else {
                    return body.into_any_element();
                };
                body.child(fetching(dest, *done, viewer.len, cx))
            }
            State::Shown(picture) => {
                let (image, natural) = (picture.image.clone(), picture.size);
                let (zoom, offset, pane) = (viewer.zoom, viewer.offset, viewer.pane.clone());
                let (frame, playing) = (viewer.frame(), viewer.playing());
                let ring = self.focus.is_focused(window) && window.last_input_was_keyboard();
                body.border_1()
                    .when(ring, |body| body.border_color(cx.theme().ring))
                    .when(viewer.pannable(), |body| {
                        if self.drag.is_some() {
                            body.cursor_grabbing()
                        } else {
                            body.cursor_grab()
                        }
                    })
                    .on_scroll(cx.listener(Self::scroll_image))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::start_drag))
                    .on_mouse_move(cx.listener(Self::drag_image))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::end_drag))
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, (), window, _| {
                                // The fitted scale the header shows changes with the pane.
                                let resized = pane.replace(bounds).size != bounds.size;
                                if resized || (playing && window.is_window_active()) {
                                    window.request_animation_frame();
                                }
                                let placed = place(natural, zoom, offset, bounds);
                                let origin =
                                    point(placed.origin.x.round(), placed.origin.y.round());
                                let painted = window.paint_image(
                                    bounds,
                                    Bounds::new(origin, placed.size),
                                    Corners::default(),
                                    image,
                                    frame,
                                    false,
                                );
                                painted.ok();
                            },
                        )
                        .size_full(),
                    )
            }
            State::TooLarge(why) => {
                body.child(self.too_large(IconName::FileImage, why.clone(), cx))
            }
            State::Failed(why) => body.child(empty_state(
                IconName::ImageOff,
                "Can't show this image",
                why.clone(),
                cx,
            )),
        }
        .into_any_element()
    }
}

/// "Opening a.png", faded in late: a quick load shows nothing, only a real wait does.
pub(super) fn opening(name: String, cx: &App) -> impl IntoElement {
    let late = |t: f32| ((t - 0.5) * 2.).max(0.);
    empty_state(IconName::Loader, format!("Opening {name}"), "".into(), cx).with_animation(
        "opening",
        Animation::new(Duration::from_millis(400)).with_easing(late),
        |state, delta| state.opacity(delta),
    )
}

/// "Fetching from devbox", with the bytes `done` of `len` once known.
pub(super) fn fetching(dest: &str, done: u64, len: Option<u64>, cx: &App) -> Div {
    let title = format!("Fetching from {dest}");
    let description = len.map(|len| progress(done, len)).unwrap_or_default();
    empty_state(IconName::Loader, title.clone(), description.into(), cx).when_some(
        len,
        |state, len| {
            state.child(
                Progress::new("fetch")
                    .value(done as f32 / len.max(1) as f32 * 100.)
                    .color(cx.theme().primary)
                    .xsmall()
                    .w(rems(12.5))
                    .accessibility_label(title),
            )
        },
    )
}

/// Figma's Empty state (Centered): an icon, a title, why, then any actions.
pub(super) fn empty_state(
    icon: IconName,
    title: impl Into<SharedString>,
    description: SharedString,
    cx: &App,
) -> Div {
    let muted = cx.theme().muted_foreground;
    v_flex()
        .size_full()
        .p_4()
        .items_center()
        .justify_center()
        .gap_3()
        .child(Icon::new(icon).size_7().text_color(muted))
        .child(div().text_xl().font_semibold().child(title.into()))
        .child(
            div()
                .w(rems(27.5))
                .max_w_full()
                .text_sm()
                .text_center()
                .text_color(muted)
                .child(description),
        )
}
