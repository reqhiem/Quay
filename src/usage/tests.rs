use super::log::claude_window;
use super::*;

fn claude_row(request: &str, input: u64, output: u64) -> String {
    format!(
        r#"{{"type":"assistant","isSidechain":false,"requestId":"{request}","message":{{"model":"claude-opus-5-5","usage":{{"input_tokens":{input},"cache_read_input_tokens":1000,"cache_creation_input_tokens":0,"output_tokens":{output}}}}}}}"#
    )
}

fn feed(log: &mut Log, lines: &[String]) -> Usage {
    lines.iter().for_each(|line| log.feed(line, true));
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
    let usage = feed(&mut log, &rows);
    assert_eq!(
        (usage.total.tokens.total(), usage.requests.len()),
        (1015 + 1029, 2)
    );
}

#[test]
fn usage_should_list_named_models_without_a_price_and_skip_empty_requests() {
    let row = |request: &str, model: &str, input: u64| {
        format!(
            r#"{{"type":"assistant","isSidechain":false,"requestId":"{request}","message":{{"model":"{model}","usage":{{"input_tokens":{input},"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}}}}}"#
        )
    };
    let mut log = Log::Claude(Claude::default());
    let rows = [
        row("a", "claude-opus-5-5", 10),
        row("b", "mystery", 10),
        row("c", "mystery", 10),
        row("d", "empty", 0),
        row("e", " ", 10),
    ];
    let usage = feed(&mut log, &rows);
    assert_eq!(usage.unpriced, ["mystery"]);
    assert_eq!(usage.total.cost.to_string(), "~<$0.01");
}

#[test]
fn claude_should_keep_each_kind_and_the_1h_cache_write() {
    let mut log = Log::Claude(Claude::default());
    let row = r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-12-03T10:00:00.000Z","requestId":"r","message":{"model":"claude-opus-5-5","usage":{"input_tokens":3,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":40,"cache_creation":{"ephemeral_1h_input_tokens":30,"ephemeral_5m_input_tokens":10}}}}"#;
    assert_eq!(
        feed(&mut log, &[row.into()]).requests,
        [Request {
            session: "s1".into(),
            model: "claude-opus-5-5".into(),
            at: "2026-12-03T10:00:00.000Z".into(),
            tokens: Tokens {
                input: 3,
                output: 5,
                cache_read: 100,
                cache_write: 40,
                cache_write_1h: 30,
            },
        }]
    );
}

#[test]
fn claude_should_keep_a_copied_request_in_its_first_session() {
    let mut log = Log::Claude(Claude::default());
    let row = |session: &str, at: &str, output: u64| {
        format!(
            r#"{{"type":"assistant","sessionId":"{session}","timestamp":"{at}","requestId":"r","message":{{"model":"claude-opus-5-5","usage":{{"input_tokens":1,"output_tokens":{output}}}}}}}"#
        )
    };
    let rows = [
        row("a", "2026-12-03T10:00:00Z", 1),
        row("a", "2026-12-03T10:00:01Z", 2),
        row("b", "2026-12-03T11:00:00Z", 3),
    ];
    let request = &feed(&mut log, &rows).requests[0];
    assert_eq!(
        (
            request.session.as_str(),
            request.at.as_str(),
            request.tokens.output
        ),
        ("a", "2026-12-03T10:00:00Z", 3)
    );
}

/// A team lead's tracker, following `file`.
fn claude_tracker(file: PathBuf) -> Tracker {
    Tracker {
        find: Find::Claude {
            id: file.file_stem().unwrap().to_string_lossy().into(),
            follows_clear: false,
            listed: None,
        },
        started: SystemTime::now(),
        file: Some(file),
        offset: 0,
        team: Team::default(),
        subagents: Vec::new(),
        subagent_dirs: Vec::new(),
        log: Log::Claude(Claude::default()),
    }
}

