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
use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
use gpui_kit::{
    AppContext as _, Context, InteractiveElement as _, IntoElement, Keystroke, Modifiers,
    MouseButton, MouseDownEvent, MouseUpEvent, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, TestAppContext, Window, WindowOptions,
    WindowingRequest, div, point, px, size,
};

// Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
use super::{
    Emulator, TerminalEvent, TerminalView, drag, key_bytes, links, paste_bytes, spawn, window_size,
    writer,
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
    assert_eq!(sent("backspace", false), Some(vec![0x7f]));
    assert_eq!(sent("ctrl-h", false), Some(vec![8]));
    assert_eq!(sent("ctrl-backspace", false), Some(b"\x1b\x7f".to_vec()));
    assert_eq!(sent("delete", false), Some(b"\x1b[3~".to_vec()));
    assert_eq!(sent("ctrl-delete", false), Some(b"\x1bd".to_vec()));
    assert_eq!(sent("ctrl-f12", false), Some(b"\x1b[24;5~".to_vec()));
    // Ctrl+Shift+Page Up/Down move tabs; every other Page Up/Down still reaches the program.
    assert_eq!(sent("ctrl-shift-pageup", false), None);
    assert_eq!(sent("ctrl-shift-pagedown", false), None);
    assert_eq!(sent("ctrl-pageup", false), Some(b"\x1b[5;5~".to_vec()));
    assert_eq!(sent("shift-pagedown", false), Some(b"\x1b[6;2~".to_vec()));
    assert_eq!(
        sent("ctrl-alt-shift-pageup", false),
        Some(b"\x1b[5;8~".to_vec())
    );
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
    let first = &emulator.frame(fg, bg, selected, true, None).0[0][0];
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
    let (rows, hollow) = emulator.frame(fg, bg, selected, true, None);
    assert_eq!(hollow, None);
    assert!(
        rows[0]
            .iter()
            .any(|run| run.col == 2 && run.style.bg == Some(fg))
    );
    let (rows, hollow) = emulator.frame(fg, bg, selected, false, None);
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

#[test]
fn url_extraction_finds_http_and_https_and_skips_word_embedded_schemes() {
    let line = "open http://localhost:3000/app and https://example.com/a?x=1&r=https://b.co, ignoring foohttps://bad.test";
    let found: Vec<_> = links::extract_urls(line)
        .into_iter()
        .map(|(_, url)| url)
        .collect();
    assert_eq!(
        found,
        vec![
            "http://localhost:3000/app",
            "https://example.com/a?x=1&r=https://b.co",
        ]
    );
    let ipv6: Vec<_> = links::extract_urls("listen [http://[::1]:8080/health]")
        .into_iter()
        .map(|(_, url)| url)
        .collect();
    assert_eq!(ipv6, vec!["http://[::1]:8080/health"]);
}

#[test]
fn url_extraction_trims_trailing_punctuation_preserving_balanced_parens() {
    let cases = [
        (
            "See https://example.com/path.",
            vec!["https://example.com/path"],
        ),
        (
            "See https://example.com/path, ok?",
            vec!["https://example.com/path"],
        ),
        (
            "URL: https://example.com/path;!",
            vec!["https://example.com/path"],
        ),
        (
            "Did you open https://example.com/path?",
            vec!["https://example.com/path"],
        ),
        (
            "'https://example.com/path'",
            vec!["https://example.com/path"],
        ),
        (
            "\"https://example.com/path\"",
            vec!["https://example.com/path"],
        ),
        (
            "Look at (https://example.com/a?b=1).",
            vec!["https://example.com/a?b=1"],
        ),
        (
            "(see https://en.wikipedia.org/wiki/Rust_(programming_language)).",
            vec!["https://en.wikipedia.org/wiki/Rust_(programming_language)"],
        ),
        ("https://example.com/dir/", vec!["https://example.com/dir/"]),
        ("broken https://. only", vec![]),
    ];
    for (input, expected) in cases {
        let got: Vec<_> = links::extract_urls(input)
            .into_iter()
            .map(|(_, url)| url)
            .collect();
        assert_eq!(got, expected, "input: {input:?}");
    }
}

#[test]
fn wrapped_urls_join_across_soft_wraps_and_underline_all_rows() {
    let mut emulator = Emulator::new(24, 5);
    let oauth = "https://auth.example.com/oauth/authorize?client_id=123456&state=abcdef";
    emulator.feed(format!("go {oauth}.").as_bytes());

    let hover_row0 = links::link_at(&emulator.term, Point::new(Line(0), Column(5))).expect("row 0");
    let hover_row1 = links::link_at(&emulator.term, Point::new(Line(1), Column(2))).expect("row 1");
    let hover_row2 =
        links::link_at(&emulator.term, Point::new(Line(2), Column(10))).expect("row 2");
    let hover_row3 = links::link_at(&emulator.term, Point::new(Line(3), Column(0))).expect("row 3");
    assert_eq!(hover_row0.url, oauth);
    assert_eq!(hover_row1.url, oauth);
    assert_eq!(hover_row2.url, oauth);
    assert_eq!(hover_row3.url, oauth);
    assert!(links::link_at(&emulator.term, Point::new(Line(0), Column(0))).is_none());

    let (fg, bg, selected) = (gpui_kit::black(), gpui_kit::white(), gpui_kit::red());
    let (rows, _) = emulator.frame(fg, bg, selected, true, Some(&hover_row1));
    assert!(
        rows[0]
            .iter()
            .any(|r| r.style.underline && r.text.contains("https://"))
    );
    assert!(rows[1].iter().all(|r| r.style.underline));
    assert!(rows[2].iter().all(|r| r.style.underline));
    assert!(rows[3].iter().any(|r| r.style.underline && r.text == "f"));
    assert!(
        !rows[3]
            .iter()
            .any(|r| r.style.underline && r.text.contains('.')),
        "trailing period must not be underlined"
    );
}

#[test]
fn hard_newlines_do_not_join_separate_lines() {
    let mut emulator = Emulator::new(20, 4);
    emulator.feed(b"https://example.com/\r\nnot-part-of-url");
    let link = links::link_at(&emulator.term, Point::new(Line(0), Column(4))).expect("url");
    assert_eq!(link.url, "https://example.com/");
}

#[test]
fn wide_chars_before_url_keep_column_alignment() {
    let mut emulator = Emulator::new(30, 3);
    emulator.feed("🚀 https://example.com/go".as_bytes());
    let link = links::link_at(&emulator.term, Point::new(Line(0), Column(3))).expect("url");
    assert_eq!(link.url, "https://example.com/go");
    assert!(links::link_at(&emulator.term, Point::new(Line(0), Column(0))).is_none());
}

#[test]
fn scrollback_wrapped_url_resolves_when_scrolled_up() {
    use alacritty_terminal::grid::Scroll;

    let mut emulator = Emulator::new(20, 3);
    let url = "https://example.com/very/long/oauth/token";
    emulator.feed(format!("{url}\r\nline1\r\nline2\r\n").as_bytes());
    emulator.term.scroll_display(Scroll::Delta(2));
    // Line(-3) starts the URL in scrollback; Line(-2) is at the top of the scrolled viewport.
    let link = links::link_at(&emulator.term, Point::new(Line(-2), Column(2))).expect("wrapped");
    assert_eq!(link.url, url);
}

#[test]
fn osc8_links_resolve_and_filter_schemes() {
    let mut emulator = Emulator::new(40, 4);
    emulator.feed(
        b"\x1b]8;;https://quay.dev/docs\x07docs\x1b]8;;\x07 \
          \x1b]8;;mailto:hi@quay.dev\x07mail\x1b]8;;\x07 \
          \x1b]8;;javascript:alert(1)\x07https://evil.test\x1b]8;;\x07",
    );

    let docs = links::link_at(&emulator.term, Point::new(Line(0), Column(1))).expect("osc8 https");
    assert_eq!(docs.url, "https://quay.dev/docs");
    let (fg, bg, selected) = (gpui_kit::black(), gpui_kit::white(), gpui_kit::red());
    let (rows, _) = emulator.frame(fg, bg, selected, true, Some(&docs));
    let underlined: String = rows[0]
        .iter()
        .filter(|r| r.style.underline)
        .map(|r| r.text.as_str())
        .collect();
    assert_eq!(underlined, "docs");

    let mail = links::link_at(&emulator.term, Point::new(Line(0), Column(6))).expect("osc8 mailto");
    assert_eq!(mail.url, "mailto:hi@quay.dev");

    assert!(
        links::link_at(&emulator.term, Point::new(Line(0), Column(12))).is_none(),
        "unsafe OSC 8 scheme must not fall back to plain-text URL"
    );

    assert!(links::is_allowed_scheme("HTTP://example.com"));
    assert!(links::is_allowed_scheme("https://example.com"));
    assert!(links::is_allowed_scheme("MAILTO:user@example.com"));
    assert!(!links::is_allowed_scheme("file:///etc/passwd"));
    assert!(!links::is_allowed_scheme("ftp://example.com"));
    assert!(!links::is_allowed_scheme("javascript:alert(1)"));
    assert!(!links::is_allowed_scheme("https://"));
    assert!(!links::is_allowed_scheme("mailto:  "));
}

#[test]
fn ctrl_and_cmd_click_on_link_take_precedence_over_mouse_mode() {
    let _app = one_app_at_a_time();
    let sent = Rc::new(RefCell::new(Vec::<Vec<u8>>::new()));
    let sent_log = Rc::clone(&sent);
    let opened = Rc::new(RefCell::new(Vec::<String>::new()));
    let opened_log = Rc::clone(&opened);
    let mode_bytes = Rc::new(RefCell::new(Vec::<Vec<u8>>::new()));
    let mode_log = Rc::clone(&mode_bytes);

    gpui_kit::application()
        .with_windowing(WindowingRequest::Headless)
        .run(move |cx| {
            gpui_kit::init(cx);
            let mut emulator = Emulator::new(40, 5);
            emulator.feed(b"\x1b[?1000h\x1b[?1006hopen https://example.com/auth");

            let sent_sink = Rc::clone(&sent_log);
            let (window, view) = gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
                cx.new(|cx| {
                    TerminalView::with(
                        emulator,
                        None,
                        Some(Box::new(move |bytes| {
                            sent_sink.borrow_mut().push(bytes.to_vec());
                        })),
                        None,
                        false,
                        cx,
                    )
                })
            })
            .expect("headless window");

            cx.spawn(async move |cx| {
                let _ = cx.update_window(window, |_, window, cx| {
                    window.draw(cx).clear(cx);
                    view.update(cx, |view, cx| {
                        let link_pos = point(
                            view.origin.x + view.cell.width * 8.5,
                            view.origin.y + view.cell.height * 0.5,
                        );
                        let text_pos = point(
                            view.origin.x + view.cell.width * 1.5,
                            view.origin.y + view.cell.height * 0.5,
                        );
                        let mut click_at = |down_pos, up_pos, modifiers| {
                            view.press_any(
                                &MouseDownEvent {
                                    button: MouseButton::Left,
                                    position: down_pos,
                                    modifiers,
                                    click_count: 1,
                                    first_mouse: false,
                                },
                                window,
                                cx,
                            );
                            view.release(
                                &MouseUpEvent {
                                    button: MouseButton::Left,
                                    position: up_pos,
                                    modifiers,
                                    click_count: 1,
                                },
                                window,
                                cx,
                            );
                        };

                        // Ctrl+Click and Cmd+Click on link open without forwarding mouse reports.
                        click_at(link_pos, link_pos, Modifiers::control());
                        click_at(link_pos, link_pos, Modifiers::command());
                        // Dragging off the link before release cancels without reporting to PTY.
                        click_at(link_pos, text_pos, Modifiers::control());
                        assert!(sent_log.borrow().is_empty());

                        // Plain click on link and Ctrl+Click off link still forward to MOUSE_MODE.
                        click_at(link_pos, link_pos, Modifiers::none());
                        click_at(text_pos, text_pos, Modifiers::control());
                        *opened_log.borrow_mut() = std::mem::take(&mut view.opened_links);
                        *mode_log.borrow_mut() = sent_log.borrow().clone();
                    });
                });
                cx.update(|cx| cx.quit());
            })
            .detach();
        });

    assert_eq!(
        *opened.borrow(),
        vec![
            "https://example.com/auth".to_string(),
            "https://example.com/auth".to_string(),
        ]
    );
    assert_eq!(mode_bytes.borrow().len(), 4);
}

