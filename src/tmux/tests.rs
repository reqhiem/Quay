use super::*;

#[test]
fn pane_name_should_prefer_the_agent_name_over_the_title() {
    let command = "claude --agent-id a@t --agent-name helper --agent-color blue";
    assert_eq!(pane_name("✳ general-purpose", command), "helper");
    assert_eq!(pane_name("✳ general-purpose", "sh"), "general-purpose");
    assert_eq!(pane_name("✳ #12 fix", "sh"), "#12 fix");
}

#[test]
fn recovered_text_drops_tmuxs_dead_line_and_blank_rows() {
    let lines = ["boom", "", "Pane is dead (status 3, Sun)", ""];
    let lines = lines.iter().map(|l| l.as_bytes().to_vec()).collect();
    let drawn = recovered(lines);
    assert!(drawn.ends_with(b"boom\x1b[0m\r\n"), "{drawn:?}");
}

#[test]
fn output_is_unescaped_and_replies_are_collected() {
    let mut p = Parser::default();
    assert_eq!(p.line(b"%begin 1 2 1"), Some(Event::Begin));
    assert_eq!(p.line(b"%output %9 looks like output"), None);
    assert_eq!(p.line(b"%end 1 3 1"), None, "another block's end is text");
    assert_eq!(
        p.line(b"%end 1 2 1"),
        Some(Event::Reply {
            ours: true,
            ok: true,
            lines: vec![
                b"%output %9 looks like output".to_vec(),
                b"%end 1 3 1".to_vec()
            ],
        })
    );
    assert_eq!(p.line(b"%begin 5 6 0"), None);
    assert_eq!(
        p.line(b"%error 5 6 0"),
        Some(Event::Reply {
            ours: false,
            ok: false,
            lines: vec![],
        })
    );
    assert_eq!(
        p.line(b"%output %3 hol\xc3\xa1\\015\\012\\134"),
        Some(Event::Output(3, b"hol\xc3\xa1\r\n\\".to_vec()))
    );
}

#[test]
fn captured_screen_text_is_not_a_notification() {
    let mut p = Parser::default();
    assert_eq!(p.line(b"%begin 1 8 1"), Some(Event::Begin));
    p.screen = true;
    assert_eq!(p.line(b"%pause %4"), None);
    assert_eq!(
        p.line(b"%end 1 8 1"),
        Some(Event::Reply {
            ours: true,
            ok: true,
            lines: vec![b"%pause %4".to_vec()]
        })
    );
    assert_eq!(p.line(b"%pause %4"), Some(Event::Pause(4)));
}

#[test]
fn extended_output_and_flow_notifications_parse() {
    let mut p = Parser::default();
    assert_eq!(
        p.line(b"%extended-output %4 15 : a : b\\015"),
        Some(Event::Output(4, b"a : b\r".to_vec()))
    );
    assert_eq!(p.line(b"%begin 1 7 1"), Some(Event::Begin));
    assert_eq!(
        p.line(b"%pause %4"),
        Some(Event::Pause(4)),
        "inside its reply"
    );
    assert!(matches!(p.line(b"%end 1 7 1"), Some(Event::Reply { .. })));
    assert_eq!(p.line(b"%continue %4"), Some(Event::Continue(4)));
    assert_eq!(
        p.line(b"%subscription-changed titles $0 - - - : x"),
        Some(Event::SubscriptionChanged)
    );
}

#[test]
fn layout_changes_keep_their_window_and_window_closes_parse() {
    let mut parser = Parser::default();
    let change = parser.line(b"%layout-change @3 b25f,80x24,0,0,7 b25f,80x24,0,0,7 *");
    let layout = Layout::parse("b25f,80x24,0,0,7").expect("parses");
    assert_eq!(change, Some(Event::LayoutChange(3, layout)));
    for line in [&b"%window-close @3"[..], b"%unlinked-window-close @4"] {
        assert_eq!(parser.line(line), Some(Event::WindowClose));
    }
}

#[test]
fn layouts_round_trip_with_tmux_checksums() {
    let s = "d099,120x40,0,0{60x40,0,0,0,59x40,61,0[59x20,61,0,1,59x19,61,21{29x19,61,21,2,29x19,91,21,3}]}";
    let layout = Layout::parse(s).expect("parses");
    assert_eq!(layout.to_tmux(), s);
    assert_eq!(layout.panes().len(), 4);
}

#[test]
fn lead_column_and_teammate_grid_tile_the_window() {
    // Three teammates: a 2x2 grid with the bottom pane spanning both columns.
    let grid = [(20, vec![34, 34]), (19, vec![69])];
    let layout = lead_and_grid(&[0, 1, 2, 3], 50, 40, &grid).expect("fits");
    assert_eq!(
        layout.to_tmux(),
        "4f6e,120x40,0,0{50x40,0,0,0,69x40,51,0[69x20,51,0{34x20,51,0,1,34x20,86,0,2},69x19,51,21,3]}"
    );
    assert!(
        lead_and_grid(&[0, 1], 50, 40, &grid).is_none(),
        "too few panes"
    );
    assert_eq!(
        lead_and_grid(&[7], 50, 40, &[]).map(|l| l.rect()),
        Some(Rect {
            width: 50,
            height: 40,
            x: 0,
            y: 0
        })
    );
}

#[test]
fn repaint_clears_then_draws_rows_and_cursor() {
    let bytes = repaint(&[b"a".to_vec(), b"b".to_vec()], 3, 1);
    let mut screen = crate::terminal::Emulator::new(10, 3);
    let _ = screen.feed(b"old\x1b[3");
    let _ = screen.feed(&bytes);
    let _ = screen.feed(b"X");
    assert_eq!(
        screen.text().lines().take(2).collect::<Vec<_>>(),
        ["a         ", "b  X      "]
    );
}
