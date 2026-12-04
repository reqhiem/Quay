//! Token and context use per pane, read from the agents' local session logs. The formats are
//! unofficial; rows that don't parse are skipped and a missing log reads as unknown.

use std::collections::HashSet;
use std::fs::{self, File};
use std::hash::{BuildHasher, RandomState};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::Agent;
use crate::new_tab::Launch;
use crate::project::Host;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    /// Every token sent and received, cache reads included.
    pub tokens: u64,
    /// The share of the model's context window the last request filled.
    pub context: Option<f32>,
    /// Each counted request, in the order first logged.
    pub requests: Vec<Request>,
}

/// A Claude request's main-model calls, one of its advisor calls, or a Codex model call.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    /// The session of the log it came from; a Claude subagent's is its parent's.
    pub session: String,
    pub model: String,
    /// The row's RFC 3339 `timestamp`.
    pub at: String,
    pub tokens: Tokens,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tokens {
    /// Input neither read from nor written to the cache.
    pub input: u64,
    /// Reasoning included.
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The part of `cache_write` cached for 1 hour rather than 5 minutes.
    pub cache_write_1h: u64,
}

impl Tokens {
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    pub fn total(&self) -> u64 {
        self.prompt() + self.output
    }
}

impl std::ops::Add for Tokens {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            input: self.input + other.input,
            output: self.output + other.output,
            cache_read: self.cache_read + other.cache_read,
            cache_write: self.cache_write + other.cache_write,
            cache_write_1h: self.cache_write_1h + other.cache_write_1h,
        }
    }
}

/// `45k`, `4.5k`, `1.2M`, `1.3B`.
pub fn short(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..10_000 => format!("{:.1}k", n as f64 / 1e3),
        10_000..1_000_000 => format!("{}k", n / 1_000),
        1_000_000..1_000_000_000 => format!("{:.1}M", n as f64 / 1e6),
        _ => format!("{:.1}B", n as f64 / 1e9),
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
    team: Team,
    /// Claude Code's subagent logs of the session and its teammates, each with its offset, and
    /// the folders that hold them with their mtimes when last listed, `None` where missing.
    subagents: Vec<(PathBuf, u64)>,
    subagent_dirs: Vec<(PathBuf, Option<SystemTime>)>,
    log: Log,
}

