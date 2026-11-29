//! Account quotas (5-hour and weekly use) for the agents' accounts, summarised in the status bar.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, thread};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde_json::Value;

use crate::agent::Agent;

const REFRESH: Duration = Duration::from_secs(5 * 60);
/// Three missed refreshes: the last good reading is no longer current.
const STALE_SECS: u64 = 15 * 60;
const PROVIDERS: [&str; 3] = ["Claude", "Codex", "Antigravity"];
const AGENTS: [Agent; 3] = [Agent::ClaudeCode, Agent::Codex, Agent::Antigravity];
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

#[derive(Clone)]
struct Reading {
    limits: Vec<Limit>,
    plan: Option<String>,
    /// Unix seconds.
    read_at: u64,
}

impl Reading {
    fn new(limits: Vec<Limit>, plan: Option<String>) -> Self {
        Self {
            limits,
            plan,
            read_at: now(),
        }
    }

    fn peak(&self, at: u64) -> f64 {
        self.limits
            .iter()
            .map(|l| l.used_at(at))
            .fold(0.0, f64::max)
    }

    fn stale(&self, at: u64) -> bool {
        at.saturating_sub(self.read_at) >= STALE_SECS
    }
}

type Readings = [Option<Reading>; 3];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Level {
    Normal,
    High,
    Critical,
}

impl Level {
    /// From the value as displayed, so 89.6 shows "90%" and is critical.
    fn of(pct: f64) -> Self {
        match pct.round() {
            p if p >= 90.0 => Self::Critical,
            p if p >= 75.0 => Self::High,
            _ => Self::Normal,
        }
    }

    fn color(self, cx: &App) -> Hsla {
        match self {
            Self::Normal => cx.theme().primary,
            Self::High => cx.theme().warning,
            Self::Critical => cx.theme().danger,
        }
    }
}

pub struct QuotaSummary {
    loaded: bool,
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
                    this.loaded = true;
                    cx.notify();
                });
                if applied.is_err() {
                    break;
                }
                cx.background_executor().timer(REFRESH).await;
            }
        });
        Self {
            loaded: false,
            readings: Default::default(),
            _refresh: refresh,
        }
    }
}

fn tile(agent: Agent, dim: bool, cx: &App) -> Div {
    h_flex()
        .size_4()
        .flex_shrink_0()
        .justify_center()
        .rounded_sm()
        .bg(cx.theme().list_hover)
        .when(dim, |t| t.opacity(0.5))
        .child(
            Icon::empty()
                .path(agent.icon_path())
                .size_3()
                .text_color(agent.tint(cx)),
        )
}

fn meter(id: impl Into<ElementId>, pct: f64, color: Hsla) -> Progress {
    Progress::new(id).xsmall().value(pct as f32).color(color)
}

fn ago(secs: u64) -> String {
    if secs < 60 {
        "just now".into()
    } else {
        format!("{} ago", until(secs))
    }
}

impl Render for QuotaSummary {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let subtle = cx.theme().muted_foreground;
        let text = |t: &'static str| h_flex().h_5().px_2().text_xs().text_color(subtle).child(t);
        if !self.loaded {
            return text("Reading quotas…").into_any_element();
        }
        let readings = self.readings.clone();
        let at = now();
        let mono = cx.theme().mono_font_family.clone();
        let segments = AGENTS
            .into_iter()
            .zip(&readings)
            .enumerate()
            .filter_map(|(i, (agent, reading))| Some((i, agent, reading.as_ref()?)))
            .map(|(i, agent, reading)| {
                // Rounded once so the colour and the label always agree.
                let pct = reading.peak(at).round();
                let level = Level::of(pct);
                let stale = reading.stale(at);
                let tone = if stale { subtle } else { level.color(cx) };
                h_flex()
                    .gap_1p5()
                    .child(tile(agent, stale, cx))
                    .child(
                        div()
                            .w(px(24.))
                            .child(meter(("quota-chip-meter", i), pct, tone)),
                    )
                    .when(!stale && level == Level::Critical, |s| {
                        s.child(Icon::new(IconName::TriangleAlert).size_3().text_color(tone))
                    })
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_xs()
                            .text_color(if stale || level == Level::Normal {
                                subtle
                            } else {
                                tone
                            })
                            .child(format!("{pct:.0}%")),
                    )
            })
            .collect::<Vec<_>>();
        let chip = if segments.is_empty() {
            h_flex().child(
                div()
                    .text_xs()
                    .text_color(subtle)
                    .child("Quota unavailable"),
            )
        } else {
            h_flex().gap_3().children(segments)
        };
        Popover::new("quota-card")
            .anchor(Anchor::BottomCenter)
            .appearance(false)
            .trigger(
                Button::new("quota-chip")
                    .ghost()
                    .h(px(20.))
                    .px_2()
                    .rounded_sm()
                    .child(chip),
            )
            .content(move |_, _, cx| card(&readings, cx))
            .into_any_element()
    }
}

