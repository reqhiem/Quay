//! Usage kept across restarts: a record per log session, in one JSON file per month under
//! `$XDG_STATE_HOME/quay/usage`, each holding its records' days in that month.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fs;
use std::io;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use super::price::{self, Cost};
use super::{Request, Tokens};
use crate::agent::Agent;
use crate::project::{self, Host};

/// When history was last cleared; requests logged before then are never counted again.
const CLEARED: &str = "cleared.json";

/// Where a session ran, as of its last write.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub agent: Agent,
    pub host: Host,
    /// The project's name when written, so a renamed or removed one still shows.
    pub project: String,
    pub worktree: PathBuf,
    /// The team's lead session: on a pane's source, the session its tracker follows; on a
    /// record, set only for a teammate's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
}

/// A log session's usage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub session: String,
    #[serde(flatten)]
    pub source: Source,
    pub first: DateTime<Utc>,
    pub last: DateTime<Utc>,
    /// By local day, then model.
    pub days: Vec<Day>,
}

/// A model's usage on one local day.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Day {
    pub day: NaiveDate,
    pub model: String,
    #[serde(flatten)]
    pub tokens: Tokens,
    /// USD at API prices; `None` for a model without a price.
    pub cost: Option<f64>,
}

/// `$XDG_STATE_HOME/quay/usage`.
pub fn dir() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME");
    crate::crash_log::state_dir(state, std::env::var_os("HOME")).map(|dir| dir.join("usage"))
}

/// Replaces the records of each session the panes' requests belong to: a log read again, after
/// a resume or by a second pane, is never counted twice. Only months that change are written.
/// shortcut: a session Claude Code forks copies the requests it had; a pane keeps them in the
/// first session, but a restart that resumes only the fork counts them again there. Dedupe by
/// request id if that shows up in Quay's own logs.
pub fn save<'a>(
    dir: &Path,
    panes: impl IntoIterator<Item = &'a (Source, Vec<Request>)>,
) -> io::Result<()> {
    let _write = lock();
    let since = project::load_from(&dir.join(CLEARED));
    let mut months: BTreeMap<NaiveDate, Vec<Record>> = BTreeMap::new();
    for (source, requests) in panes {
        for record in records(source, requests, since, &Local) {
            // shortcut: after the machine's timezone changes, a request near a month's end can
            // land in the other month's file, and the old one keeps its copy; drop the session
            // from its other months if that shows up.
            if let Some(first) = record.days.first() {
                months.entry(month(first.day)).or_default().push(record);
            }
        }
    }
    for (month, records) in months {
        let file = dir.join(month.format("%Y-%m.json").to_string());
        let mut stored: Vec<Record> = project::load_from(&file);
        let mut changed = false;
        for record in records {
            match stored.iter_mut().find(|r| r.session == record.session) {
                Some(old) if *old == record => {}
                Some(old) => {
                    *old = record;
                    changed = true;
                }
                None => {
                    stored.push(record);
                    changed = true;
                }
            }
        }
        if changed {
            project::save_to(&file, &stored)?;
        }
    }
    Ok(())
}

/// The records with days in `range`, holding only those days. Blocking I/O.
#[cfg_attr(not(test), expect(dead_code, reason = "#188 reads it"))]
pub fn load(dir: &Path, range: RangeInclusive<NaiveDate>) -> Vec<Record> {
    if range.is_empty() {
        return Vec::new();
    }
    let _write = lock();
    let start = month(*range.start());
    let mut merged: BTreeMap<String, Record> = BTreeMap::new();
    for file in months(dir)
        .range(start..=*range.end())
        .map(|(_, file)| file)
    {
        for mut record in project::load_from::<Vec<Record>>(file) {
            record.days.retain(|day| range.contains(&day.day));
            if record.days.is_empty() {
                continue;
            }
            match merged.entry(record.session.clone()) {
                Entry::Vacant(entry) => {
                    entry.insert(record);
                }
                Entry::Occupied(mut entry) => {
                    let merged = entry.get_mut();
                    merged.first = merged.first.min(record.first);
                    merged.last = merged.last.max(record.last);
                    merged.days.extend(record.days);
                }
            }
        }
    }
    merged.into_values().collect()
}

