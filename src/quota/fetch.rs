use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use std::{env, fs, thread};

use serde_json::Value;

use super::{Limit, Reading, Readings, plan_name};

/// Rollouts scanned for a `token_count` event before giving up on Codex.
pub(super) const CODEX_SCAN: usize = 20;
/// First `agy` to run print-mode `/usage` as a command; older ones prompt the model, costing quota.
pub(super) const AGY_MIN: (u64, u64, u64) = (1, 1, 11);
/// Latched once `agy -p /usage` gets a model turn, which spent quota, so it is never retried.
pub(super) static AGY_BILLED: AtomicBool = AtomicBool::new(false);

/// Blocking; every source is local or bounded by a timeout.
pub(super) fn fetch() -> Readings {
    let nonempty = |r: Option<Reading>| r.filter(|r| !r.limits.is_empty());
    // In parallel, so a slow agy delays the first paint by its own time, not the sum.
    thread::scope(|s| {
        let [claude, codex, agy] = [claude, codex, antigravity].map(|f| s.spawn(f));
        [claude, codex, agy].map(|h| nonempty(h.join().ok().flatten()))
    })
}

pub(super) fn home() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

pub(super) fn config_dir(var: &str, default: &str) -> Option<PathBuf> {
    env::var_os(var)
        .map(PathBuf::from)
        .or_else(|| Some(home()?.join(default)))
}

/// Runs `command` with `input` on stdin, returning stdout unless it outlives `timeout`.
pub(super) fn run(command: &mut Command, input: Option<&str>, timeout: Duration) -> Option<String> {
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

pub(super) fn claude() -> Option<Reading> {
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
            // -q first: skip ~/.curlrc, which could turn on tracing and log the auth header.
            .args(["-q", "-s", "--fail", "--max-time", "10", "--config", "-"])
            .args(["-H", "anthropic-beta: oauth-2025-04-20"])
            .arg("https://api.anthropic.com/api/oauth/usage"),
        Some(&format!("header = \"Authorization: Bearer {token}\"\n")),
        Duration::from_secs(15),
    )?;
    let plan = credentials
        .pointer("/claudeAiOauth/subscriptionType")
        .and_then(Value::as_str)
        .and_then(plan_name);
    Some(Reading::new(
        claude_limits(&serde_json::from_str(&body).ok()?),
        plan,
    ))
}

pub(super) fn claude_limits(usage: &Value) -> Vec<Limit> {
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
pub(super) fn codex() -> Option<Reading> {
    let sessions = config_dir("CODEX_HOME", ".codex")?.join("sessions");
    newest_rollouts(&sessions)
        .into_iter()
        .take(CODEX_SCAN)
        .find_map(|path| {
            let log = fs::read_to_string(path).ok()?;
            log.lines()
                .rev()
                .filter(|line| line.contains("\"token_count\""))
                .find_map(|line| {
                    let event: Value = serde_json::from_str(line).ok()?;
                    let plan = event
                        .pointer("/payload/rate_limits/plan_type")
                        .and_then(Value::as_str)
                        .and_then(plan_name);
                    let mut reading = Reading::new(codex_limits(&event)?, plan);
                    // The log can be days old; its age is how stale this reading is.
                    if let Some(t) = event
                        .get("timestamp")
                        .and_then(Value::as_str)
                        .and_then(rfc3339)
                    {
                        reading.read_at = t;
                    }
                    Some(reading)
                })
        })
}

/// `sessions/YYYY/MM/DD/rollout-*.jsonl`, last written first: names sort by session start, and a
/// long session started earlier can still be the one writing.
pub(super) fn newest_rollouts(sessions: &Path) -> Vec<PathBuf> {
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

pub(super) fn codex_limits(event: &Value) -> Option<Vec<Limit>> {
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

pub(super) fn should_poll_local_agy(home: Option<&Path>) -> bool {
    // Skip when the SSH file token exists so a keyring refresh cannot remove it.
    home.is_some_and(|h| {
        !h.join(".gemini/antigravity-cli/antigravity-oauth-token")
            .exists()
    })
}

pub(super) fn antigravity() -> Option<Reading> {
    if AGY_BILLED.load(Ordering::Relaxed) || !should_poll_local_agy(home().as_deref()) {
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
    let limits = replies.iter().find_map(antigravity_limits)?;
    Some(Reading::new(limits, None))
}

pub(super) fn agy_version(output: &str) -> Option<(u64, u64, u64)> {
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
pub(super) fn ran_model_turn(reply: &Value) -> bool {
    reply
        .get("num_turns")
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 0)
        || reply
            .get("conversation_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
}

pub(super) fn antigravity_limits(reply: &Value) -> Option<Vec<Limit>> {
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
pub(super) fn rfc3339(text: &str) -> Option<u64> {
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
