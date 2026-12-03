use super::csv::parse_csv;
use super::io::{
    Fetched, SaveError, conflicts, decode, fetch_name, identity, remote_fetch, remote_read,
    save_file, transfer, write_atomic,
};
use super::pdf::{self, Doc};
use super::viewer::{
    self, MAX_IMAGE_BYTES, Picture, State, Viewer, Zoomable as _, fit, frame_at, human, open_local,
    place, within,
};
use super::{FileView, Fingerprint, Kind, kind};
use crate::files::FilesPanel;
use crate::project::{Host, Location};
use gpui_kit::{AppContext as _, Bounds, Point, TestAppContext, WindowOptions, point, px, size};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

#[test]
fn kind_should_follow_the_extension() {
    assert_eq!(kind(Path::new("src/main.rs")), Kind::Text);
    assert_eq!(kind(Path::new("README.MD")), Kind::Markdown);
    assert_eq!(kind(Path::new("data.csv")), Kind::Csv);
    assert_eq!(kind(Path::new("logo.svg")), Kind::Svg);
    assert_eq!(kind(Path::new("out/Report.PDF")), Kind::Pdf);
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

#[gpui_kit::test]
fn write_should_not_create_a_local_file_for_a_read_only_one(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    let dir = std::env::temp_dir().join(format!("quay-readonly-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("remote.txt");
    let (window, view) = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            let files = cx.new(|cx| FilesPanel::new(window, cx));
            let location = Location {
                host: Host::Ssh("quay-test.invalid".into()),
                path: path.clone(),
            };
            cx.new(|cx| FileView::new(location, dir.clone(), files, window, cx))
        })
        .unwrap()
    });
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            view.loaded(Ok("remote".into()), None, true, window, cx);
            assert!(view.write(false, cx).is_ok());
        })
    })
    .unwrap();
    assert!(!path.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(w, h)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

fn shown(picture: Result<Picture, State>) -> Picture {
    match picture {
        Ok(picture) => picture,
        Err(State::Failed(why) | State::TooLarge(why)) => panic!("not shown: {why}"),
        Err(_) => unreachable!(),
    }
}

/// Two blank frames of `w` × `h`.
fn gif(w: u32, h: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    let frame = || image::Frame::new(image::RgbaImage::new(w, h));
    image::codecs::gif::GifEncoder::new(&mut bytes)
        .encode_frames([frame(), frame()])
        .unwrap();
    bytes
}

#[test]
fn decode_should_end_on_a_truncated_gif() {
    let mut bytes = gif(64, 64);
    bytes.truncate(bytes.len() / 2);
    let (done, decoded) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(viewer::decode(&bytes, None).is_ok()));
    let decoded = decoded.recv_timeout(std::time::Duration::from_secs(10));
    assert!(decoded.is_ok(), "decode never returned");
}

#[test]
fn decode_should_refuse_an_animation_wider_than_the_gpu_takes() {
    assert!(matches!(
        viewer::decode(&gif(8193, 1), None),
        Err(State::TooLarge(why)) if why.starts_with("8193 × 1. Animations over 8192")
    ));
}

fn label(len: u64, picture: Result<Picture, State>) -> Option<String> {
    Viewer::new(Some(len), picture).label()
}

#[test]
fn kind_should_route_images_to_the_viewer() {
    assert_eq!(kind(Path::new("shot.PNG")), Kind::Image);
    assert_eq!(kind(Path::new("anim.gif")), Kind::Image);
    assert_eq!(kind(Path::new("notes.txt")), Kind::Text);
}

#[test]
fn decode_should_read_the_size_of_a_png() {
    let picture = shown(viewer::decode(&png(3, 2), None));
    assert_eq!(picture.image.frame_count(), 1);
    assert_eq!(label(2048, Ok(picture)).unwrap(), "3 × 2 · 2 KB");
}

#[test]
fn decode_should_keep_every_frame_of_a_gif() {
    let picture = shown(viewer::decode(&gif(4, 5), None));
    assert_eq!(picture.image.frame_count(), 2);
    assert_eq!(label(10, Ok(picture)).unwrap(), "4 × 5 · 10 B");
}

#[test]
fn decode_should_size_an_svg_at_100_percent() {
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="512" height="256"/>"#;
    let renderer = gpui_kit::SvgRenderer::new(std::sync::Arc::new(()));
    let picture = shown(viewer::decode(svg.as_bytes(), Some(&renderer)));
    assert_eq!(label(3072, Ok(picture)).unwrap(), "512 × 256 · 3 KB");
}

#[test]
fn decode_should_explain_a_broken_image() {
    let mut broken = png(3, 2);
    broken.truncate(40);
    assert!(matches!(
        viewer::decode(&broken, None),
        Err(State::Failed(why)) if why.starts_with("Not a valid PNG: ")
    ));
    assert!(matches!(
        viewer::decode(b"<html>", None),
        Err(State::Failed(why)) if why.contains("isn't in an image format")
    ));
}