/// A Claude Teams lead's teammates: sessions whose first user row names its team, in its
/// project folder or, for those that entered a worktree, in the worktree's.
#[derive(Default)]
struct Team {
    /// Each teammate's log with its offset.
    logs: Vec<(PathBuf, u64)>,
    /// Logs whose first user row isn't written yet, with their size when last checked; `judged`
    /// are the rest.
    pending: Vec<(PathBuf, Option<u64>)>,
    judged: HashSet<PathBuf>,
    /// The lead's folder and its worktrees' with their mtimes when last listed, and the
    /// projects folder's.
    folders: Vec<(PathBuf, Option<SystemTime>)>,
    projects_listed: Option<SystemTime>,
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
            team: Team::default(),
            subagents: Vec::new(),
            subagent_dirs: Vec::new(),
            log,
        })
    }

    /// Follows session `id` again, for a team the lead's: `claude --resume` doesn't bring
    /// teammates back.
    pub fn resume(launch: &Launch, id: &str) -> Option<Self> {
        if !launch.agent.resumes() || launch.location.host != Host::Local {
            return None;
        }
        issue(id);
        Some(Self {
            find: Find::Claude {
                id: id.into(),
                follows_clear: launch.agent == Agent::ClaudeCode,
                listed: None,
            },
            started: SystemTime::now(),
            file: claude_log(id),
            offset: 0,
            team: Team::default(),
            subagents: Vec::new(),
            subagent_dirs: Vec::new(),
            log: Log::Claude(Claude::default()),
        })
    }

    /// Whether the session has a log: Claude resumes only a session with one, and starts one
    /// only under an id without.
    pub fn logged(&self) -> bool {
        self.file.is_some()
    }

    /// The session to save: a team's from the start, as its lead may log only once a restored
    /// tab attached to it again; Claude Code's once it logs, following `/clear`.
    pub fn session(&self) -> Option<&str> {
        match &self.find {
            Find::Claude {
                id,
                follows_clear: false,
                ..
            } => Some(id),
            Find::Claude { .. } => self.file.as_ref()?.file_stem()?.to_str(),
            Find::Codex { .. } => None,
        }
    }

    /// The id to start Claude Code with.
    pub fn session_id(&self) -> Option<&str> {
        match &self.find {
            Find::Claude { id, .. } => Some(id),
            Find::Codex { .. } => None,
        }
    }

    /// Reads what the agent logged since the last call; `None` until its log turns up and while
    /// nothing changed.
    pub fn refresh(&mut self) -> Option<Usage> {
        let mut changed = false;
        if let Some(file) = self.locate() {
            self.file = Some(file);
            self.offset = 0;
            self.subagents.clear();
            self.subagent_dirs.clear();
            self.log.next_session();
            changed = true;
        }
        let file = self.file.as_ref()?;
        changed |= read(file, &mut self.offset, &mut self.log, true);
        self.list_teammates();
        self.list_subagents();
        for (path, offset) in self.team.logs.iter_mut().chain(&mut self.subagents) {
            changed |= read(path, offset, &mut self.log, false);
        }
        changed.then(|| self.log.usage())
    }

    /// Reads what the agent logged since the last call, and gives all its usage even when that
    /// changed nothing.
    pub fn usage(&mut self) -> Usage {
        self.refresh();
        self.log.usage()
    }

    /// Follows the logs whose first user row names the lead's team, in its folder and in its
    /// worktrees' (`<folder>--claude-worktrees-<name>`).
    /// shortcut: two leads in one folder whose ids share their first 8 hex digits share
    /// teammates; tell them apart if Claude logs the lead's full id.
    fn list_teammates(&mut self) {
        let (
            Find::Claude {
                id,
                follows_clear: false,
                ..
            },
            Some(file),
        ) = (&self.find, &self.file)
        else {
            return;
        };
        let Some(dir) = file.parent() else {
            return;
        };
        let (Some(projects), Some(folder)) = (dir.parent(), dir.file_name()) else {
            return;
        };
        let team = &mut self.team;
        if team.folders.is_empty() {
            team.folders.push((dir.to_path_buf(), None));
        }
        if let Some(mtime) = modified(projects)
            && team.projects_listed != Some(mtime)
            && let Ok(entries) = fs::read_dir(projects)
        {
            team.projects_listed = settled(mtime).then_some(mtime);
            let worktrees = format!("{}--claude-worktrees-", folder.to_string_lossy());
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_name().to_string_lossy().starts_with(&worktrees)
                    && !team.folders.iter().any(|(folder, _)| *folder == path)
                {
                    team.folders.push((path, None));
                }
            }
        }
        for (folder, listed) in &mut team.folders {
            let Some(mtime) = modified(folder) else {
                continue;
            };
            if *listed == Some(mtime) {
                continue;
            }
            let Ok(entries) = fs::read_dir(folder) else {
                continue;
            };
            *listed = settled(mtime).then_some(mtime);
            for path in entries.flatten().map(|e| e.path()) {
                if path.extension().is_some_and(|e| e == "jsonl")
                    && path != *file
                    && !team.judged.contains(&path)
                    && !team.pending.iter().any(|(pending, _)| *pending == path)
                {
                    team.pending.push((path, None));
                }
            }
        }
        let name = format!("session-{}", id.get(..8).unwrap_or(id));
        let followed = team.logs.len();
        team.pending.retain_mut(|(path, size)| {
            let Ok(len) = fs::metadata(&path).map(|m| m.len()) else {
                return false;
            };
            if size.replace(len) == Some(len) {
                return true;
            }
            match team_of(path, &name) {
                Err(_) => false,
                Ok(None) => true,
                Ok(Some(member)) => {
                    if member {
                        team.logs.push((path.clone(), 0));
                    }
                    team.judged.insert(path.clone());
                    false
                }
            }
        });
        if team.logs.len() > followed {
            self.subagent_dirs.clear();
        }
    }

    /// Follows the `agent-*.jsonl` files that turned up under `<session>/subagents/` of the
    /// session and its teammates, at any depth: workflows' agents log in `workflows/wf_<id>/`.
    fn list_subagents(&mut self) {
        let (Some(file), Log::Claude(_)) = (&self.file, &self.log) else {
            return;
        };
        if !self.subagent_dirs.is_empty()
            && self
                .subagent_dirs
                .iter()
                .all(|(dir, mtime)| modified(dir) == *mtime)
        {
            return;
        }
        self.subagent_dirs.clear();
        let mut all_settled = true;
        let mut dirs: Vec<PathBuf> = std::iter::once(file)
            .chain(self.team.logs.iter().map(|(log, _)| log))
            .map(|log| log.with_extension("").join("subagents"))
            .collect();
        while let Some(dir) = dirs.pop() {
            let Some(mtime) = modified(&dir) else {
                self.subagent_dirs.push((dir, None));
                continue;
            };
            let Ok(entries) = fs::read_dir(&dir) else {
                all_settled = false;
                continue;
            };
            all_settled &= settled(mtime);
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    dirs.push(path);
                } else if name.starts_with("agent-")
                    && name.ends_with(".jsonl")
                    && !self.subagents.iter().any(|(p, _)| *p == path)
                {
                    self.subagents.push((path, 0));
                }
            }
            self.subagent_dirs.push((dir, Some(mtime)));
        }
        if !all_settled {
            self.subagent_dirs.clear();
        }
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
                None => claude_log(id),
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
    issue(&id);
    id
}