/// Deletes every record and leaves out of later ones what was logged until now.
#[cfg_attr(not(test), expect(dead_code, reason = "#188 clears it"))]
pub fn clear(dir: &Path) -> io::Result<()> {
    let _write = lock();
    project::save_to(&dir.join(CLEARED), &Utc::now())?;
    for entry in fs::read_dir(dir)?.flatten() {
        if entry.file_name() != CLEARED {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Writes, loads and clears, from any thread, one at a time.
fn lock() -> MutexGuard<'static, ()> {
    static WRITE: Mutex<()> = Mutex::new(());
    WRITE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The month files in `dir`, by their first day.
fn months(dir: &Path) -> BTreeMap<NaiveDate, PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let stem = name.to_str()?.strip_suffix(".json")?;
            let month = NaiveDate::parse_from_str(&format!("{stem}-01"), "%Y-%m-%d").ok()?;
            Some((month, entry.path()))
        })
        .collect()
}

fn month(day: NaiveDate) -> NaiveDate {
    day.with_day(1).unwrap_or(day)
}

/// The requests logged since `since` as records split by month, with days in `zone`.
fn records(
    source: &Source,
    requests: &[Request],
    since: Option<DateTime<Utc>>,
    zone: &impl TimeZone,
) -> Vec<Record> {
    let mut groups = BTreeMap::new();
    for request in requests.iter().filter(|r| !r.session.is_empty()) {
        let Ok(at) = request.at.parse::<DateTime<Utc>>() else {
            continue;
        };
        if since.is_some_and(|since| at < since) {
            continue;
        }
        let day = at.with_timezone(zone).date_naive();
        groups
            .entry((request.session.as_str(), day, request.model.as_str()))
            .or_insert_with(Vec::new)
            .push((at, request));
    }
    let mut records: Vec<Record> = Vec::new();
    for ((session, day, model), group) in groups {
        let tokens = group.iter().fold(Tokens::default(), |sum, (_, r)| Tokens {
            input: sum.input + r.tokens.input,
            output: sum.output + r.tokens.output,
            cache_read: sum.cache_read + r.tokens.cache_read,
            cache_write: sum.cache_write + r.tokens.cache_write,
            cache_write_1h: sum.cache_write_1h + r.tokens.cache_write_1h,
        });
        let cost: Cost = group
            .iter()
            .map(|(_, r)| price::cost(&r.model, &r.tokens))
            .sum();
        let row = Day {
            day,
            model: model.to_owned(),
            tokens,
            cost: (!cost.partial).then_some(cost.usd),
        };
        let times = group.iter().map(|(at, _)| *at);
        let (first, last) = times.fold(
            (DateTime::<Utc>::MAX_UTC, DateTime::<Utc>::MIN_UTC),
            |(f, l), at| (f.min(at), l.max(at)),
        );
        match records.last_mut() {
            Some(record)
                if record.session == session
                    && record
                        .days
                        .first()
                        .is_some_and(|d| month(d.day) == month(day)) =>
            {
                record.first = record.first.min(first);
                record.last = record.last.max(last);
                record.days.push(row);
            }
            _ => records.push(Record {
                session: session.to_owned(),
                source: Source {
                    team: teammate(source, session),
                    ..source.clone()
                },
                first,
                last,
                days: vec![row],
            }),
        }
    }
    records
}