#[test]
fn open_local_should_refuse_a_file_over_the_cap_without_reading_it() {
    let dir = std::env::temp_dir().join(format!("quay-cap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("huge.png");
    // Sparse: the size is there, the bytes aren't.
    std::fs::File::create(&file)
        .unwrap()
        .set_len(MAX_IMAGE_BYTES + 1)
        .unwrap();
    let (len, picture) = open_local(&file, None);
    assert_eq!(len, Some(MAX_IMAGE_BYTES + 1));
    assert!(matches!(
        picture,
        Err(State::TooLarge(why)) if why == "32 MB. Images over 32 MB open outside Quay."
    ));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn within_should_count_every_frame_against_the_pixel_budget() {
    assert!(within(8192, 8192, 1).is_ok());
    assert!(within(9000, 8000, 1).is_err());
    assert!(within(1024, 1024, 64).is_ok());
    assert!(within(1024, 1024, 65).is_err());
}

#[test]
fn human_should_round_like_a_file_manager() {
    assert_eq!(human(512), "512 B");
    assert_eq!(human(248 * 1024 + 100), "248 KB");
    assert_eq!(human(8_808_038), "8.4 MB");
    assert_eq!(human(212 << 20), "212 MB");
}

#[test]
fn fit_should_shrink_to_the_room_but_never_enlarge() {
    let room = size(px(500.), px(300.));
    assert_eq!(fit(size(px(1000.), px(300.)), room), 0.5);
    assert_eq!(fit(size(px(100.), px(100.)), room), 1.);
}

fn pane(side: f32) -> Bounds<gpui_kit::Pixels> {
    Bounds::new(Point::default(), size(px(side), px(side)))
}

fn zoomable(w: u32, h: u32, side: f32) -> Viewer {
    let viewer = Viewer::new(None, viewer::decode(&png(w, h), None));
    viewer.pane.set(pane(side));
    viewer
}

#[test]
fn place_should_centre_a_fitted_image_within_the_margin() {
    let placed = place(size(px(400.), px(100.)), None, Point::default(), pane(232.));
    assert_eq!(
        placed,
        Bounds::new(point(px(16.), px(91.)), size(px(200.), px(50.)))
    );
}

#[test]
fn place_should_pan_a_zoomed_image_only_as_far_as_it_overflows() {
    let offset = point(px(1000.), px(-1000.));
    let placed = place(size(px(400.), px(400.)), Some(1.), offset, pane(200.));
    assert_eq!(placed.origin, point(px(0.), px(-200.)));
}

#[test]
fn zoom_by_should_keep_the_point_under_the_pointer_still() {
    let mut viewer = zoomable(400, 400, 200.);
    viewer.zoom_by(2., point(px(50.), px(30.)));
    assert_eq!(viewer.offset, point(px(-50.), px(-30.)));
}

#[test]
fn zoom_to_fit_should_centre_the_image_again() {
    let mut viewer = zoomable(400, 400, 200.);
    viewer.zoom_by(2., point(px(50.), px(30.)));
    viewer.zoom_to(None, Point::default());
    assert_eq!((viewer.zoom, viewer.offset), (None, Point::default()));
}

#[test]
fn zoom_by_should_stop_at_what_fits_when_that_is_below_the_minimum() {
    let mut viewer = zoomable(4000, 10, 232.);
    viewer.zoom_by(0.5, Point::default());
    assert_eq!(viewer.zoom, Some(0.05));
}

#[test]
fn frame_at_should_loop_and_slow_down_instant_frames() {
    let ms = std::time::Duration::from_millis;
    let delays = [ms(100), ms(0), ms(200)];
    let frames: Vec<usize> = [50, 150, 250, 450]
        .map(|elapsed| frame_at(&delays, ms(elapsed)))
        .into();
    assert_eq!(frames, [0, 1, 2, 0]);
}

fn image_label(
    view: &gpui_kit::Entity<super::FileView>,
    cx: &mut gpui_kit::TestAppContext,
) -> Option<String> {
    view.read_with(cx, |view, _| view.viewer().and_then(Viewer::label))
}

/// A local file tab in a test window.
fn open_file(
    path: &Path,
    cx: &mut gpui_kit::TestAppContext,
) -> (gpui_kit::AnyWindowHandle, gpui_kit::Entity<super::FileView>) {
    use crate::files::FilesPanel;
    use crate::project::{Host, Location};

    cx.update(gpui_kit::init);
    let file = Location {
        host: Host::Local,
        path: path.to_owned(),
    };
    let root = path.parent().unwrap().to_owned();
    let opened = cx.update(|cx| {
        gpui_kit::open_window(Default::default(), cx, |window, cx| {
            let files = cx.new(|cx| FilesPanel::new(window, cx));
            cx.new(|cx| super::FileView::new(file, root, files, window, cx))
        })
        .unwrap()
    });
    cx.run_until_parked();
    opened
}

#[gpui_kit::test]
fn reduce_motion_should_open_a_gif_paused(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("quay-gif-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.gif");
    std::fs::write(&path, gif(4, 5)).unwrap();
    cx.update(|cx| cx.set_reduce_motion(true));
    let (_, view) = open_file(&path, cx);
    let playing = view.read_with(cx, |view, _| match &view.body {
        super::Body::Image(viewer) => Some((viewer.animated(), viewer.playing())),
        _ => None,
    });
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(playing, Some((true, false)));
}

#[gpui_kit::test]
fn svg_should_open_rendered_then_toggle_to_its_source(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("quay-svg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.svg");
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="512" height="256"/>"#;
    std::fs::write(&path, svg).unwrap();

    let (window, view) = open_file(&path, cx);
    let rendered = image_label(&view, cx);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.toggle_preview(window, cx))
    })
    .unwrap();
    let source = view.read_with(cx, |view, _| {
        matches!(view.body, super::Body::Text { preview: None, .. })
    });
    std::fs::remove_dir_all(dir).unwrap();
    let expected = format!("512 × 256 · {} B", svg.len());
    assert_eq!((rendered, source), (Some(expected), true));
}