fn issue(id: &str) {
    if let Ok(mut issued) = ISSUED.lock() {
        issued.push(id.to_owned());
    }
}

fn claude_log(id: &str) -> Option<PathBuf> {
    let name = format!("{id}.jsonl");
    fs::read_dir(claude_home().join("projects"))
        .ok()?
        .flatten()
        .map(|dir| dir.path().join(&name))
        .find(|path| path.exists())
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

/// Whether the Claude log at `path` is a teammate of `team`, judged by its first user row;
/// `None` until that row is written.
fn team_of(path: &Path, team: &str) -> std::io::Result<Option<bool>> {
    for line in BufReader::new(File::open(path)?).lines() {
        let Ok(row) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        if row["type"] == "user" {
            return Ok(Some(row["teamName"] == team));
        }
    }
    Ok(None)
}

/// Whether a folder's mtime will change with its next file: one created in the same timestamp
/// tick as `mtime` leaves it unchanged.
fn settled(mtime: SystemTime) -> bool {
    mtime
        .elapsed()
        .is_ok_and(|age| age >= Duration::from_secs(2))
}

/// Feeds `log` the complete lines `path` gained past `offset`; whether there were any or it
/// started over. `main` as in [`Log::feed`].
fn read(path: &Path, offset: &mut u64, log: &mut Log, main: bool) -> bool {
    if fs::metadata(path).is_ok_and(|m| m.len() == *offset) {
        return false;
    }
    let mut rewound = false;
    let read = (|| {
        let mut f = File::open(path)?;
        let len = f.metadata()?.len();
        // Rewritten in place: read it again.
        if len < *offset {
            *offset = 0;
            log.rewind();
            rewound = true;
        }
        let mut buf = Vec::new();
        f.seek(SeekFrom::Start(*offset))?;
        f.take(len - *offset).read_to_end(&mut buf)?;
        std::io::Result::Ok(buf)
    })();
    let Ok(buf) = read else {
        return rewound;
    };
    let done = complete(&buf);
    String::from_utf8_lossy(done)
        .lines()
        .for_each(|line| log.feed(line, main));
    *offset += done.len() as u64;
    rewound || !done.is_empty()
}

/// `buf` up to and including its last newline: a line still being written waits.
fn complete(buf: &[u8]) -> &[u8] {
    let end = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    &buf[..end]
}
mod log;
use log::{Claude, Codex, Log};
pub mod history;
pub mod price;
pub mod stats;

#[cfg(test)]
mod tests;
