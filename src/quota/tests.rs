// Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
use super::fetch::{
    AGY_MIN, agy_version, antigravity_limits, claude_limits, codex_limits, fetch, ran_model_turn,
    rfc3339, should_poll_local_agy,
};
use super::{Level, Limit, PROVIDERS, Reading, STALE_SECS, plan_name, until};
use serde_json::json;

#[test]
fn rfc3339_reads_offsets_fractions_and_epoch() {
    assert_eq!(rfc3339("2026-11-29T19:47:55Z"), Some(1_795_981_675));
    assert_eq!(
        rfc3339("2026-11-29T16:10:00.281418+00:00"),
        Some(1_795_968_600)
    );
    assert_eq!(rfc3339("2026-11-29T13:10:00-03:00"), Some(1_795_968_600));
    assert_eq!(rfc3339("1970-01-01T00:00:00Z"), None);
    assert_eq!(rfc3339("soon"), None);
}

#[test]
fn claude_reads_five_hour_and_weekly() {
    let usage = json!({
        "five_hour": {"utilization": 24.0, "resets_at": "2026-11-29T16:10:00.281418+00:00"},
        "seven_day": {"utilization": 46.0, "resets_at": "2026-12-04T02:00:00.281441+00:00"},
        "seven_day_opus": null,
    });
    let limits = claude_limits(&usage);
    assert_eq!(
        limits,
        [
            Limit {
                label: "5h".into(),
                used: 24.0,
                resets_at: Some(1_795_968_600)
            },
            Limit {
                label: "Weekly".into(),
                used: 46.0,
                resets_at: rfc3339("2026-12-04T02:00:00Z")
            },
        ]
    );
}

#[test]
fn codex_reads_rate_limits_from_token_count() {
    let event = json!({"type": "event_msg", "payload": {"type": "token_count", "rate_limits": {
        "limit_id": "codex",
        "primary": {"used_percent": 29.0, "window_minutes": 300, "resets_at": 1_791_588_099},
        "secondary": {"used_percent": 6.0, "window_minutes": 10080, "resets_at": 1_792_127_201},
    }}});
    let limits = codex_limits(&event).unwrap();
    assert_eq!(limits[0].label, "5h");
    assert_eq!(limits[0].used, 29.0);
    assert_eq!(limits[1].label, "Weekly");
    assert_eq!(limits[1].resets_at, Some(1_792_127_201));
}

#[test]
fn codex_skips_events_without_limits_and_other_pools() {
    let bare = json!({"payload": {"type": "token_count", "rate_limits": null}});
    assert_eq!(codex_limits(&bare), None);
    let pool = json!({"payload": {"rate_limits": {"limit_id": "gpt-x",
        "primary": {"used_percent": 1.0, "window_minutes": 300}}}});
    assert_eq!(codex_limits(&pool), None);
}

#[test]
fn passed_reset_reads_as_unused() {
    let limit = Limit {
        label: "5h".into(),
        used: 29.0,
        resets_at: Some(100),
    };
    assert_eq!(limit.used_at(99), 29.0);
    assert_eq!(limit.used_at(100), 0.0);
}

#[test]
fn antigravity_reads_groups_and_skips_disabled() {
    let reply = json!({"conversation_id": "", "status": "SUCCESS", "num_turns": 0,
    "command": {"name": "usage", "data": {"groups": [
        {"name": "Gemini Models", "buckets": [
            {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.5, "reset_time": "2026-12-03T16:14:19Z"},
            {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.88, "reset_time": "2026-11-29T19:47:55Z"},
            {"id": "gemini-x", "window": "5h", "remaining_fraction": 0.1, "disabled": true},
        ]},
        {"name": "Claude and GPT models", "buckets": [
            {"id": "3p-5h", "window": "5h", "remaining_fraction": 1, "reset_time": "1970-01-01T00:00:00Z"},
        ]},
    ]}}});
    assert!(!ran_model_turn(&reply));
    let limits = antigravity_limits(&reply).unwrap();
    let labels: Vec<_> = limits.iter().map(|l| l.label.as_str()).collect();
    assert_eq!(labels, ["Gemini 5h", "Gemini Weekly", "Claude/GPT 5h"]);
    assert!((limits[0].used - 12.0).abs() < 1e-9);
    assert_eq!(limits[0].resets_at, Some(1_795_981_675));
    assert_eq!(limits[2].resets_at, None);
}

#[test]
fn antigravity_flags_a_billed_prompt_reply() {
    let prompt = json!({"conversation_id": "abc", "status": "SUCCESS", "num_turns": 1});
    assert!(ran_model_turn(&prompt));
    assert_eq!(antigravity_limits(&prompt), None);
}

#[test]
fn agy_version_parses_and_compares() {
    assert_eq!(agy_version("agy 1.5.20\n"), Some((1, 5, 20)));
    assert!(agy_version("1.1.10").unwrap() < AGY_MIN);
    assert_eq!(agy_version("unknown"), None);
}

#[test]
fn level_follows_the_displayed_percentage() {
    assert_eq!(Level::of(74.4), Level::Normal);
    assert_eq!(Level::of(74.5), Level::High);
    assert_eq!(Level::of(89.4), Level::High);
    assert_eq!(Level::of(89.6), Level::Critical);
}

#[test]
fn reading_goes_stale_after_fifteen_minutes() {
    let reading = Reading {
        limits: vec![],
        plan: None,
        read_at: 1_000,
    };
    assert!(!reading.stale(999 + STALE_SECS));
    assert!(reading.stale(1_000 + STALE_SECS));
}

#[test]
fn plan_names_are_capitalised_and_sanitised() {
    assert_eq!(plan_name("max").as_deref(), Some("Max"));
    assert_eq!(plan_name("a b"), None);
    assert_eq!(plan_name(""), None);
}

#[test]
fn until_formats_the_largest_units() {
    assert_eq!(until(30), "1m");
    assert_eq!(until(2 * 3600 + 15 * 60), "2h 15m");
    assert_eq!(until(4 * 86_400 + 2 * 3600 + 59), "4d 2h");
}

#[test]
fn local_agy_poll_skips_when_ssh_token_file_exists() {
    let dir = std::env::temp_dir().join(format!("quay-agy-guard-{}", std::process::id()));
    let agy_dir = dir.join(".gemini/antigravity-cli");
    std::fs::create_dir_all(&agy_dir).unwrap();
    assert!(should_poll_local_agy(Some(&dir)));
    std::fs::write(agy_dir.join("antigravity-oauth-token"), "{}").unwrap();
    assert!(!should_poll_local_agy(Some(&dir)));
    assert!(!should_poll_local_agy(None));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Live read of this machine's accounts; prints percentages only, never credentials.
#[test]
#[ignore]
fn live_fetch() {
    for (name, limits) in PROVIDERS.into_iter().zip(fetch()) {
        match limits {
            Some(limits) => {
                for l in limits.limits {
                    println!("{name} {}: {:.1}% reset {:?}", l.label, l.used, l.resets_at);
                }
            }
            None => println!("{name}: unavailable"),
        }
    }
}