#[gpui_kit::test]
fn svg_too_large_to_edit_should_still_open_as_an_image(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("quay-big-svg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.svg");
    let padding = "x".repeat(2 << 20);
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2"><!-- {padding} --></svg>"#
    );
    std::fs::write(&path, svg).unwrap();

    let (_, view) = open_file(&path, cx);
    let image = view.read_with(cx, |view, _| matches!(view.body, super::Body::Image(_)));
    let label = image_label(&view, cx);
    std::fs::remove_dir_all(dir).unwrap();
    assert!(image && label.is_some_and(|label| label.starts_with("4 × 2 · ")));
}

#[gpui_kit::test]
fn set_path_should_reload_a_renamed_file_as_its_new_kind(cx: &mut gpui_kit::TestAppContext) {
    use super::Body;

    let dir = std::env::temp_dir().join(format!("quay-rename-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (text, picture) = (dir.join("a.txt"), dir.join("a.png"));
    std::fs::write(&text, "hi").unwrap();
    std::fs::write(&picture, png(3, 2)).unwrap();

    let (window, view) = open_file(&text, cx);
    let rename = |path: &Path, cx: &mut gpui_kit::TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.set_path(path.to_owned(), window, cx))
        })
        .unwrap();
        cx.run_until_parked();
    };
    assert!(view.read_with(cx, |view, _| matches!(view.body, Body::Text { .. })));

    rename(&picture, cx);
    assert!(image_label(&view, cx).is_some_and(|label| label.starts_with("3 × 2 · ")));

    rename(&text, cx);
    assert!(view.read_with(cx, |view, _| matches!(view.body, Body::Text { .. })));
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui_kit::test]
fn check_disk_should_reload_a_rewritten_image(cx: &mut gpui_kit::TestAppContext) {
    let dir = std::env::temp_dir().join(format!("quay-reload-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let picture = dir.join("a.png");
    std::fs::write(&picture, b"half-written").unwrap();

    let (window, view) = open_file(&picture, cx);
    assert!(view.read_with(cx, |view, _| matches!(
        &view.body,
        super::Body::Image(viewer) if matches!(viewer.state, State::Failed(_))
    )));

    std::fs::write(&picture, png(5, 4)).unwrap();
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.check_disk(window, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(image_label(&view, cx).is_some_and(|label| label.starts_with("5 × 4 · ")));
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui_kit::test]
fn check_disk_should_not_restart_an_image_reload_still_running(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("quay-restart-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let picture = dir.join("a.png");
    std::fs::write(&picture, png(3, 2)).unwrap();
    let (window, view) = open_file(&picture, cx);

    std::fs::write(&picture, png(5, 4)).unwrap();
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.check_disk(window, cx))
    })
    .unwrap();
    let recorded = view.read_with(cx, |view, _| view.disk == identity(&picture));
    cx.run_until_parked();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(recorded, "the next tick would start the decode again");
}

#[gpui_kit::test]
fn keys_should_zoom_an_image_but_type_in_text(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("quay-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (picture, text) = (dir.join("a.png"), dir.join("a.txt"));
    std::fs::write(&picture, png(3, 2)).unwrap();
    std::fs::write(&text, "").unwrap();
    cx.update(super::init);

    let (window, image) = open_file(&picture, cx);
    cx.update_window(window, |_, window, cx| {
        let focus = image.read(cx).focus.clone();
        window.focus(&focus, cx);
    })
    .unwrap();
    cx.simulate_keystrokes(window, "1");
    let zoom = image.read_with(cx, |view, _| view.viewer().and_then(|v| v.zoom));

    let (window, editor) = open_file(&text, cx);
    cx.update_window(window, |_, window, cx| {
        let focus = gpui_kit::Focusable::focus_handle(editor.read(cx), cx);
        window.focus(&focus, cx);
    })
    .unwrap();
    cx.simulate_keystrokes(window, "1 0 - =");
    let typed = editor.read_with(cx, |view, cx| match &view.body {
        super::Body::Text { editor, .. } => editor.read(cx).value().to_string(),
        _ => String::new(),
    });
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!((zoom, typed.as_str()), (Some(1.), "10-="));
}

#[gpui_kit::test]
fn check_disk_should_keep_the_zoom_of_a_rewritten_image(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("quay-keep-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let picture = dir.join("a.png");
    std::fs::write(&picture, png(3, 2)).unwrap();
    let (window, view) = open_file(&picture, cx);
    view.update(cx, |view, _| view.viewer_mut().unwrap().zoom = Some(2.));

    std::fs::write(&picture, png(5, 4)).unwrap();
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.check_disk(window, cx))
    })
    .unwrap();
    cx.run_until_parked();
    let zoom = view.read_with(cx, |view, _| view.viewer().and_then(|v| v.zoom));
    let label = image_label(&view, cx).unwrap_or_default();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!((zoom, label.starts_with("5 × 4 · ")), (Some(2.), true));
}

