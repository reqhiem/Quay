use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;
use std::{env, fs, iter, thread};

use rustix::fs::{StatVfsMountFlags, statvfs};
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;

use super::{Limit, Reading, Readings, plan_name};
use crate::project::Host;
use crate::worktree;

/// Rollouts scanned for a `token_count` event before giving up on Codex.
pub(super) const CODEX_SCAN: usize = 20;
/// First `agy` to run print-mode `/usage` as a command; older ones prompt the model, costing quota.
pub(super) const AGY_MIN: (u64, u64, u64) = (1, 1, 11);

#[derive(Clone, Default)]
pub(super) struct FetchOutcome {
    pub readings: Readings,
    pub agy_billed: bool,
}

/// Blocking; every source is bounded by a timeout.
pub(super) fn fetch(host: &Host, agy_billed: bool) -> FetchOutcome {
    let nonempty = |r: Option<Reading>| r.filter(|r| !r.limits.is_empty());
    // In parallel, so a slow agy delays the first paint by its own time, not the sum.
    thread::scope(|s| {
        let claude = s.spawn(|| claude(host));
        let codex = s.spawn(|| codex(host));
        let agy = s.spawn(|| antigravity(host, agy_billed));
        let (agy_reading, billed) = agy.join().ok().unwrap_or((None, false));
        FetchOutcome {
            readings: [
                nonempty(claude.join().ok().flatten()),
                nonempty(codex.join().ok().flatten()),
                nonempty(agy_reading),
            ],
            agy_billed: billed,
        }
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

/// Process groups of commands still running, killed when Quay quits. A group leaves before its
/// leader is reaped, so a recycled pid is never signalled.
static RUNNING: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn running() -> MutexGuard<'static, Vec<u32>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn kill_group(pid: u32) {
    if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

/// Kills every command still running, with whatever it started.
pub(crate) fn kill_running() {
    for pid in running().drain(..) {
        kill_group(pid);
    }
}

/// Runs `command` with `input` on stdin, returning stdout unless it outlives `timeout`.
pub(crate) fn run(command: &mut Command, input: Option<&str>, timeout: Duration) -> Option<String> {
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    // A session of its own, so its process group (agy's MCP servers and browser opener too)
    // dies with it, and an interactive login shell finds no terminal to stop itself on.
    // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
    unsafe {
        command.pre_exec(|| rustix::process::setsid().map(drop).map_err(io::Error::from));
    }
    let mut child = command
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let pid = child.id();
    running().push(pid);
    let forget = || running().retain(|&p| p != pid);
    if let (Some(input), Some(mut pipe)) = (input, child.stdin.take()) {
        // Dropped right after, so the child sees EOF.
        let _ = pipe.write_all(input.as_bytes());
    }
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(timeout) {
        Ok(out) => {
            forget();
            thread::spawn(move || child.wait());
            Some(out)
        }
        Err(_) => {
            kill_group(pid);
            forget();
            let _ = child.wait();
            None
        }
    }
}

pub(super) fn claude(host: &Host) -> Option<Reading> {
    match host {
        Host::Local => claude_local(),
        Host::Ssh(dest) => claude_ssh(dest),
    }
}

fn claude_local() -> Option<Reading> {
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

fn claude_ssh(dest: &str) -> Option<Reading> {
    let out = run(
        &mut worktree::ssh(dest, &claude_ssh_command()),
        None,
        Duration::from_secs(25),
    )?;
    parse_claude_ssh(&out)
}

pub(super) fn claude_ssh_command() -> String {
    let py = r#"import json, subprocess, sys
d = json.load(open(sys.argv[1])).get("claudeAiOauth") or {}
t = d.get("accessToken") or ""
if not t or any(c in t for c in '"\\\n\r'):
    sys.exit(1)
r = subprocess.run(
    ["curl", "-q", "-s", "--fail", "--max-time", "10", "--config", "-",
     "-H", "anthropic-beta: oauth-2025-04-20",
     "https://api.anthropic.com/api/oauth/usage"],
    input=f'header = "Authorization: Bearer {t}"\n',
    text=True,
    capture_output=True,
)
if r.returncode != 0:
    sys.exit(1)
print(json.dumps({"plan": d.get("subscriptionType"), "usage": json.loads(r.stdout)}))"#;

    let node = r#"const fs = require("fs"), cp = require("child_process");
const d = JSON.parse(fs.readFileSync(process.argv[1], "utf8")).claudeAiOauth || {};
const t = d.accessToken || "";
if (!t || /["\\\n\r]/.test(t)) process.exit(1);
const u = cp.execFileSync(
    "curl",
    ["-q", "-s", "--fail", "--max-time", "10", "--config", "-",
     "-H", "anthropic-beta: oauth-2025-04-20",
     "https://api.anthropic.com/api/oauth/usage"],
    { input: `header = "Authorization: Bearer ${t}"\n`, encoding: "utf8" },
);
console.log(JSON.stringify({ plan: d.subscriptionType ?? null, usage: JSON.parse(u) }));"#;

    let script = format!(
        "cred=\"${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/.credentials.json\"; \
         [ -r \"$cred\" ] || exit 1; \
         if command -v python3 >/dev/null 2>&1; then python3 -c {} \"$cred\"; \
         elif command -v node >/dev/null 2>&1; then node -e {} \"$cred\"; \
         else exit 1; fi",
        worktree::quote(py),
        worktree::quote(node),
    );
    format!("sh -c {}", worktree::quote(&script))
}

pub(super) fn parse_claude_ssh(out: &str) -> Option<Reading> {
    let payload: Value = serde_json::from_str(out.trim()).ok()?;
    let plan = payload
        .get("plan")
        .and_then(Value::as_str)
        .and_then(plan_name);
    let usage = payload.get("usage")?;
    Some(Reading::new(claude_limits(usage), plan))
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
pub(super) fn codex(host: &Host) -> Option<Reading> {
    match host {
        Host::Local => codex_local(),
        Host::Ssh(dest) => codex_ssh(dest),
    }
}

fn codex_local() -> Option<Reading> {
    let sessions = config_dir("CODEX_HOME", ".codex")?.join("sessions");
    newest_rollouts(&sessions)
        .into_iter()
        .take(CODEX_SCAN)
        .find_map(|path| {
            let log = fs::read_to_string(path).ok()?;
            log.lines()
                .rev()
                .filter(|line| line.contains("\"token_count\""))
                .find_map(codex_reading_from_line)
        })
}

fn codex_ssh(dest: &str) -> Option<Reading> {
    let out = run(
        &mut worktree::ssh(dest, &codex_ssh_command()),
        None,
        Duration::from_secs(20),
    )?;
    out.lines().rev().find_map(codex_reading_from_line)
}

pub(super) fn codex_ssh_command() -> String {
    let py = r#"import json, os, sys
sessions = sys.argv[1]
files = []
for root, _, names in os.walk(sessions):
    for name in names:
        if name.startswith("rollout-") and name.endswith(".jsonl"):
            p = os.path.join(root, name)
            try:
                files.append((os.stat(p).st_mtime, p))
            except OSError:
                pass
files.sort(reverse=True)
for _, p in files[:20]:
    try:
        lines = open(p, encoding="utf-8", errors="replace").read().splitlines()
    except OSError:
        continue
    for line in reversed(lines):
        if '"token_count"' not in line:
            continue
        try:
            ev = json.loads(line)
        except Exception:
            continue
        rl = (ev.get("payload") or {}).get("rate_limits")
        if isinstance(rl, dict) and rl.get("limit_id") in (None, "codex") and ("primary" in rl or "secondary" in rl):
            print(line)
            sys.exit(0)"#;

    let script = format!(
        "sessions=\"${{CODEX_HOME:-$HOME/.codex}}/sessions\"; \
         [ -d \"$sessions\" ] || exit 1; \
         if command -v python3 >/dev/null 2>&1; then python3 -c {} \"$sessions\"; \
         else \
           ls -1t \"$sessions\"/*/*/*/rollout-*.jsonl 2>/dev/null | head -n {CODEX_SCAN} | while IFS= read -r f; do \
             line=$(grep -F '\"token_count\"' \"$f\" 2>/dev/null | grep -F '\"used_percent\"' | tail -n 1); \
             if [ -n \"$line\" ]; then printf '%s\\n' \"$line\"; exit 0; fi; \
           done; \
         fi",
        worktree::quote(py),
    );
    format!("sh -c {}", worktree::quote(&script))
}

pub(super) fn codex_reading_from_line(line: &str) -> Option<Reading> {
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

pub(super) fn antigravity(host: &Host, billed: bool) -> (Option<Reading>, bool) {
    if billed {
        return (None, true);
    }
    match host {
        Host::Local => {
            if !should_poll_local_agy(home().as_deref()) {
                return (None, false);
            }
            // Never a shared /tmp dir: whoever owns it could put their own `xdg-open` on agy's PATH.
            let Some(path) = env::var_os("XDG_RUNTIME_DIR")
                .filter(|dir| !dir.is_empty())
                .and_then(|dir| no_browser_path(Path::new(&dir)))
            else {
                return (None, false);
            };
            antigravity_with(|args, timeout| {
                let mut command = Command::new("agy");
                // A quota read must not start agy's background updater.
                command.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
                command.env("PATH", &path);
                command.args(args);
                run(&mut command, None, timeout)
            })
        }
        Host::Ssh(dest) => antigravity_with(|args, timeout| {
            let cmd = format!(
                "AGY_CLI_DISABLE_AUTO_UPDATE=true agy {}",
                args.iter()
                    .map(|a| worktree::quote(a))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            let mut ssh = Command::new("ssh");
            // -x: a forwarded display would let the remote agy's login open a local browser.
            ssh.args(worktree::SSH_OPTIONS)
                .args(["-x", "--", dest, &login_shell_command(&cmd)]);
            run(&mut ssh, None, timeout)
        }),
    }
}

/// `PATH` with a private dir first whose `xdg-open` fails. agy runs `xdg-open` for a browser
/// login whenever it can't refresh its token, ignoring `BROWSER`, and has no option against it.
pub(super) fn no_browser_path(runtime: &Path) -> Option<OsString> {
    let dir = runtime.join("quay/no-browser");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .ok()?;
    let opener = dir.join("xdg-open");
    let shim = "#!/bin/sh\nexit 1\n";
    if fs::read_to_string(&opener).ok().as_deref() != Some(shim) {
        fs::write(&opener, shim).ok()?;
    }
    fs::set_permissions(&opener, fs::Permissions::from_mode(0o700)).ok()?;
    // On a noexec mount, agy's PATH lookup would skip it for the real one. Not tested by
    // running it: that fails with ETXTBSY while another thread's fork still holds the write fd.
    if statvfs(&dir)
        .ok()?
        .f_flag
        .contains(StatVfsMountFlags::NOEXEC)
    {
        return None;
    }
    env::join_paths(iter::once(dir).chain(env::split_paths(&env::var_os("PATH")?))).ok()
}

pub(super) fn login_shell_command(cmd: &str) -> String {
    format!(
        "sh -c {}",
        worktree::quote(&format!(
            "exec \"${{SHELL:-sh}}\" -lic {}",
            worktree::quote(cmd)
        ))
    )
}

fn antigravity_with(
    run_cmd: impl Fn(&[&str], Duration) -> Option<String>,
) -> (Option<Reading>, bool) {
    // Rechecked every read: agy can update while Quay runs, and an old one bills `/usage`.
    let Some(version) = run_cmd(&["--version"], Duration::from_secs(15)) else {
        return (None, false);
    };
    if !version
        .lines()
        .rev()
        .find_map(agy_version)
        .is_some_and(|v| v >= AGY_MIN)
    {
        return (None, false);
    }
    let Some(out) = run_cmd(
        // Never add --disable-slash-commands: it turns `/usage` into a billed prompt.
        &[
            "-p",
            "/usage",
            "--output-format",
            "json",
            "--print-timeout",
            "20s",
        ],
        Duration::from_secs(35),
    ) else {
        return (None, false);
    };
    parse_antigravity_output(&out)
}

pub(super) fn parse_antigravity_output(out: &str) -> (Option<Reading>, bool) {
    let replies: Vec<Value> = out
        .lines()
        .filter(|line| line.trim_start().starts_with('{'))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    if replies.iter().any(ran_model_turn) {
        return (None, true);
    }
    (
        replies
            .iter()
            .find_map(antigravity_limits)
            .map(|limits| Reading::new(limits, None)),
        false,
    )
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
