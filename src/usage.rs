//! Token and context use per pane, read from the agents' local session logs. The formats are
//! unofficial; rows that don't parse are skipped and a missing log reads as unknown.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde_json::Value;

use crate::agent::Agent;
use crate::new_tab::Launch;
use crate::project::Host;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    /// Every token sent and received, cache reads included.
    pub tokens: u64,
    /// The share of the model's context window the last request filled.
    pub context: Option<f32>,
}

/// `45k`, `4.5k`, `1.2M`.
pub fn short(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..10_000 => format!("{:.1}k", n as f64 / 1e3),
        10_000..1_000_000 => format!("{}k", n / 1_000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

/// Follows the log of one local Claude Code or Codex pane. Blocking I/O: refresh it off the
/// main thread.
pub struct Tracker {
    find: Find,
    started: SystemTime,
    file: Option<PathBuf>,
    /// Where the next unread line starts.
    offset: u64,
    log: Log,
}

enum Find {
    /// Claude Code started with `--session-id id`; `listed` is the project folder's mtime when
    /// it was last searched for a session that replaced it. A team doesn't follow `/clear`: its
    /// teammates log into the same folder.
    Claude {
        id: String,
        follows_clear: bool,
        listed: Option<SystemTime>,
    },
    /// Codex writes one rollout per session; `seen` are rollouts already checked.
    Codex {
        cwd: Vec<PathBuf>,
        seen: HashSet<PathBuf>,
        created: Option<SystemTime>,
    },
}

impl Tracker {
    /// `None` where no log can be read: remote hosts, Antigravity and shells.
    pub fn new(launch: &Launch) -> Option<Self> {
        if launch.location.host != Host::Local {
            return None;
        }
        let (find, log) = match launch.agent {
            Agent::ClaudeCode | Agent::ClaudeTeams => (
                Find::Claude {
                    id: session_id(),
                    follows_clear: launch.agent == Agent::ClaudeCode,
                    listed: None,
                },
                Log::Claude(Claude::default()),
            ),
            Agent::Codex => {
                let mut cwd = vec![launch.path.clone()];
                cwd.extend(launch.path.canonicalize().ok());
                let find = Find::Codex {
                    cwd,
                    seen: HashSet::new(),
                    created: None,
                };
                (find, Log::Codex(Codex::default()))
            }
            Agent::Antigravity | Agent::Shell => return None,
        };
        Some(Self {
            find,
            started: SystemTime::now(),
            file: None,
            offset: 0,
            log,
        })
    }

    /// The id to start Claude Code with.
    pub fn session_id(&self) -> Option<&str> {
        match &self.find {
            Find::Claude { id, .. } => Some(id),
            Find::Codex { .. } => None,
        }
    }

    /// Reads what the agent logged since the last call; `None` until its log turns up.
    pub fn refresh(&mut self) -> Option<Usage> {
        if let Some(file) = self.locate() {
            self.file = Some(file);
            self.offset = 0;
            self.log.next_session();
        }
        let file = self.file.as_ref()?;
        let read = (|| {
            let mut f = File::open(file)?;
            let len = f.metadata()?.len();
            // Rewritten in place: read it again; Claude requests are counted once anyway.
            if len < self.offset {
                self.offset = 0;
            }
            let mut buf = Vec::new();
            f.seek(SeekFrom::Start(self.offset))?;
            f.take(len - self.offset).read_to_end(&mut buf)?;
            std::io::Result::Ok(buf)
        })();
        if let Ok(buf) = read {
            let done = complete(&buf);
            String::from_utf8_lossy(done)
                .lines()
                .for_each(|line| self.log.feed(line));
            self.offset += done.len() as u64;
        }
        Some(self.log.usage())
    }

    /// A log to switch to, if the session moved on to a new one.
    fn locate(&mut self) -> Option<PathBuf> {
        let started = self.started;
        match &mut self.find {
            Find::Claude {
                id,
                follows_clear,
                listed,
            } => match &self.file {
                None => {
                    let name = format!("{id}.jsonl");
                    fs::read_dir(claude_home().join("projects"))
                        .ok()?
                        .flatten()
                        .map(|dir| dir.path().join(&name))
                        .find(|path| path.exists())
                }
                Some(current) if *follows_clear => {
                    let mtime = modified(current.parent()?)?;
                    if listed.replace(mtime) == Some(mtime) {
                        return None;
                    }
                    after_clear(current, started)
                }
                Some(_) => None,
            },
            // shortcut: two Codex panes in one worktree both follow the newest rollout; match
            // by session id once Codex can be started with one.
            Find::Codex { cwd, seen, created } => {
                let (path, at) = codex_days(started)
                    .iter()
                    .filter_map(|day| {
                        newest(day, |path, at| {
                            at >= started
                                && created.is_none_or(|c| at > c)
                                && !seen.contains(path)
                                && is_rollout_of(path, cwd).is_some_and(|ok| {
                                    seen.insert(path.to_path_buf());
                                    ok
                                })
                        })
                    })
                    .max_by_key(|(_, at)| *at)?;
                *created = Some(at);
                Some(path)
            }
        }
    }
}

/// `/clear` starts a new session in the same folder: the newest file there created after
/// `current`'s last write and `since`, unless another pane started it.
/// shortcut: a Claude session started outside Quay in this folder while this one idles is
/// taken too; tell them apart by process once Claude exposes it.
fn after_clear(current: &Path, since: SystemTime) -> Option<PathBuf> {
    let last_write = modified(current)?.max(since);
    let issued = ISSUED.lock().ok()?;
    newest(current.parent()?, |path, created| {
        created > last_write
            && path.extension().is_some_and(|e| e == "jsonl")
            && path
                .file_stem()
                .is_none_or(|stem| !issued.iter().any(|id| stem == id.as_str()))
    })
    .map(|(path, _)| path)
}

/// Every session id handed to a pane, so one pane's `/clear` never follows into another's log.
static ISSUED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A random version 4 UUID, remembered in [`ISSUED`].
fn session_id() -> String {
    let state = RandomState::new();
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&state.hash_one(0u8).to_le_bytes());
    b[8..].copy_from_slice(&state.hash_one(1u8).to_le_bytes());
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let id = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    if let Ok(mut issued) = ISSUED.lock() {
        issued.push(id.clone());
    }
    id
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from)
}

