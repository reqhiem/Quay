// Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
use std::process::Command;
use std::time::{Duration, Instant};
use std::{fs, thread};

use super::fetch::{
    AGY_MIN, FetchOutcome, agy_version, antigravity, antigravity_limits, claude_limits,
    claude_ssh_command, codex_limits, codex_reading_from_line, codex_ssh_command, fetch,
    kill_running, login_shell_command, no_browser_path, parse_antigravity_output, parse_claude_ssh,
    ran_model_turn, rfc3339, run, should_poll_local_agy,
};
use super::{
    HostSwitch, Level, Limit, PROVIDERS, QuotaCache, Reading, STALE_SECS, plan_name, until,
};
use crate::project::Host;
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

#[test]
fn host_cache_tracks_readings_staleness_and_agy_billed_per_host() {
    let mut cache = QuotaCache::new();
    let local = Host::Local;
    let box_a = Host::Ssh("me@box-a".into());
    let box_b = Host::Ssh("me@box-b".into());

    assert_eq!(cache.switch_host(Host::Local, 100), HostSwitch::Unchanged);
    assert_eq!(
        cache.switch_host(box_a.clone(), 100),
        HostSwitch::NeedsFetch
    );
    assert_eq!(cache.switch_host(box_a.clone(), 105), HostSwitch::Unchanged);

    let box_a_reading = Reading {
        limits: vec![Limit {
            label: "5h".into(),
            used: 42.0,
            resets_at: None,
        }],
        plan: Some("Max".into()),
        read_at: 100,
    };
    cache.apply(
        &box_a,
        FetchOutcome {
            readings: [Some(box_a_reading.clone()), None, None],
            agy_billed: true,
        },
        100,
    );
    assert!(cache.agy_billed(&box_a));
    assert!(!cache.agy_billed(&local));
    assert!(!cache.agy_billed(&box_b));

    assert_eq!(
        cache.switch_host(local.clone(), 110),
        HostSwitch::NeedsFetch
    );
    cache.apply(&local, FetchOutcome::default(), 110);

    assert_eq!(
        cache.switch_host(box_a.clone(), 100 + STALE_SECS - 1),
        HostSwitch::Cached
    );
    assert_eq!(
        cache.active_entry().unwrap().readings[0]
            .as_ref()
            .unwrap()
            .limits,
        box_a_reading.limits
    );

    cache.apply(&box_a, FetchOutcome::default(), 100 + STALE_SECS - 1);
    assert!(cache.active_entry().unwrap().readings[0].is_some());

    assert_eq!(cache.switch_host(local.clone(), 200), HostSwitch::Cached);
    assert_eq!(
        cache.switch_host(box_a, 100 + STALE_SECS - 1 + STALE_SECS),
        HostSwitch::NeedsFetch
    );
}

#[test]
fn billed_flag_short_circuits_antigravity_for_that_host_only() {
    let remote = Host::Ssh("unreachable.invalid".into());
    assert!(antigravity(&remote, true).1);
    assert!(antigravity(&remote, true).0.is_none());

    let reply = json!({"conversation_id": "c1", "status": "SUCCESS", "num_turns": 1}).to_string();
    let (reading, billed) = parse_antigravity_output(&reply);
    assert!(reading.is_none());
    assert!(billed);
}

#[test]
fn claude_ssh_parser_reads_plan_and_usage() {
    let out = json!({
        "plan": "max",
        "usage": {
            "five_hour": {"utilization": 15.0, "resets_at": "2026-11-29T16:10:00Z"},
            "seven_day": {"utilization": 30.0, "resets_at": "2026-12-04T02:00:00Z"},
        }
    })
    .to_string();
    let reading = parse_claude_ssh(&out).unwrap();
    assert_eq!(reading.plan.as_deref(), Some("Max"));
    assert_eq!(reading.limits.len(), 2);
    assert_eq!(reading.limits[0].used, 15.0);
    assert_eq!(parse_claude_ssh("not-json").map(|r| r.limits), None);
}

#[test]
fn claude_ssh_command_passes_syntax_and_keeps_curl_config_on_stdin() {
    let cmd = claude_ssh_command();
    assert!(cmd.contains("--config"));
    assert!(cmd.contains("CLAUDE_CONFIG_DIR:-$HOME/.claude"));
    let ok = Command::new("sh")
        .args(["-n", "-c", &cmd])
        .status()
        .unwrap()
        .success();
    assert!(ok);
}

