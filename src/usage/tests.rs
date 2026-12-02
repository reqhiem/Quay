use super::log::claude_window;
use super::*;

fn claude_row(request: &str, input: u64, output: u64) -> String {
    format!(
        r#"{{"type":"assistant","isSidechain":false,"requestId":"{request}","message":{{"model":"claude-opus-5-5","usage":{{"input_tokens":{input},"cache_read_input_tokens":1000,"cache_creation_input_tokens":0,"output_tokens":{output}}}}}}}"#
    )
}

fn feed(log: &mut Log, lines: &[String]) -> Usage {
    lines.iter().for_each(|line| log.feed(line));
    log.usage()
}

#[test]
fn claude_should_count_each_request_once() {
    let mut log = Log::Claude(Claude::default());
    let rows = [
        claude_row("req_1", 10, 5),
        claude_row("req_1", 10, 5),
        claude_row("req_2", 20, 7),
        claude_row("req_2", 20, 9),
    ];
    assert_eq!(feed(&mut log, &rows).tokens, 1015 + 1029);
}

#[test]
fn claude_context_should_be_the_last_prompt_over_the_window() {
    let mut log = Log::Claude(Claude::default());
    let usage = feed(
        &mut log,
        &[claude_row("a", 9_000, 1), claude_row("b", 99_000, 1)],
    );
    assert_eq!(usage.context, Some(0.1));
}

#[test]
fn claude_should_skip_sidechains_for_context_and_other_rows() {
    let mut log = Log::Claude(Claude::default());
    let side =
        claude_row("s", 500_000, 1).replace(r#""isSidechain":false"#, r#""isSidechain":true"#);
    let rows = [
        claude_row("a", 99_000, 1),
        side,
        r#"{"type":"user","message":{"content":"hi"}}"#.into(),
        "not json".into(),
    ];
    let usage = feed(&mut log, &rows);
    assert_eq!(usage.context, Some(0.1));
    assert_eq!(usage.tokens, 100_001 + 501_001);
}

#[test]
fn claude_window_should_know_older_models() {
    assert_eq!(claude_window("claude-haiku-4-5-20251001", 1_000), 200_000);
    assert_eq!(
        claude_window("claude-sonnet-4-5-20250929", 300_000),
        1_000_000
    );
    assert_eq!(claude_window("claude-sonnet-5-5", 1_000), 1_000_000);
}

#[test]
fn codex_should_keep_the_last_token_count() {
    let mut log = Log::Codex(Codex::default());
    let count = |total: u64, last: u64| {
        format!(
            r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"total_tokens":{total}}},"last_token_usage":{{"total_tokens":{last}}},"model_context_window":200000}}}}}}"#
        )
    };
    let rows = [
        count(1_000, 500),
        count(3_000, 50_000),
        r#"{"type":"event_msg","payload":{"type":"token_count","info":null}}"#.into(),
        r#"{"type":"response_item","payload":{"type":"message"}}"#.into(),
    ];
    let usage = feed(&mut log, &rows);
    assert_eq!(
        usage,
        Usage {
            tokens: 3_000,
            context: Some(0.25)
        }
    );
}

#[test]
fn codex_should_add_up_earlier_sessions() {
    let mut log = Log::Codex(Codex {
        tokens: 400,
        ..Codex::default()
    });
    log.next_session();
    assert_eq!(log.usage().tokens, 400);
}

#[test]
fn is_rollout_of_should_match_cli_sessions_in_the_worktree() {
    let dir = std::env::temp_dir().join(format!("quay-usage-{}", session_id()));
    fs::create_dir_all(&dir).unwrap();
    let meta = |originator: &str| {
        format!(
            r#"{{"type":"session_meta","payload":{{"cwd":"/w","originator":"{originator}","thread_source":"user"}}}}"#
        )
    };
    let check = |name: &str, body: &str| {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        is_rollout_of(&path, &["/w".into()])
    };
    assert_eq!(
        check("rollout-1.jsonl", &(meta("codex-tui") + "\n")),
        Some(true)
    );
    assert_eq!(
        check("rollout-2.jsonl", &(meta("codex_vscode") + "\n")),
        Some(false)
    );
    assert_eq!(check("rollout-3.jsonl", &meta("codex-tui")), None);
    assert_eq!(
        check("notes.jsonl", &(meta("codex-tui") + "\n")),
        Some(false)
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn after_clear_should_skip_sessions_of_other_panes() {
    let dir = std::env::temp_dir().join(format!("quay-usage-{}", session_id()));
    fs::create_dir_all(&dir).unwrap();
    let write = |name: &str| {
        let path = dir.join(name);
        fs::write(&path, "{}\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        path
    };
    let current = write(&format!("{}.jsonl", session_id()));
    let since = SystemTime::UNIX_EPOCH;
    write(&format!("{}.jsonl", session_id()));
    assert_eq!(after_clear(&current, since), None);
    let cleared = write("0f0e0d0c-0000-4000-8000-000000000000.jsonl");
    write(&format!("{}.jsonl", session_id()));
    assert_eq!(after_clear(&current, since), Some(cleared));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn complete_should_hold_back_a_partial_last_line() {
    assert_eq!(complete(b"{\"a\":1}\n{\"b\""), b"{\"a\":1}\n");
    assert_eq!(complete(b"{\"b\""), b"");
}

#[test]
fn session_id_should_be_a_v4_uuid() {
    let id = session_id();
    let groups: Vec<usize> = id.split('-').map(str::len).collect();
    assert_eq!(groups, [8, 4, 4, 4, 12]);
    assert_eq!(&id[14..15], "4");
    assert!("89ab".contains(&id[19..20]));
    assert_ne!(id, session_id());
}

#[test]
fn a_team_should_keep_and_save_its_leads_id_before_the_lead_logs() {
    let launch = Launch {
        location: crate::project::Location {
            host: Host::Local,
            path: "/w".into(),
        },
        path: "/w".into(),
        agent: Agent::ClaudeTeams,
        yolo: true,
    };
    let id = session_id();
    let tracker = Tracker::resume(&launch, &id).unwrap();
    assert!(!tracker.logged());
    assert_eq!(
        (tracker.session_id(), tracker.session()),
        (Some(&*id), Some(&*id))
    );
}

#[test]
fn short_should_abbreviate() {
    assert_eq!(
        [850, 4_520, 45_300, 1_230_000].map(short),
        ["850", "4.5k", "45k", "1.2M"]
    );
}