#[test]
fn refresh_should_return_none_while_no_new_row_is_complete() {
    let dir = std::env::temp_dir().join(format!("quay-usage-{}", session_id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("log.jsonl");
    let mut tracker = claude_tracker(path.clone());
    let mut refresh = |body: String| {
        fs::write(&path, body).unwrap();
        tracker.refresh().map(|usage| usage.total.tokens.total())
    };
    let a = claude_row("a", 10, 5) + "\n";
    let b = claude_row("b", 20, 5) + "\n";
    let read = [
        refresh(a.clone()),
        refresh(a.clone()),
        refresh(a.clone() + r#"{"type":"#),
        refresh(a + &b),
    ];
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(read, [Some(1_015), None, None, Some(1_015 + 1_025)]);
}

fn side(request: &str, input: u64) -> String {
    claude_row(request, input, 1).replace(r#""isSidechain":false"#, r#""isSidechain":true"#) + "\n"
}

fn user_row(team: &str) -> String {
    format!(r#"{{"type":"user","teamName":"{team}","message":{{"content":"hi"}}}}"#) + "\n"
}

#[test]
fn refresh_should_count_teammates_of_the_leads_and_worktree_folders_only() {
    let projects = std::env::temp_dir().join(format!("quay-usage-{}", session_id()));
    let dir = projects.join("-w");
    let worktree = projects.join("-w--claude-worktrees-x");
    let elsewhere = projects.join("-w-x");
    let lead = session_id();
    let team = format!("session-{}", &lead[..8]);
    let (one, two) = (session_id(), session_id());
    fs::create_dir_all(dir.join(&one).join("subagents")).unwrap();
    fs::create_dir_all(&elsewhere).unwrap();
    let log = |id: &str| dir.join(format!("{id}.jsonl"));
    fs::write(log(&lead), claude_row("lead", 99_000, 1) + "\n").unwrap();
    fs::write(
        elsewhere.join("three.jsonl"),
        user_row(&team) + &claude_row("three", 60, 1) + "\n",
    )
    .unwrap();
    let setting = r#"{"type":"agent-setting"}"#.to_owned() + "\n";
    fs::write(
        log(&one),
        setting.clone() + &user_row(&team) + &claude_row("one", 10, 1) + "\n",
    )
    .unwrap();
    fs::write(
        dir.join(&one).join("subagents/agent-x.jsonl"),
        side("x", 20),
    )
    .unwrap();
    fs::write(
        log("other-team"),
        user_row("session-ffffffff") + &claude_row("o", 30, 1) + "\n",
    )
    .unwrap();
    fs::write(
        log("plain"),
        r#"{"type":"user","message":{"content":"hi"}}"#.to_owned()
            + "\n"
            + &claude_row("p", 40, 1)
            + "\n",
    )
    .unwrap();
    let mut tracker = claude_tracker(log(&lead));
    let first = tracker.refresh().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::create_dir_all(&worktree).unwrap();
    let two = worktree.join(format!("{two}.jsonl"));
    fs::write(&two, &setting).unwrap();
    let unjudged = tracker.refresh().map(|usage| usage.total.tokens.total());
    fs::write(
        &two,
        setting + &user_row(&team) + &claude_row("two", 50, 1) + "\n",
    )
    .unwrap();
    let joined = tracker.refresh().map(|usage| usage.total.tokens.total());
    fs::remove_dir_all(projects).unwrap();
    let first_tokens = 100_001 + 1_011 + 1_021;
    assert_eq!(
        (first.total.tokens.total(), first.context, unjudged, joined),
        (first_tokens, Some(0.1), None, Some(first_tokens + 1_051))
    );
}

#[test]
fn refresh_should_check_an_unjudged_log_again_only_once_it_grows() {
    let projects = std::env::temp_dir().join(format!("quay-usage-{}", session_id()));
    let dir = projects.join("-w");
    fs::create_dir_all(&dir).unwrap();
    let lead = session_id();
    let user = user_row(&format!("session-{}", &lead[..8]));
    let lead = dir.join(format!("{lead}.jsonl"));
    fs::write(&lead, claude_row("lead", 99_000, 1) + "\n").unwrap();
    let mut tracker = claude_tracker(lead);
    let padded =
        |n: usize| format!(r#"{{"type":"agent-setting","pad":"{}"}}"#, "x".repeat(n)) + "\n";
    let setting = padded(user.len() - padded(0).len());
    let (one, gone) = (dir.join("one.jsonl"), dir.join("gone.jsonl"));
    fs::write(&one, &setting).unwrap();
    fs::write(&gone, &setting).unwrap();
    tracker.refresh();
    fs::remove_file(gone).unwrap();
    fs::write(&one, &user).unwrap();
    let same_size = tracker.refresh().map(|usage| usage.total.tokens.total());
    let pending = tracker.team.pending.len();
    fs::write(&one, user + &claude_row("one", 10, 1) + "\n").unwrap();
    let grown = tracker.refresh().map(|usage| usage.total.tokens.total());
    fs::remove_dir_all(projects).unwrap();
    assert_eq!(
        (same_size, pending, grown),
        (None, 1, Some(100_001 + 1_011))
    );
}

#[test]
fn refresh_should_count_subagents_once_and_pick_up_new_ones() {
    let dir = std::env::temp_dir().join(format!("quay-usage-{}", session_id()));
    let id = session_id();
    let subagents = dir.join(&id).join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    let main = dir.join(format!("{id}.jsonl"));
    fs::write(
        &main,
        claude_row("main", 99_000, 1) + "\n" + &side("both", 10),
    )
    .unwrap();
    let agent_a = subagents.join("agent-a.jsonl");
    fs::write(&agent_a, side("both", 10) + &side("a", 20)).unwrap();
    fs::write(subagents.join("agent-a.meta.json"), "{}\n").unwrap();
    let mut tracker = claude_tracker(main);
    let first = tracker.refresh().unwrap();
    let idle = tracker.refresh().map(|usage| usage.total.tokens.total());
    fs::write(
        &agent_a,
        side("both", 10) + &side("a", 20) + &side("a2", 30),
    )
    .unwrap();
    let grown = tracker.refresh().map(|usage| usage.total.tokens.total());
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(subagents.join("agent-b.jsonl"), side("b", 40)).unwrap();
    let added = tracker.refresh().map(|usage| usage.total.tokens.total());
    fs::remove_dir_all(dir).unwrap();
    let first_tokens = 100_001 + 1_011 + 1_021;
    assert_eq!(
        (
            first.total.tokens.total(),
            first.context,
            idle,
            grown,
            added
        ),
        (
            first_tokens,
            Some(0.1),
            None,
            Some(first_tokens + 1_031),
            Some(first_tokens + 1_031 + 1_041)
        )
    );
}

#[test]
fn refresh_should_follow_workflow_agents() {
    let dir = std::env::temp_dir().join(format!("quay-usage-{}", session_id()));
    let id = session_id();
    let workflow = dir.join(&id).join("subagents/workflows/wf_1");
    fs::create_dir_all(&workflow).unwrap();
    let main = dir.join(format!("{id}.jsonl"));
    fs::write(&main, claude_row("main", 99_000, 1) + "\n").unwrap();
    fs::write(workflow.join("agent-w1.jsonl"), side("w1", 10)).unwrap();
    fs::write(workflow.join("agent-w1.meta.json"), "{}\n").unwrap();
    fs::write(workflow.join("journal.jsonl"), side("journal", 50)).unwrap();
    let mut tracker = claude_tracker(main);
    let first = tracker.refresh().map(|usage| usage.total.tokens.total());
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(workflow.join("agent-w2.jsonl"), side("w2", 20)).unwrap();
    let added = tracker.refresh().map(|usage| usage.total.tokens.total());
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(
        (first, added),
        (Some(100_001 + 1_011), Some(100_001 + 1_011 + 1_021))
    );
}

#[test]
fn refresh_should_list_a_fresh_folder_again_though_its_mtime_holds() {
    let dir = std::env::temp_dir().join(format!("quay-usage-{}", session_id()));
    let id = session_id();
    let subagents = dir.join(&id).join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    let main = dir.join(format!("{id}.jsonl"));
    fs::write(&main, claude_row("main", 99_000, 1) + "\n").unwrap();
    fs::write(subagents.join("agent-a.jsonl"), side("a", 10)).unwrap();
    let mut tracker = claude_tracker(main);
    let first = tracker.refresh().map(|usage| usage.total.tokens.total());
    let listed = fs::metadata(&subagents).unwrap().modified().unwrap();
    fs::write(subagents.join("agent-b.jsonl"), side("b", 20)).unwrap();
    File::open(&subagents)
        .unwrap()
        .set_modified(listed)
        .unwrap();
    let added = tracker.refresh().map(|usage| usage.total.tokens.total());
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(
        (first, added),
        (Some(100_001 + 1_011), Some(100_001 + 1_011 + 1_021))
    );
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
    assert_eq!(usage.total.tokens.total(), 100_001 + 501_001);
}

/// A request whose main model calls the advisor `advisors` times, each call followed by another
/// main call reading 500 more tokens from the cache.
fn advisor_row(advisors: u64) -> String {
    let main = |cache_read: u64| serde_json::json!({"type": "message", "input_tokens": 2, "cache_read_input_tokens": cache_read, "output_tokens": 10});
    let advisor = serde_json::json!({"type": "advisor_message", "model": "claude-fable-5-2", "input_tokens": 120_000, "cache_read_input_tokens": 0, "output_tokens": 900});
    let mut iterations = vec![main(100_000)];
    for i in 1..=advisors {
        iterations.extend([advisor.clone(), main(100_000 + 500 * i)]);
    }
    let cache_read: u64 = iterations
        .iter()
        .filter_map(|call| call["cache_read_input_tokens"].as_u64())
        .sum();
    serde_json::json!({"type": "assistant", "requestId": "r", "message": {"model": "claude-opus-5-5", "usage": {
        "input_tokens": 2 * (advisors + 1),
        "cache_read_input_tokens": cache_read,
        "output_tokens": 10 * (advisors + 1),
        "iterations": iterations,
    }}})
    .to_string()
}

#[test]
fn claude_should_count_an_advisor_call_under_its_model() {
    let mut log = Log::Claude(Claude::default());
    let usage = feed(&mut log, &[advisor_row(1)]);
    let requests: Vec<_> = usage
        .requests
        .iter()
        .map(|r| (r.model.as_str(), r.tokens.total()))
        .collect();
    assert_eq!(
        requests,
        [
            ("claude-opus-5-5", 4 + 200_500 + 20),
            ("claude-fable-5-2", 120_900)
        ]
    );
}

#[test]
fn claude_should_count_each_advisor_call_once() {
    let mut log = Log::Claude(Claude::default());
    let usage = feed(&mut log, &[advisor_row(2), advisor_row(2)]);
    assert_eq!(
        (usage.requests.len(), usage.total.tokens.total()),
        (3, 6 + 301_500 + 30 + 2 * 120_900)
    );
}

#[test]
fn claude_context_should_be_the_last_main_call() {
    let mut log = Log::Claude(Claude::default());
    let usage = feed(&mut log, &[advisor_row(1)]);
    assert_eq!(usage.context, Some(100_502.0 / 1_000_000.0));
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

fn codex_count(input: u64, cached: u64, output: u64, total: u64) -> String {
    format!(
        r#"{{"type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"total_tokens":{total}}},"last_token_usage":{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output},"total_tokens":{}}},"model_context_window":200000}}}}}}"#,
        input + output
    )
}

#[test]
fn codex_should_keep_each_kind_with_its_session_and_model() {
    let mut log = Log::Codex(Codex::default());
    let rows = [
        r#"{"type":"session_meta","payload":{"id":"s1"}}"#.into(),
        r#"{"type":"turn_context","payload":{"model":"gpt-a"}}"#.into(),
        r#"{"type":"event_msg","timestamp":"2026-12-03T10:00:00.000Z","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":1050},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":600,"cache_write_input_tokens":100,"output_tokens":50,"reasoning_output_tokens":20,"total_tokens":1050}}}}"#.into(),
    ];
    assert_eq!(
        feed(&mut log, &rows).requests,
        [Request {
            session: "s1".into(),
            model: "gpt-a".into(),
            at: "2026-12-03T10:00:00.000Z".into(),
            tokens: Tokens {
                input: 300,
                output: 50,
                cache_read: 600,
                cache_write: 100,
                cache_write_1h: 0,
            },
        }]
    );
}

#[test]
fn codex_should_add_up_last_token_usage_and_skip_repeats() {
    let mut log = Log::Codex(Codex::default());
    let rows = [
        codex_count(400, 0, 100, 500),
        codex_count(40_000, 30_000, 10_000, 50_500),
        codex_count(40_000, 30_000, 10_000, 50_500),
        r#"{"type":"event_msg","payload":{"type":"token_count","info":null}}"#.into(),
        r#"{"type":"response_item","payload":{"type":"message"}}"#.into(),
    ];
    let usage = feed(&mut log, &rows);
    assert_eq!(
        (
            usage.total.tokens.total(),
            usage.requests.len(),
            usage.context
        ),
        (50_500, 2, Some(0.25))
    );
}

#[test]
fn codex_should_add_up_earlier_sessions() {
    let mut log = Log::Codex(Codex::default());
    feed(&mut log, &[codex_count(300, 0, 100, 400)]);
    log.next_session();
    assert_eq!(
        feed(&mut log, &[codex_count(300, 0, 100, 400)])
            .total
            .tokens
            .total(),
        800
    );
}

#[test]
fn codex_should_count_a_rewritten_log_once() {
    let mut log = Log::Codex(Codex::default());
    feed(&mut log, &[codex_count(300, 0, 100, 400)]);
    log.next_session();
    let rows = [codex_count(500, 0, 100, 600)];
    feed(&mut log, &rows);
    log.rewind();
    assert_eq!(feed(&mut log, &rows).total.tokens.total(), 1_000);
}

#[test]
fn codex_should_count_events_without_totals() {
    let mut log = Log::Codex(Codex::default());
    let row =
        codex_count(300, 0, 100, 400).replace(r#""total_token_usage":{"total_tokens":400},"#, "");
    assert_eq!(
        feed(&mut log, &[row.clone(), row]).total.tokens.total(),
        800
    );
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
        [850, 4_520, 45_300, 1_230_000, 1_349_600_000].map(short),
        ["850", "4.5k", "45k", "1.2M", "1.3B"]
    );
}