#[test]
fn fetch_name_should_keep_only_a_short_extension() {
    let long = format!("/srv/{}.png", "a".repeat(250));
    let name = fetch_name(Path::new(&long));
    assert!(name.starts_with("fetch-") && name.ends_with(".png") && name.len() < 40);
    let odd = fetch_name(Path::new(&format!("/srv/a.{}", "b".repeat(250))));
    assert!(!odd.contains('.'));
}

/// Runs [`remote_fetch`] through a local shell, as ssh would on the host.
fn fetch_locally(
    path: &Path,
    local: &Path,
    cap: u64,
) -> (Result<Fetched, String>, Vec<(u64, u64)>) {
    let mut command = std::process::Command::new("sh");
    command.args(["-c", &remote_fetch(path, cap)]);
    let mut seen = Vec::new();
    let fetched = transfer(command, local, cap, |done, len| {
        seen.push((done, len));
        true
    });
    (fetched, seen)
}

#[test]
fn remote_fetch_should_send_the_size_then_the_file_within_the_cap() {
    let dir = std::env::temp_dir().join(format!("quay-fetch-{}'s", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (file, local) = (dir.join("a b.png"), dir.join("copy"));
    std::fs::write(&file, "hello").unwrap();

    let (fetched, seen) = fetch_locally(&file, &local, 5);
    assert_eq!(fetched, Ok(Fetched::Copied(5)));
    assert_eq!(std::fs::read(&local).unwrap(), b"hello");
    assert_eq!(seen.first(), Some(&(0, 5)));
    assert_eq!(seen.last(), Some(&(5, 5)));

    std::fs::remove_file(&local).unwrap();
    let (fetched, _) = fetch_locally(&file, &local, 4);
    assert_eq!(fetched, Ok(Fetched::TooLarge(5)));
    assert!(!local.exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn remote_fetch_should_report_why_a_file_cant_be_read() {
    let dir = std::env::temp_dir().join(format!("quay-fetch-missing-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (fetched, seen) = fetch_locally(&dir.join("gone.png"), &dir.join("copy"), 5);
    assert!(fetched.is_err_and(|why| why.contains("gone.png")));
    assert!(seen.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn transfer_should_stop_when_progress_says_so() {
    let dir = std::env::temp_dir().join(format!("quay-fetch-stop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("big.png");
    std::fs::write(&file, vec![7; 1 << 20]).unwrap();
    let mut command = std::process::Command::new("sh");
    command.args(["-c", &remote_fetch(&file, 2 << 20)]);
    let fetched = transfer(command, &dir.join("copy"), 2 << 20, |done, _| done == 0);
    assert!(fetched.is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A PDF of `pages` blank pages, 200 × 100 points each.
fn pdf(pages: usize) -> Vec<u8> {
    let kids = (0..pages).map(|i| format!("{} 0 R", i + 3));
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {pages} >>",
            kids.collect::<Vec<_>>().join(" ")
        ),
    ];
    objects.extend(
        (0..pages).map(|_| "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] >>".to_owned()),
    );
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{object}\nendobj\n", i + 1).bytes());
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    out.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .bytes(),
    );
    out
}

/// Encrypted with RC4 128-bit; the password is "secret".
const LOCKED: &[u8] = include_bytes!("fixtures/locked.pdf");

fn pages(doc: &Doc) -> Option<usize> {
    match doc {
        Doc::Shown(pages) => Some(pages.layout.len()),
        _ => None,
    }
}

#[test]
fn open_should_show_every_page() {
    assert_eq!(pages(&open(pdf(3), "")), Some(3));
}

#[test]
fn open_should_ask_for_a_password_and_flag_a_wrong_one() {
    let locked = |password| match open(LOCKED.to_vec(), password) {
        Doc::Locked { wrong, .. } => Some(wrong),
        _ => None,
    };
    assert_eq!(locked(""), Some(false));
    assert_eq!(locked("nope"), Some(true));
    assert_eq!(pages(&open(LOCKED.to_vec(), "secret")), Some(1));
}

#[test]
fn open_should_fail_on_garbage_and_on_no_pages() {
    assert!(matches!(open(b"not a pdf".to_vec(), ""), Doc::Failed(_)));
    assert!(matches!(open(pdf(0), ""), Doc::Failed(_)));
}

/// 1.5 KB whose object stream inflates to 512 MiB through two Flate filters, on open.
const BOMB: &[u8] = include_bytes!("fixtures/bomb.pdf");
/// 1.5 KB whose page draws a Form XObject that draws ten more, four levels deep: 18 s of CPU in
/// a debug build.
const FAN_OUT: &[u8] = include_bytes!("fixtures/fanout.pdf");
/// Room for the test binary itself, not for the bomb.
const TIGHT_MEMORY: u64 = 384 << 20;

/// The PDF worker, when a test runs this binary as one; otherwise it passes at once.
#[test]
fn pdf_worker() {
    if std::env::var_os("QUAY_PDF_WORKER").is_some() {
        pdf::serve();
    }
}

#[test]
fn open_should_fail_a_pdf_that_inflates_past_the_memory_limit() {
    let limits = (TIGHT_MEMORY, pdf::LIMITS.1);
    let open = |data: &[u8]| block_on(pdf::open(data.to_vec().into(), String::new(), limits));
    assert_eq!(pages(&open(&pdf(1))), Some(1));
    assert!(matches!(open(BOMB), Doc::Failed(_)));
}

#[test]
fn render_should_stop_a_page_past_the_cpu_limit() {
    let limits = (pdf::LIMITS.0, 1);
    let render = |data: &[u8]| {
        block_on(pdf::render(
            data.to_vec().into(),
            String::new(),
            0,
            1.,
            limits,
        ))
    };
    assert!(render(&pdf(1)).is_some());
    assert_eq!(pages(&open(FAN_OUT.to_vec(), "")), Some(1));
    assert!(render(FAN_OUT).is_none());
}

#[test]
fn dropping_a_worker_should_kill_and_reap_it() {
    let child = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let proc = format!("/proc/{}", child.id());
    drop(pdf::Worker(child));
    assert!(!Path::new(&proc).exists());
}

fn open(data: Vec<u8>, password: &str) -> Doc {
    block_on(pdf::open(data.into(), password.into(), pdf::LIMITS))
}

/// Runs `future` to its end on this thread.
fn block_on<T>(future: impl Future<Output = T>) -> T {
    struct Unpark(std::thread::Thread);
    impl std::task::Wake for Unpark {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.unpark();
        }
    }
    let waker = std::sync::Arc::new(Unpark(std::thread::current())).into();
    let mut context = std::task::Context::from_waker(&waker);
    let mut future = std::pin::pin!(future);
    loop {
        if let std::task::Poll::Ready(out) = future.as_mut().poll(&mut context) {
            return out;
        }
        std::thread::park();
    }
}

#[test]
fn why_should_lock_only_a_file_a_password_opens() {
    use hayro::hayro_syntax::{DecryptionError, LoadPdfError};
    assert_eq!(
        pdf::why(LoadPdfError::Decryption(DecryptionError::PasswordProtected)),
        None
    );
    for broken in [
        LoadPdfError::Invalid,
        LoadPdfError::Decryption(DecryptionError::MissingIDEntry),
        LoadPdfError::Decryption(DecryptionError::InvalidEncryption),
        LoadPdfError::Decryption(DecryptionError::UnsupportedAlgorithm),
    ] {
        assert!(pdf::why(broken).is_some(), "{broken:?}");
    }
}

#[test]
fn read_should_refuse_a_pdf_over_the_cap_before_reading_it() {
    let dir = std::env::temp_dir().join(format!("quay-pdf-cap-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("big.pdf");
    // Sparse: its size is over the cap, its blocks aren't written.
    std::fs::File::create(&path)
        .unwrap()
        .set_len(pdf::MAX_PDF_BYTES + 1)
        .unwrap();
    let (len, read) = pdf::read(&path);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(len, Some(pdf::MAX_PDF_BYTES + 1));
    assert!(matches!(read, Err(Doc::TooLarge(_))));
}

#[test]
fn fetched_should_read_the_copy_and_keep_it_for_the_system_viewer() {
    let dir = std::env::temp_dir().join(format!("quay-pdf-fetch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (file, local) = (dir.join("a b.pdf"), dir.join("copy.pdf"));
    std::fs::write(&file, pdf(2)).unwrap();

    let (result, _) = fetch_locally(&file, &local, pdf::MAX_PDF_BYTES);
    let (len, keep, read) = pdf::fetched(result, &local);
    let read = read.map(|data| data.as_ref().to_vec());
    assert_eq!((len, read.ok()), (Some(pdf(2).len() as u64), Some(pdf(2))));
    assert!(keep && local.exists());
    drop(pdf::CacheCopy(local.clone()));
    assert!(!local.exists());

    let (result, _) = fetch_locally(&file, &local, 10);
    let (_, keep, read) = pdf::fetched(result, &local);
    assert!(!keep && matches!(read, Err(Doc::TooLarge(_))));

    // A fetch stopped midway deletes what it wrote.
    std::fs::write(&local, b"%PDF-1.").unwrap();
    let (_, keep, _) = pdf::fetched(Err("stopped".into()), &local);
    let gone = !local.exists();
    std::fs::remove_dir_all(dir).unwrap();
    assert!(!keep && gone);
}

#[test]
fn slots_should_hold_a_third_render_back_until_one_ends() {
    use futures_util::FutureExt as _;
    let slots = pdf::Slots::new(2);
    let (first, second) = (slots.take().now_or_never(), slots.take().now_or_never());
    let mut third = std::pin::pin!(slots.take());
    let waits = third.as_mut().now_or_never().is_none();
    drop(first);
    let runs = third.now_or_never().is_some();
    assert_eq!((second.is_some(), waits, runs), (true, true, true));
}

#[test]
fn page_size_should_scale_an_oversized_page_down_whole() {
    assert_eq!(pdf::page_size((612., 792.)), size(612., 792.));
    assert_eq!(pdf::page_size((28_800., 100.)), size(14_400., 50.));
    assert_eq!(pdf::page_size((f32::INFINITY, 10.)), size(612., 792.));
}

#[test]
fn parse_page_should_clamp_to_the_pages_and_ignore_anything_else() {
    let parse = |text| pdf::parse_page(text, 12);
    assert_eq!(parse(" 3 "), Some(2));
    assert_eq!(parse("0"), Some(0));
    assert_eq!(parse("99"), Some(11));
    assert_eq!(parse("99999999999999999999999"), Some(11));
    assert_eq!((parse(""), parse("-1"), parse("2a")), (None, None, None));
}

/// Three pages 200 × 100, 100 × 300 and 200 × 100, 16 points apart.
fn layout() -> pdf::Layout {
    pdf::Layout::new(vec![size(200., 100.), size(100., 300.), size(200., 100.)])
}

#[test]
fn layout_should_stack_the_pages_centred_across() {
    let layout = layout();
    let origin = point(px(0.), px(0.));
    assert_eq!(layout.top(2), 432.);
    assert_eq!(
        layout.bounds(1, origin, 2.),
        Bounds::new(point(px(100.), px(232.)), size(px(200.), px(600.)))
    );
}

#[test]
fn layout_should_fit_the_widest_page_to_the_pane() {
    assert_eq!(layout().fit(size(px(480.), px(100.))), 2.);
}

#[test]
fn layout_should_find_the_pages_in_view() {
    let layout = layout();
    let pane = Bounds::new(point(px(0.), px(0.)), size(px(232.), px(150.)));
    assert_eq!(layout.visible(point(0., 0.), 1., pane), 0..2);
    assert_eq!(layout.visible(point(0., 200.), 1., pane), 1..2);
    assert_eq!(layout.page_at(105.), 0);
    assert_eq!(layout.page_at(116.), 1);
}

#[test]
fn layout_should_stop_scrolling_at_the_last_page_and_count_it_current() {
    let layout = layout();
    let pane = size(px(232.), px(100.));
    let end = layout.clamp(point(0., f32::MAX), 1., pane);
    // 532 points of pages and two 16-pixel margins, in a 100-pixel pane.
    assert_eq!(end, point(0., 464.));
    assert_eq!(layout.current(end, 1., pane), 2);
    assert_eq!(layout.current(point(0., 300.), 1., pane), 1);
}

fn open_pdf(
    bytes: &[u8],
    name: &str,
    cx: &mut TestAppContext,
) -> (
    std::path::PathBuf,
    gpui_kit::AnyWindowHandle,
    gpui_kit::Entity<FileView>,
) {
    let dir = std::env::temp_dir().join(format!("quay-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.pdf");
    std::fs::write(&path, bytes).unwrap();
    // The workers answer from threads of their own.
    cx.executor().allow_parking();
    let (window, view) = open_file(&path, cx);
    settle(&view, cx);
    // Lays the pages out in the pane, so they have a size to scroll in.
    cx.update_window(window, |_, window, _| window.refresh())
        .unwrap();
    cx.run_until_parked();
    (dir, window, view)
}

/// Runs the app until the PDF's load and unlock end: their workers answer from processes of
/// their own, which `run_until_parked` doesn't wait for.
fn settle(view: &gpui_kit::Entity<FileView>, cx: &mut TestAppContext) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        let busy = view.read_with(cx, |view, _| {
            !view._load.is_ready() || view.document().is_some_and(|doc| !doc._unlock.is_ready())
        });
        if !busy {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a PDF worker never answered"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn page(view: &gpui_kit::Entity<FileView>, cx: &mut TestAppContext) -> Option<usize> {
    view.read_with(cx, |view, _| view.document().map(|doc| doc.page))
}

#[gpui_kit::test]
fn pdf_should_open_only_once_drawn_and_hold_no_slot_before(cx: &mut TestAppContext) {
    use futures_util::FutureExt;
    let dir = std::env::temp_dir().join(format!("quay-pdf-lazy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.pdf");
    std::fs::write(&path, pdf(2)).unwrap();
    std::fs::write(dir.join("a.txt"), "").unwrap();
    cx.executor().allow_parking();
    let (window, shown) = open_file(&dir.join("a.txt"), cx);
    let hidden = cx
        .update_window(window, |_, window, cx| {
            let files = shown.read(cx).files.clone();
            cx.new(|cx| {
                let file = crate::project::Location {
                    host: crate::project::Host::Local,
                    path: path.clone(),
                };
                FileView::new(file, dir.clone(), files, window, cx)
            })
        })
        .unwrap();
    settle(&hidden, cx);
    let slots = cx.update(|cx| cx.default_global::<pdf::Slots>().clone());
    let free = (slots.take().now_or_never(), slots.take().now_or_never());
    let loading = hidden.read_with(cx, |view, _| matches!(view.body, super::Body::Loading));
    let both_free = free.0.is_some() && free.1.is_some();
    drop(free);
    cx.update_window(window, |_, window, cx| {
        hidden.update(cx, |view, cx| {
            gpui_kit::Render::render(view, window, cx);
        });
    })
    .unwrap();
    settle(&hidden, cx);
    let opened = hidden.read_with(cx, |view, _| {
        view.document().is_some_and(|d| d.layout().is_some())
    });
    let draw = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            hidden.update(cx, |view, cx| {
                gpui_kit::Render::render(view, window, cx);
            });
        })
        .unwrap();
        settle(&hidden, cx);
    };
    hidden.update(cx, |view, _| view.document_mut().unwrap().go_to(1));
    std::fs::write(&path, pdf(3)).unwrap();
    cx.update_window(window, |_, window, cx| {
        hidden.update(cx, |view, cx| view.check_disk(window, cx))
    })
    .unwrap();
    settle(&hidden, cx);
    let shown_len = |cx: &mut TestAppContext| {
        hidden.read_with(cx, |view, _| {
            let doc = view.document().unwrap();
            (doc.layout().map(|layout| layout.len()), doc.page)
        })
    };
    let waiting = shown_len(cx);
    let slots_free = slots.take().now_or_never().is_some();
    draw(cx);
    let reloaded = shown_len(cx);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!((loading, both_free, opened), (true, true, true));
    assert_eq!(
        (waiting, slots_free, reloaded),
        ((Some(2), 1), true, (Some(3), 1))
    );
}

#[gpui_kit::test]
fn page_keys_should_turn_pages_only_in_the_pdf(cx: &mut TestAppContext) {
    let (dir, window, view) = open_pdf(&pdf(5), "pdf-keys", cx);
    cx.update(super::init);
    cx.update_window(window, |_, window, cx| {
        let focus = gpui_kit::Focusable::focus_handle(view.read(cx), cx);
        window.focus(&focus, cx);
    })
    .unwrap();
    cx.simulate_keystrokes(window, "pagedown pagedown");
    let down = page(&view, cx);
    cx.simulate_keystrokes(window, "end");
    let end = page(&view, cx);
    cx.simulate_keystrokes(window, "pageup home");
    let home = page(&view, cx);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!((down, end, home), (Some(2), Some(4), Some(0)));
}

#[gpui_kit::test]
fn page_field_should_type_digits_and_jump_on_enter(cx: &mut TestAppContext) {
    let (dir, window, view) = open_pdf(&pdf(5), "pdf-field", cx);
    cx.update(super::init);
    let field = view.read_with(cx, |view, _| view.document().unwrap().page_field.clone());
    cx.update_window(window, |_, window, cx| {
        field.update(cx, |field, cx| {
            field.set_value("", window, cx);
            field.focus(window, cx);
        })
    })
    .unwrap();
    cx.simulate_keystrokes(window, "1 0");
    let typed = field.read_with(cx, |field, _| field.value().to_string());
    let zoom = view.read_with(cx, |view, _| view.zoomable().and_then(|z| z.zoom()));
    cx.simulate_keystrokes(window, "enter");
    let shown = field.read_with(cx, |field, _| field.value().to_string());
    let jumped = page(&view, cx);
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!((typed.as_str(), zoom), ("10", None));
    assert_eq!((jumped, shown.as_str()), (Some(4), "5"));
}

#[gpui_kit::test]
fn check_disk_should_reload_a_pdf_at_the_same_page(cx: &mut TestAppContext) {
    let (dir, window, view) = open_pdf(&pdf(5), "pdf-reload", cx);
    view.update(cx, |view, _| view.document_mut().unwrap().go_to(3));
    std::fs::write(dir.join("a.pdf"), pdf(6)).unwrap();
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| view.check_disk(window, cx))
    })
    .unwrap();
    settle(&view, cx);
    let shown = view.read_with(cx, |view, _| {
        let doc = view.document().unwrap();
        (doc.layout().map(|layout| layout.len()), doc.page)
    });
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(shown, (Some(6), 3));
}

#[gpui_kit::test]
fn zoom_should_keep_the_point_under_the_pointer_and_pan_should_turn_pages(cx: &mut TestAppContext) {
    let (dir, _, view) = open_pdf(&pdf(5), "pdf-zoom", cx);
    let (before, after, page) = view.update(cx, |view, _| {
        let doc = view.document_mut().unwrap();
        let layout = doc.layout().unwrap().clone();
        let pane = doc.pane();
        let at = |doc: &pdf::Document| {
            let scale = doc.scale(doc.zoom()).unwrap();
            let origin = layout.origin(doc.pos, scale, pane);
            let at = pane.center() + point(px(20.), px(10.));
            (
                (at.x - origin.x).as_f32() / scale,
                (at.y - origin.y).as_f32() / scale,
            )
        };
        doc.go_to(2);
        let before = at(doc);
        let fit = doc.scale(None).unwrap();
        doc.zoom_to(Some(fit * 2.), point(px(20.), px(10.)));
        let after = at(doc);
        doc.zoom_to(None, Point::default());
        doc.go_to(0);
        doc.pan(point(px(0.), px(-layout.top(3) * fit)));
        (before, after, doc.page)
    });
    std::fs::remove_dir_all(dir).unwrap();
    let close = (before.0 - after.0).abs() < 0.01 && (before.1 - after.1).abs() < 0.01;
    assert_eq!((close, page), (true, 3), "{before:?} → {after:?}");
}

#[gpui_kit::test]
fn unlock_should_leave_bytes_a_reload_replaced(cx: &mut TestAppContext) {
    let (dir, window, view) = open_pdf(LOCKED, "pdf-unlock-reload", cx);
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |view, cx| {
            let doc = view.document_mut().unwrap();
            doc.password_field
                .update(cx, |field, cx| field.set_value("secret", window, cx));
            view.unlock(window, cx);
            let reloaded = Doc::Locked {
                data: LOCKED.to_vec().into(),
                wrong: false,
            };
            view.document_mut().unwrap().set_state(reloaded, window, cx);
        })
    })
    .unwrap();
    settle(&view, cx);
    let locked = view.read_with(cx, |view, _| {
        matches!(view.document().unwrap().state, Doc::Locked { .. })
    });
    std::fs::remove_dir_all(dir).unwrap();
    assert!(locked);
}

#[gpui_kit::test]
fn unlock_should_flag_a_wrong_password_then_open_with_the_right_one(cx: &mut TestAppContext) {
    let (dir, window, view) = open_pdf(LOCKED, "pdf-unlock", cx);
    cx.update(super::init);
    let field = view.read_with(cx, |view, _| {
        view.document().unwrap().password_field.clone()
    });
    cx.update_window(window, |_, window, cx| {
        field.update(cx, |field, cx| field.focus(window, cx))
    })
    .unwrap();
    cx.simulate_keystrokes(window, "1 0 -");
    let typed = field.read_with(cx, |field, _| field.value().to_string());
    let unlock = |password: &str, cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            field.update(cx, |field, cx| {
                field.set_value(password.to_owned(), window, cx)
            });
            view.update(cx, |view, cx| view.unlock(window, cx));
        })
        .unwrap();
        settle(&view, cx);
        view.read_with(cx, |view, _| match &view.document().unwrap().state {
            Doc::Locked { wrong, .. } => Some(*wrong),
            _ => None,
        })
    };
    let wrong = unlock("nope", cx);
    let right = unlock("secret", cx);
    // The pages take the keys back: `1` zooms to 100%.
    cx.update_window(window, |_, window, _| window.refresh())
        .unwrap();
    cx.simulate_keystrokes(window, "1");
    let zoom = view.read_with(cx, |view, _| view.document().unwrap().zoom());
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(
        (typed.as_str(), wrong, right, zoom),
        ("10-", Some(true), None, Some(1.))
    );
}
