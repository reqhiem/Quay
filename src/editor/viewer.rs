use std::fs;
use std::io::Cursor;
use std::sync::Arc;

use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageReader, Rgba};

use gpui_kit::component::StyledExt as _;
use gpui_kit::component::progress::Progress;

use super::io::{self, Fetched};
use super::*;
use crate::files::{FileOp, FileRequest};

/// Larger files open outside Quay: reading one stalls the tab, and over SSH a 32 MB fetch takes
/// about half a minute on a 10 Mbit/s link.
pub(super) const MAX_IMAGE_BYTES: u64 = 32 << 20;
/// Decoded pixels, across all frames of an animation: 256 MB at 4 bytes each.
const MAX_PIXELS: u64 = 64 << 20;
/// The longest side the GPU atlas takes everywhere; gpui caps SVGs the same. Longer images are
/// scaled down to it.
const MAX_SIDE: u32 = 8192;
/// Between the pane's edge and a fitted image.
const MARGIN: Pixels = px(16.);

/// An image tab's content.
pub(super) struct Viewer {
    /// The file's size, once known.
    pub(super) len: Option<u64>,
    pub(super) state: State,
}

pub(super) enum State {
    /// Bytes fetched so far over SSH.
    Fetching(u64),
    Shown(Picture),
    /// Why it opens outside Quay instead.
    TooLarge(SharedString),
    Failed(SharedString),
}

pub(super) struct Picture {
    pub(super) image: Arc<RenderImage>,
    /// Its size at 100%; an SVG's, or a scaled-down image's, isn't its pixel count.
    size: Size<Pixels>,
}

impl Viewer {
    pub(super) fn new(len: Option<u64>, picture: Result<Picture, State>) -> Self {
        let state = picture.map_or_else(|state| state, State::Shown);
        Self { len, state }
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
}

/// Reads and decodes a local image, refusing one over the size limit before reading it.
pub(super) fn open_local(
    path: &Path,
    svg: Option<&SvgRenderer>,
) -> (Option<u64>, Result<Picture, State>) {
    let len = match fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(e) => return (None, Err(failed(e))),
    };
    if len > MAX_IMAGE_BYTES {
        return (Some(len), Err(too_large(len)));
    }
    let picture = fs::read(path)
        .map_err(failed)
        .and_then(|bytes| decode(&bytes, svg));
    (Some(len), picture)
}

/// Fetches a remote image into the cache, then decodes it.
pub(super) fn open_remote(
    dest: &str,
    path: &Path,
    svg: Option<&SvgRenderer>,
    progress: impl FnMut(u64, u64) -> bool,
) -> (Option<u64>, Result<Picture, State>) {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let local = match io::cache_file(&name) {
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
    if let Some(svg) = svg {
        let image = svg.render_single_frame(bytes, 1.).map_err(failed)?;
        // Rasterized at twice its size, for a sharp result on HiDPI screens.
        let device = image.size(0);
        let size = size(
            px(device.width.0 as f32 / SMOOTH_SVG_SCALE_FACTOR),
            px(device.height.0 as f32 / SMOOTH_SVG_SCALE_FACTOR),
        );
        return Ok(Picture { image, size });
    }
    let format = image::guess_format(bytes)
        .map_err(|_| failed("It isn't in an image format Quay can read."))?;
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
    Ok(Picture {
        image: Arc::new(RenderImage::new(frames)),
        size,
    })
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
    let mut frames = Vec::new();
    // Like gpui, a frame that fails to decode is skipped.
    for mut frame in decoder.into_frames().flatten() {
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

fn bgra(pixels: &mut [u8]) {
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

impl FileView {
    pub(super) fn image_body(&self, viewer: &Viewer, cx: &mut Context<Self>) -> AnyElement {
        let body = div().size_full().bg(cx.theme().sidebar);
        match &viewer.state {
            State::Fetching(done) => {
                let Host::Ssh(dest) = &self.file.host else {
                    return body.into_any_element();
                };
                let fraction = viewer.len.map(|len| *done as f32 / len.max(1) as f32);
                body.child(
                    empty_state(
                        IconName::Loader,
                        format!("Fetching from {dest}"),
                        viewer
                            .len
                            .map(|len| progress(*done, len))
                            .unwrap_or_default()
                            .into(),
                        cx,
                    )
                    .when_some(fraction, |state, fraction| {
                        state.child(
                            Progress::new("fetch")
                                .value(fraction * 100.)
                                .color(cx.theme().primary)
                                .xsmall()
                                .w(rems(12.5))
                                .accessibility_label("Fetching the image"),
                        )
                    }),
                )
            }
            State::Shown(picture) => {
                let (image, natural) = (picture.image.clone(), picture.size);
                body.child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, (), window, _| {
                            let room = size(
                                bounds.size.width - MARGIN * 2.,
                                bounds.size.height - MARGIN * 2.,
                            );
                            let scale = fit(natural, room);
                            let shown = size(natural.width * scale, natural.height * scale);
                            let origin =
                                bounds.center() - point(shown.width / 2., shown.height / 2.);
                            let origin = point(origin.x.round(), origin.y.round());
                            let painted = window.paint_image(
                                bounds,
                                Bounds::new(origin, shown),
                                Corners::default(),
                                image,
                                0,
                                false,
                            );
                            painted.ok();
                        },
                    )
                    .size_full(),
                )
            }
            State::TooLarge(why) => {
                let action = match self.file.host {
                    Host::Local => Button::new("open-outside")
                        .icon(IconName::ExternalLink)
                        .label("Open in system viewer")
                        .on_click(
                            cx.listener(|this, _, _, cx| cx.open_with_system(&this.file.path)),
                        ),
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
                body.child(
                    empty_state(IconName::FileImage, "Too large to preview", why.clone(), cx)
                        .child(action.outline()),
                )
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

/// Figma's Empty state (Centered): an icon, a title, why, then any actions.
fn empty_state(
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
