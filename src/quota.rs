//! Account quotas (5-hour and weekly use) for the agents' accounts, summarised in the status bar.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, thread};

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::Value;

const REFRESH: Duration = Duration::from_secs(5 * 60);
const PROVIDERS: [&str; 3] = ["Claude", "Codex", "Antigravity"];
/// Rollouts scanned for a `token_count` event before giving up on Codex.
const CODEX_SCAN: usize = 20;
/// First `agy` to run print-mode `/usage` as a command; older ones prompt the model, costing quota.
const AGY_MIN: (u64, u64, u64) = (1, 1, 11);
/// Latched once `agy -p /usage` gets a model turn, which spent quota, so it is never retried.
static AGY_BILLED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, PartialEq)]
struct Limit {
    label: String,
    used: f64,
    /// Unix seconds.
    resets_at: Option<u64>,
}

impl Limit {
    /// A window whose reset has passed starts over, so an old reading doesn't overstate use.
    fn used_at(&self, now: u64) -> f64 {
        if self.resets_at.is_some_and(|at| at <= now) {
            0.0
        } else {
            self.used
        }
    }
}

type Readings = [Option<Vec<Limit>>; 3];

pub struct QuotaSummary {
    readings: Readings,
    _refresh: Task<()>,
}

impl QuotaSummary {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let refresh = cx.spawn(async |this, cx| {
            loop {
                let fresh = cx.background_executor().spawn(async { fetch() }).await;
                let applied = this.update(cx, |this, cx| {
                    // A failed read keeps the last good one: a 429 or a slow agy shouldn't blank it.
                    for (old, new) in this.readings.iter_mut().zip(fresh) {
                        if new.is_some() {
                            *old = new;
                        }
                    }
                    cx.notify();
                });
                if applied.is_err() {
                    break;
                }
                cx.background_executor().timer(REFRESH).await;
            }
        });
        Self {
            readings: Default::default(),
            _refresh: refresh,
        }
    }
}