/// The lead's session when `session` is a teammate's: in a Teams pane, any but the lead's, as
/// the lead's own subagents log under its session.
fn teammate(pane: &Source, session: &str) -> Option<String> {
    let lead = pane
        .team
        .as_deref()
        .filter(|_| pane.agent == Agent::ClaudeTeams)?;
    (lead != session).then(|| lead.to_owned())
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;

    use super::*;

    fn source() -> Source {
        Source {
            agent: Agent::ClaudeCode,
            host: Host::Local,
            project: "Quay".into(),
            worktree: "/repo".into(),
            team: None,
        }
    }

    fn request(session: &str, at: &str, input: u64) -> Request {
        Request {
            session: session.into(),
            model: "claude-opus-5-5".into(),
            at: at.into(),
            tokens: Tokens {
                input,
                ..Tokens::default()
            },
        }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("quay-usage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn all(dir: &Path) -> Vec<Record> {
        load(dir, NaiveDate::MIN..=NaiveDate::MAX)
    }

    fn input(records: &[Record]) -> u64 {
        records
            .iter()
            .flat_map(|r| &r.days)
            .map(|d| d.tokens.input)
            .sum()
    }

    #[test]
    fn a_session_read_again_should_replace_its_record() {
        let dir = temp("replace");
        let first = vec![request("s", "2026-12-15T10:00:00Z", 10)];
        save(&dir, &[(source(), first)]).unwrap();
        let again = vec![
            request("s", "2026-12-15T10:00:00Z", 10),
            request("s", "2026-12-15T11:00:00Z", 5),
        ];
        save(&dir, &[(source(), again.clone()), (source(), again)]).unwrap();
        let records = all(&dir);
        assert_eq!((records.len(), input(&records)), (1, 15));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_resumed_session_should_keep_its_other_sessions() {
        let dir = temp("resume");
        let before = vec![
            request("a", "2026-12-15T10:00:00Z", 1),
            request("b", "2026-12-15T10:30:00Z", 2),
        ];
        save(&dir, &[(source(), before)]).unwrap();
        let resumed = vec![
            request("b", "2026-12-15T10:30:00Z", 2),
            request("b", "2026-12-15T12:00:00Z", 4),
        ];
        save(&dir, &[(source(), resumed)]).unwrap();
        assert_eq!(input(&all(&dir)), 1 + 2 + 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_session_over_two_months_should_be_kept_in_both_and_load_as_one() {
        let dir = temp("months");
        let requests = vec![
            request("s", "2026-11-15T12:00:00Z", 1),
            request("s", "2026-12-15T12:00:00Z", 2),
        ];
        save(&dir, &[(source(), requests)]).unwrap();
        assert!(dir.join("2026-11.json").exists() && dir.join("2026-12.json").exists());
        let records = all(&dir);
        assert_eq!((records.len(), records[0].days.len()), (1, 2));
        let december = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let records = load(&dir, december..=NaiveDate::MAX);
        assert_eq!(input(&records), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_corrupt_month_should_be_kept_as_bak() {
        let dir = temp("corrupt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("2026-12.json"), "not json").unwrap();
        let requests = vec![request("s", "2026-12-15T12:00:00Z", 3)];
        save(&dir, &[(source(), requests)]).unwrap();
        assert!(dir.join("2026-12.json.bak").exists());
        assert_eq!(input(&all(&dir)), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cleared_usage_should_not_come_back() {
        let dir = temp("clear");
        let requests = vec![request("s", "2020-01-15T12:00:00Z", 3)];
        save(&dir, &[(source(), requests.clone())]).unwrap();
        clear(&dir).unwrap();
        save(&dir, &[(source(), requests)]).unwrap();
        assert!(all(&dir).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn days_should_split_at_local_midnight_and_months_at_their_end() {
        let lima = FixedOffset::west_opt(5 * 3600).unwrap();
        let requests = vec![
            request("s", "2026-12-01T04:30:00Z", 1),
            request("s", "2026-12-01T05:30:00Z", 2),
            request("s", "2026-12-02T05:30:00Z", 4),
        ];
        let records = records(&source(), &requests, None, &lima);
        let days = |r: &Record| r.days.iter().map(|d| d.day.to_string()).collect::<Vec<_>>();
        assert_eq!(
            records.iter().map(days).collect::<Vec<_>>(),
            [vec!["2026-11-30"], vec!["2026-12-01", "2026-12-02"]]
        );
    }

    #[test]
    fn only_a_team_panes_other_sessions_should_be_teammates() {
        let pane = |agent| Source {
            agent,
            team: Some("lead".into()),
            ..source()
        };
        let team = pane(Agent::ClaudeTeams);
        assert_eq!(teammate(&team, "mate"), Some("lead".into()));
        assert_eq!(teammate(&team, "lead"), None);
        assert_eq!(teammate(&pane(Agent::ClaudeCode), "other"), None);
    }

    #[test]
    fn a_teammates_record_should_name_its_lead() {
        let team = Source {
            agent: Agent::ClaudeTeams,
            team: Some("lead".into()),
            ..source()
        };
        let requests = [
            request("lead", "2026-12-03T10:00:00Z", 1),
            request("mate", "2026-12-03T10:00:00Z", 1),
        ];
        let teams: Vec<_> = records(&team, &requests, None, &Utc)
            .into_iter()
            .map(|record| (record.session, record.source.team))
            .collect();
        assert_eq!(
            teams,
            [("lead".into(), None), ("mate".into(), Some("lead".into()))]
        );
    }

    #[test]
    fn days_should_price_each_request_and_mark_an_unpriced_model() {
        let mut unknown = request("s", "2026-12-15T12:00:00Z", 1_000_000);
        unknown.model = "codex-auto-review".into();
        let requests = vec![request("s", "2026-12-15T12:00:00Z", 1_000_000), unknown];
        let records = records(&source(), &requests, None, &Utc);
        let costs: Vec<_> = records[0].days.iter().map(|d| d.cost).collect();
        assert_eq!(costs, [Some(4.0), None]);
    }
}