#[test]
fn codex_ssh_command_returns_only_latest_valid_token_count_line() {
    let base = std::env::temp_dir().join(format!("quay-codex-ssh-{}", std::process::id()));
    let day1 = base.join("sessions/2026/11/28");
    let day2 = base.join("sessions/2026/11/29");
    std::fs::create_dir_all(&day1).unwrap();
    std::fs::create_dir_all(&day2).unwrap();

    let old_file = day1.join("rollout-old.jsonl");
    let new_file = day2.join("rollout-new.jsonl");
    let valid_line = json!({
        "timestamp": "2026-11-29T10:00:00Z",
        "payload": {
            "type": "token_count",
            "rate_limits": {
                "limit_id": "codex",
                "plan_type": "pro",
                "primary": {"used_percent": 33.0, "window_minutes": 300, "resets_at": 1_795_990_000},
                "secondary": {"used_percent": 12.0, "window_minutes": 10080, "resets_at": 1_796_500_000},
            }
        }
    })
    .to_string();
    let other_pool = json!({
        "timestamp": "2026-11-29T10:05:00Z",
        "payload": {"type": "token_count", "rate_limits": {"limit_id": "gpt-x", "primary": {"used_percent": 99.0, "window_minutes": 300}}}
    })
    .to_string();
    std::fs::write(&old_file, format!("{valid_line}\n{other_pool}\n")).unwrap();
    // Ensure new_file is strictly newer on disk, with only null rate_limits.
    std::thread::sleep(std::time::Duration::from_millis(20));
    let null_line = json!({
        "timestamp": "2026-11-29T11:00:00Z",
        "payload": {"type": "token_count", "rate_limits": null}
    })
    .to_string();
    std::fs::write(&new_file, format!("{null_line}\n")).unwrap();

    // The fallback's tools alone, so the run without python3 takes the shell branch.
    let bin = base.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    for tool in ["sh", "ls", "head", "grep", "awk", "tail"] {
        let real = std::env::split_paths(&path)
            .map(|dir| dir.join(tool))
            .find(|tool| tool.exists())
            .unwrap();
        std::os::unix::fs::symlink(real, bin.join(tool)).unwrap();
    }
    for path in [path, bin.into_os_string()] {
        let out = Command::new("sh")
            .args(["-c", &codex_ssh_command()])
            .env("CODEX_HOME", &base)
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.lines().count(), 1);
        let reading = codex_reading_from_line(stdout.trim()).unwrap();
        assert_eq!(reading.plan.as_deref(), Some("Pro"));
        assert_eq!(reading.limits[0].used, 33.0);
        assert_eq!(reading.read_at, rfc3339("2026-11-29T10:00:00Z").unwrap());
    }

    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn login_shell_command_passes_env_and_runs_under_shell() {
    let cmd = login_shell_command(
        "AGY_CLI_DISABLE_AUTO_UPDATE=true printenv AGY_CLI_DISABLE_AUTO_UPDATE",
    );
    let out = Command::new("sh")
        .args(["-c", &cmd])
        .env("SHELL", "/bin/sh")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "true");
}

#[test]
fn no_browser_path_puts_a_failing_xdg_open_first() {
    let runtime = std::env::temp_dir().join(format!("quay-no-browser-{}", std::process::id()));
    let path = no_browser_path(&runtime).unwrap();
    let out = Command::new("sh")
        .args(["-c", "command -v xdg-open && xdg-open https://example.com"])
        .env("PATH", path)
        .output()
        .unwrap();
    fs::remove_dir_all(&runtime).unwrap();
    assert!(!out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        runtime.join("quay/no-browser/xdg-open").to_string_lossy()
    );
}

fn run_with_grandchild(
    pid_file: &std::path::Path,
    timeout: Duration,
) -> (Option<String>, Option<String>) {
    let out = run(
        Command::new("sh")
            .args(["-c", "sleep 60 & echo $! > \"$1\"; wait", "sh"])
            .arg(pid_file),
        None,
        timeout,
    );
    (out, fs::read_to_string(pid_file).ok())
}

fn gone_soon(pid: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        // A killed orphan can linger as a zombie until init reaps it.
        let running = fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
            .is_ok_and(|stat| !stat.rsplit(')').next().unwrap_or("").starts_with(" Z"));
        if !running {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

// One test for both paths: `kill_running` would kill a parallel test's commands too.
#[test]
fn run_kills_the_whole_process_group_on_timeout_and_on_quit() {
    let dir = std::env::temp_dir().join(format!("quay-run-group-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();

    let stat = run(
        Command::new("sh").args(["-c", r#"read -r stat < /proc/$$/stat; echo "$stat""#]),
        None,
        Duration::from_secs(5),
    )
    .unwrap();
    let (pid, rest) = stat.split_once(" (").unwrap();
    let ids: Vec<_> = rest
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .collect();
    // state, ppid, process group, session: a session of its own, so no terminal to stop on.
    assert_eq!((ids[2], ids[3]), (pid, pid));

    let (out, pid) = run_with_grandchild(&dir.join("timeout"), Duration::from_secs(2));
    assert_eq!(out, None);
    assert!(gone_soon(&pid.unwrap()));

    let pid_file = dir.join("quit");
    let quitting = thread::spawn({
        let pid_file = pid_file.clone();
        move || run_with_grandchild(&pid_file, Duration::from_secs(60))
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !fs::read_to_string(&pid_file).is_ok_and(|p| p.ends_with('\n')) {
        assert!(Instant::now() < deadline, "the command never started");
        thread::sleep(Duration::from_millis(20));
    }
    kill_running();
    let (_, pid) = quitting.join().unwrap();
    assert!(gone_soon(&pid.unwrap()));

    fs::remove_dir_all(&dir).unwrap();
}

/// Live read of this machine's accounts; prints percentages only, never credentials.
#[test]
#[ignore]
fn live_fetch() {
    for (name, limits) in PROVIDERS
        .into_iter()
        .zip(fetch(&Host::Local, false).readings)
    {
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