fn card(readings: &Readings, cx: &App) -> Div {
    let theme = cx.theme();
    let at = now();
    let subtle = theme.muted_foreground;
    let mono = theme.mono_font_family.clone();
    let newest = readings.iter().flatten().map(|r| r.read_at).max();
    let blocks = AGENTS
        .into_iter()
        .zip(PROVIDERS)
        .zip(readings)
        .enumerate()
        .map(|(i, ((agent, name), reading))| {
            let stale = reading.as_ref().is_some_and(|r| r.stale(at));
            let status = match reading {
                None => Some(div().text_xs().text_color(subtle).child("Unavailable")),
                Some(r) if stale => Some(
                    div()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(format!("As of {}", ago(at - r.read_at))),
                ),
                Some(_) => None,
            };
            let rows = reading
                .iter()
                .flat_map(|r| &r.limits)
                .enumerate()
                .map(|(j, l)| {
                    let pct = l.used_at(at).round();
                    let level = Level::of(pct);
                    let tone = level.color(cx);
                    let reset = l
                        .resets_at
                        .filter(|&t| t > at)
                        .map_or("—".to_string(), |t| format!("in {}", until(t - at)));
                    h_flex()
                        .h(px(18.))
                        .gap_2()
                        .child(
                            div()
                                .w(px(112.))
                                .truncate()
                                .text_xs()
                                .text_color(subtle)
                                .child(l.label.clone()),
                        )
                        .child(div().flex_1().child(meter(
                            ("quota-row-meter", i * 64 + j),
                            pct,
                            tone,
                        )))
                        .child(
                            div()
                                .w(px(36.))
                                .text_right()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(if level == Level::Normal {
                                    theme.foreground
                                } else {
                                    tone
                                })
                                .child(format!("{pct:.0}%")),
                        )
                        .child(
                            div()
                                .w(px(68.))
                                .text_right()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(subtle)
                                .child(reset),
                        )
                });
            v_flex()
                .gap_1p5()
                .child(div().h_px().bg(theme.border))
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(tile(agent, reading.is_none(), cx))
                        .child(
                            div()
                                .text_size(rems(0.8125))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if reading.is_some() {
                                    theme.foreground
                                } else {
                                    subtle
                                })
                                .child(name),
                        )
                        .children(
                            reading
                                .iter()
                                .filter_map(|r| r.plan.clone())
                                .map(|plan| div().text_xs().text_color(subtle).child(plan)),
                        )
                        .child(div().flex_1())
                        .children(status),
                )
                .children(rows)
        });
    v_flex()
        .w(px(340.))
        .p_3()
        .gap_2p5()
        .rounded(px(6.))
        .bg(theme.popover)
        .border_1()
        .border_color(theme.input)
        .shadow_lg()
        .child(
            h_flex()
                .justify_between()
                .child(
                    div()
                        .text_size(rems(0.8125))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child("Quota"),
                )
                .children(newest.map(|t| {
                    div()
                        .text_xs()
                        .text_color(subtle)
                        .child(format!("Updated {}", ago(at.saturating_sub(t))))
                })),
        )
        .children(blocks)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// "max" to "Max"; anything that isn't a plain word is dropped rather than shown.
fn plan_name(raw: &str) -> Option<String> {
    let mut chars = raw.chars();
    let first = chars.next()?;
    (raw.len() <= 16 && raw.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| first.to_uppercase().chain(chars).collect())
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
    let nonempty = |r: Option<Reading>| r.filter(|r| !r.limits.is_empty());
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

fn claude() -> Option<Reading> {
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
fn codex() -> Option<Reading> {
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

fn antigravity() -> Option<Reading> {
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
    let limits = replies.iter().find_map(antigravity_limits)?;
    Some(Reading::new(limits, None))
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
        AGY_MIN, Level, Limit, PROVIDERS, Reading, STALE_SECS, agy_version, antigravity_limits,
        claude_limits, codex_limits, fetch, plan_name, ran_model_turn, rfc3339, until,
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
}