fn claude_home() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").map_or_else(|| home().join(".claude"), PathBuf::from)
}

/// `sessions/YYYY/MM/DD` folders that gained a file since `since`.
fn codex_days(since: SystemTime) -> Vec<PathBuf> {
    let root = std::env::var_os("CODEX_HOME").map_or_else(|| home().join(".codex"), PathBuf::from);
    let subdirs = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect()
    };
    subdirs(&root.join("sessions"))
        .iter()
        .flat_map(|year| subdirs(year))
        .flat_map(|month| subdirs(&month))
        .filter(|day| modified(day).is_some_and(|m| m >= since))
        .collect()
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The most recently created file in `dir` that `keep` accepts, with its creation time (the
/// mtime where the filesystem keeps none).
fn newest(
    dir: &Path,
    mut keep: impl FnMut(&Path, SystemTime) -> bool,
) -> Option<(PathBuf, SystemTime)> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let at = meta.created().or_else(|_| meta.modified()).ok()?;
            Some((e.path(), at))
        })
        .filter(|(path, at)| keep(path, *at))
        .max_by_key(|(_, at)| *at)
}

/// Whether `path` is a Codex CLI rollout started in one of `cwd`, judged by its first row;
/// `None` while that row is still being written. Reviewer sub-threads and IDE or SDK sessions
/// log there too.
fn is_rollout_of(path: &Path, cwd: &[PathBuf]) -> Option<bool> {
    let name = path.file_name()?.to_string_lossy();
    if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
        return Some(false);
    }
    let mut first = String::new();
    File::open(path)
        .and_then(|f| BufReader::new(f).read_line(&mut first))
        .ok()?;
    if !first.ends_with('\n') {
        return None;
    }
    let Ok(row) = serde_json::from_str::<Value>(&first) else {
        return Some(false);
    };
    let meta = &row["payload"];
    Some(
        row["type"] == "session_meta"
            && meta["originator"] == "codex-tui"
            && meta["thread_source"] == "user"
            && meta["cwd"]
                .as_str()
                .is_some_and(|c| cwd.iter().any(|w| w == Path::new(c))),
    )
}

