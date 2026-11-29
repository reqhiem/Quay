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
use gpui_kit::{AppContext as _, Keystroke, Modifiers, WindowOptions, WindowingRequest, px, size};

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
            let (_, view) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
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
                let _ =
                    cx.update_window(window, |_, window, cx| window.dispatch_keystroke(key, cx));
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