impl Render for QuotaSummary {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let at = now();
        let shown: Vec<_> = PROVIDERS
            .into_iter()
            .zip(&self.readings)
            .filter_map(|(name, limits)| Some((name, limits.clone()?)))
            .collect();
        let summary = shown
            .iter()
            .map(|(name, limits)| {
                let peak = limits.iter().map(|l| l.used_at(at)).fold(0.0, f64::max);
                format!("{name} {peak:.0}%")
            })
            .collect::<Vec<_>>()
            .join(" · ");
        h_flex()
            .id("quota-summary")
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(summary)
            .when(!shown.is_empty(), |chip| {
                chip.tooltip(move |window, cx| {
                    let shown = shown.clone();
                    Tooltip::element(move |_, _| {
                        let now = now();
                        v_flex().children(shown.iter().flat_map(|(name, limits)| {
                            limits.iter().map(move |l| {
                                let reset = l
                                    .resets_at
                                    .filter(|&at| at > now)
                                    .map(|at| format!(" · resets in {}", until(at - now)))
                                    .unwrap_or_default();
                                format!("{name} {}: {:.0}%{reset}", l.label, l.used_at(now))
                            })
                        }))
                    })
                    .build(window, cx)
                })
            })
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn until(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60);
    match (d, h) {
        (0, 0) => format!("{}m", m.max(1)),
        (0, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

/// Blocking; every source is local or bounded by a timeout.
fn fetch() -> Readings {
    let nonempty = |l: Option<Vec<Limit>>| l.filter(|l| !l.is_empty());
    // In parallel, so a slow agy delays the first paint by its own time, not the sum.
    thread::scope(|s| {
        let [claude, codex, agy] = [claude, codex, antigravity].map(|f| s.spawn(f));
        [claude, codex, agy].map(|h| nonempty(h.join().ok().flatten()))
    })
}

fn home() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

fn config_dir(var: &str, default: &str) -> Option<PathBuf> {
    env::var_os(var)
        .map(PathBuf::from)
        .or_else(|| Some(home()?.join(default)))
}

/// Runs `command` with `input` on stdin, returning stdout unless it outlives `timeout`.
fn run(command: &mut Command, input: Option<&str>, timeout: Duration) -> Option<String> {
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        // Dropped right after, so the child sees EOF.
        let _ = pipe.write_all(input.as_bytes());
    }
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(timeout) {
        Ok(out) => {
            thread::spawn(move || child.wait());
            Some(out)
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            None
        }
    }
}

fn claude() -> Option<Vec<Limit>> {
    let path = config_dir("CLAUDE_CONFIG_DIR", ".claude")?.join(".credentials.json");
    let credentials: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let token = credentials
        .pointer("/claudeAiOauth/accessToken")?
        .as_str()?;
    // The token goes in through curl's config on stdin, never argv; reject anything that could
    // break out of the quoted value.
    if token.is_empty() || token.contains(['"', '\\', '\n', '\r']) {
        return None;
    }
    let body = run(
        Command::new("curl")
            .args(["-s", "--fail", "--max-time", "10", "--config", "-"])
            .args(["-H", "anthropic-beta: oauth-2025-04-20"])
            .arg("https://api.anthropic.com/api/oauth/usage"),
        Some(&format!("header = \"Authorization: Bearer {token}\"\n")),
        Duration::from_secs(15),
    )?;
    Some(claude_limits(&serde_json::from_str(&body).ok()?))
}

fn claude_limits(usage: &Value) -> Vec<Limit> {
    [("five_hour", "5h"), ("seven_day", "Weekly")]
        .into_iter()
        .filter_map(|(key, label)| {
            let window = usage.get(key)?;
            Some(Limit {
                label: label.into(),
                used: window.get("utilization")?.as_f64()?.clamp(0.0, 100.0),
                resets_at: window
                    .get("resets_at")
                    .and_then(Value::as_str)
                    .and_then(rfc3339),
            })
        })
        .collect()
}

/// Codex writes its rate limits into every `token_count` event of its session logs.
fn codex() -> Option<Vec<Limit>> {
    let sessions = config_dir("CODEX_HOME", ".codex")?.join("sessions");
    newest_rollouts(&sessions)
        .into_iter()
        .take(CODEX_SCAN)
        .find_map(|path| {
            let log = fs::read_to_string(path).ok()?;
            log.lines()
                .rev()
                .filter(|line| line.contains("\"token_count\""))
                .find_map(|line| codex_limits(&serde_json::from_str(line).ok()?))
        })
}

/// `sessions/YYYY/MM/DD/rollout-*.jsonl`, last written first: names sort by session start, and a
/// long session started earlier can still be the one writing.
fn newest_rollouts(sessions: &Path) -> Vec<PathBuf> {
    let children = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| Some(e.ok()?.path()))
            .collect()
    };
    let mut rollouts: Vec<_> = children(sessions)
        .iter()
        .flat_map(|year| children(year))
        .flat_map(|month| children(&month))
        .flat_map(|day| children(&day))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
        })
        .filter_map(|p| Some((fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    rollouts.sort_unstable_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    rollouts.into_iter().map(|(_, p)| p).collect()
}

fn codex_limits(event: &Value) -> Option<Vec<Limit>> {
    let limits = event.pointer("/payload/rate_limits")?;
    // Other ids are per-model pools; the account's own limits carry "codex" or none.
    if limits
        .get("limit_id")
        .and_then(Value::as_str)
        .is_some_and(|id| id != "codex")
    {
        return None;
    }
    let windows: Vec<_> = ["primary", "secondary"]
        .into_iter()
        .filter_map(|slot| {
            let window = limits.get(slot)?;
            let minutes = window.get("window_minutes").and_then(Value::as_u64);
            Some(Limit {
                label: match minutes {
                    Some(300) => "5h".into(),
                    Some(10_080) => "Weekly".into(),
                    Some(m) if m % 1440 == 0 => format!("{}d", m / 1440),
                    Some(m) if m % 60 == 0 => format!("{}h", m / 60),
                    Some(m) => format!("{m}m"),
                    None => slot.into(),
                },
                used: window.get("used_percent")?.as_f64()?.clamp(0.0, 100.0),
                resets_at: window.get("resets_at").and_then(Value::as_u64),
            })
        })
        .collect();
    (!windows.is_empty()).then_some(windows)
}

fn antigravity() -> Option<Vec<Limit>> {
    if AGY_BILLED.load(Ordering::Relaxed) {
        return None;
    }
    let agy = || {
        let mut command = Command::new("agy");
        // A quota read must not start agy's background updater.
        command.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
        command
    };
    // Rechecked every read: agy can update while Quay runs, and an old one bills `/usage`.
    let version = run(agy().arg("--version"), None, Duration::from_secs(5))?;
    if agy_version(&version).is_none_or(|v| v < AGY_MIN) {
        return None;
    }
    let out = run(
        // Never add --disable-slash-commands: it turns `/usage` into a billed prompt.
        agy().args([
            "-p",
            "/usage",
            "--output-format",
            "json",
            "--print-timeout",
            "20s",
        ]),
        None,
        Duration::from_secs(30),
    )?;
    let replies: Vec<Value> = out
        .lines()
        .filter(|line| line.trim_start().starts_with('{'))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    if replies.iter().any(ran_model_turn) {
        AGY_BILLED.store(true, Ordering::Relaxed);
        return None;
    }
    replies.iter().find_map(antigravity_limits)
}

fn agy_version(output: &str) -> Option<(u64, u64, u64)> {
    let token = output
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .find(|t| t.matches('.').count() == 2)?;
    let mut parts = token.split('.').map(str::parse);
    Some((
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    ))
}

/// A prompt reply has turns and a conversation; a command reply has neither.
fn ran_model_turn(reply: &Value) -> bool {
    reply
        .get("num_turns")
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 0)
        || reply
            .get("conversation_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
}

fn antigravity_limits(reply: &Value) -> Option<Vec<Limit>> {
    if reply.get("status")?.as_str()? != "SUCCESS"
        || reply.pointer("/command/name")?.as_str()? != "usage"
    {
        return None;
    }
    let mut limits = Vec::new();
    for group in reply.pointer("/command/data/groups")?.as_array()? {
        let Some(name) = group.get("name").and_then(Value::as_str) else {
            continue;
        };
        // "Gemini Models" reads "Gemini", "Claude and GPT models" "Claude/GPT".
        let pool = name
            .trim()
            .strip_suffix(" Models")
            .or_else(|| name.trim().strip_suffix(" models"))
            .unwrap_or(name.trim())
            .replace(" and ", "/");
        let buckets = group.get("buckets").and_then(Value::as_array);
        let start = limits.len();
        for bucket in buckets.into_iter().flatten() {
            // A disabled bucket is unmetered on this tier; 0% would claim false headroom.
            if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let Some(remaining) = bucket.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            let window = match bucket.get("window").and_then(Value::as_str) {
                Some("5h") => "5h",
                Some("weekly") => "Weekly",
                Some(other) => other,
                None => continue,
            };
            limits.push(Limit {
                label: format!("{pool} {window}"),
                used: ((1.0 - remaining) * 100.0).clamp(0.0, 100.0),
                resets_at: bucket
                    .get("reset_time")
                    .and_then(Value::as_str)
                    .and_then(rfc3339),
            });
        }
        // agy lists Weekly first; the other providers show the 5-hour window first.
        limits[start..].sort_by_key(|l| !l.label.ends_with(" 5h"));
    }
    Some(limits)
}

/// `YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)` to Unix seconds; the epoch itself means "no reset".
fn rfc3339(text: &str) -> Option<u64> {
    let num = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, s) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let zone = text
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone {
        "Z" | "z" => 0,
        _ => {
            let sign = match zone.get(..1)? {
                "+" => 1,
                "-" => -1,
                _ => return None,
            };
            let (oh, om) = (
                zone.get(1..3)?.parse::<i64>().ok()?,
                zone.get(4..6)?.parse::<i64>().ok()?,
            );
            sign * (oh * 3600 + om * 60)
        }
    };
    // Days from civil date (Howard Hinnant's algorithm).
    let (y, m) = if mo <= 2 {
        (y - 1, mo + 9)
    } else {
        (y, mo - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * m + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + s - offset;
    u64::try_from(secs).ok().filter(|&secs| secs > 0)
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui_kit's glob brings its own `test` macro, which shadows `#[test]`.
    use super::{
        AGY_MIN, Limit, PROVIDERS, agy_version, antigravity_limits, claude_limits, codex_limits,
        fetch, ran_model_turn, rfc3339, until,
    };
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
    fn until_formats_the_largest_units() {
        assert_eq!(until(30), "1m");
        assert_eq!(until(2 * 3600 + 15 * 60), "2h 15m");
        assert_eq!(until(4 * 86_400 + 2 * 3600 + 59), "4d 2h");
    }

    /// Live read of this machine's accounts; prints percentages only, never credentials.
    #[test]
    #[ignore]
    fn live_fetch() {
        for (name, limits) in PROVIDERS.into_iter().zip(fetch()) {
            match limits {
                Some(limits) => {
                    for l in limits {
                        println!("{name} {}: {:.1}% reset {:?}", l.label, l.used, l.resets_at);
                    }
                }
                None => println!("{name}: unavailable"),
            }
        }
    }
}