/// A drag source beside a terminal, with the press hook Quay's workspace root has.
struct DragBeside(gpui_kit::Entity<TerminalView>);

struct Ghost;

impl Render for Ghost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl Render for DragBeside {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .size_full()
            .capture_any_mouse_down(|_, _, cx| drag::pressed(cx))
            .child(
                div()
                    .id("source")
                    .w(px(40.))
                    .h_full()
                    .on_drag((), |_, _, _, cx| cx.new(|_| Ghost)),
            )
            .child(div().flex_1().h_full().child(self.0.clone()))
    }
}

#[gpui_kit::test]
fn esc_ends_a_drag_and_its_press_reaches_no_program(cx: &mut TestAppContext) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        drag::init(cx);
    });
    let sent = Rc::new(RefCell::new(Vec::<u8>::new()));
    let sink = Rc::clone(&sent);
    let (window, _) = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            let mut emulator = Emulator::new(40, 5);
            // Button-event tracking: motion with a button held is reported.
            emulator.feed(b"\x1b[?1002h\x1b[?1006h");
            let write = move |bytes: &[u8]| sink.borrow_mut().extend_from_slice(bytes);
            let term = cx.new(|cx| {
                TerminalView::with(emulator, None, Some(Box::new(write)), None, false, cx)
            });
            let focus = term.read(cx).focus.clone();
            window.focus(&focus, cx);
            cx.new(|_| DragBeside(term))
        })
        .expect("test window")
    });
    let source = point(px(20.), px(30.));
    let over_terminal = point(px(200.), px(30.));

    cx.update_window(window, |_, window, cx| {
        window.pointer_down(source, MouseButton::Left, cx);
        window.pointer_move(source + point(px(4.), px(0.)), Some(MouseButton::Left), cx);
        window.pointer_move(over_terminal, Some(MouseButton::Left), cx);
        assert!(cx.has_active_drag());
        window.press("escape", cx);
    })
    .expect("window");
    cx.run_until_parked();

    cx.update_window(window, |_, window, cx| {
        assert!(!cx.has_active_drag());
        let further = over_terminal + point(px(60.), px(20.));
        window.pointer_move(further, Some(MouseButton::Left), cx);
        assert!(!cx.has_active_drag(), "the drag started again");
        window.pointer_up(further, MouseButton::Left, cx);
        assert!(sent.borrow().is_empty(), "sent {:?}", sent.borrow());

        window.press("escape", cx);
        assert_eq!(*sent.borrow(), b"\x1b");
        window.pointer_down(further, MouseButton::Left, cx);
        assert!(sent.borrow().len() > 1, "a new press isn't reported");
    })
    .expect("window");
}