/// `buf` up to and including its last newline: a line still being written waits.
fn complete(buf: &[u8]) -> &[u8] {
    let end = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    &buf[..end]
}

enum Log {
    Claude(Claude),
    Codex(Codex),
}

impl Log {
    fn feed(&mut self, line: &str) {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match self {
            Log::Claude(log) => log.feed(&row),
            Log::Codex(log) => log.feed(&row),
        }
    }

    fn next_session(&mut self) {
        if let Log::Codex(log) = self {
            log.earlier += std::mem::take(&mut log.tokens);
        }
    }

    fn usage(&self) -> Usage {
        match self {
            Log::Claude(log) => Usage {
                tokens: log.tokens,
                context: log
                    .context
                    .as_ref()
                    .map(|(prompt, model)| *prompt as f32 / claude_window(model, *prompt) as f32),
            },
            Log::Codex(log) => Usage {
                tokens: log.earlier + log.tokens,
                context: log.context,
            },
        }
    }
}

#[derive(Default)]
struct Claude {
    /// Tokens per request. A request logs a row per content block, each with its usage; the
    /// last row wins. Kept across sessions, so a resumed one isn't counted twice.
    requests: HashMap<String, u64>,
    tokens: u64,
    /// The last main-thread request's prompt size, and its model.
    context: Option<(u64, String)>,
}

impl Claude {
    fn feed(&mut self, row: &Value) {
        if row["type"] != "assistant" {
            return;
        }
        let message = &row["message"];
        let usage = &message["usage"];
        let n = |key: &str| usage[key].as_u64().unwrap_or(0);
        let prompt =
            n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens");
        let total = prompt + n("output_tokens");
        let Some(id) = row["requestId"].as_str().or(message["id"].as_str()) else {
            return;
        };
        if total == 0 {
            return;
        }
        let counted = self.requests.insert(id.to_owned(), total).unwrap_or(0);
        self.tokens = self.tokens - counted + total;
        if row["isSidechain"] != true {
            let model = message["model"].as_str().unwrap_or_default().to_owned();
            self.context = Some((prompt, model));
        }
    }
}

/// The model's context window, which the log doesn't record. Current models have 1M; older
/// ones 200k unless the 1M beta was on, which a larger prompt gives away.
fn claude_window(model: &str, prompt: u64) -> u64 {
    const SMALL: [&str; 7] = [
        "claude-3",
        "claude-haiku-4-5",
        "claude-sonnet-4-5",
        "claude-sonnet-4-2",
        "claude-opus-4-5",
        "claude-opus-4-1",
        "claude-opus-4-2",
    ];
    if prompt <= 200_000 && SMALL.iter().any(|p| model.starts_with(p)) {
        200_000
    } else {
        1_000_000
    }
}

#[derive(Default)]
struct Codex {
    /// Tokens of the pane's earlier sessions (`/new`).
    earlier: u64,
    tokens: u64,
    context: Option<f32>,
}

impl Codex {
    /// `token_count` events carry running totals; one without `info` changes nothing.
    fn feed(&mut self, row: &Value) {
        let payload = &row["payload"];
        let info = &payload["info"];
        if row["type"] != "event_msg" || payload["type"] != "token_count" || info.is_null() {
            return;
        }
        if let Some(total) = info["total_token_usage"]["total_tokens"].as_u64() {
            self.tokens = total;
        }
        let last = info["last_token_usage"]["total_tokens"].as_u64();
        let window = info["model_context_window"].as_u64().filter(|&w| w > 0);
        if let (Some(last), Some(window)) = (last, window) {
            self.context = Some(last as f32 / window as f32);
        }
    }
}

#[cfg(test)]
mod tests {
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
    fn short_should_abbreviate() {
        assert_eq!(
            [850, 4_520, 45_300, 1_230_000].map(short),
            ["850", "4.5k", "45k", "1.2M"]
        );
    }
}
