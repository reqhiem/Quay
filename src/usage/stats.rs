//! What Usage & Stats shows of the history for a range of days.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::ops::{Add, RangeInclusive};

use chrono::{DateTime, Datelike, Days, NaiveDate, TimeZone, Utc};

use super::Tokens;
use super::history::{Day, Record};
use super::price::Cost;
use crate::agent::Agent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    Today,
    Week,
    Month,
    All,
}

impl Range {
    pub const ALL: [Self; 4] = [Self::Today, Self::Week, Self::Month, Self::All];

    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Week => "7 days",
            Self::Month => "30 days",
            Self::All => "All",
        }
    }

    /// Its days up to `today`; All's start at `first`, the history's first day.
    fn days(self, first: NaiveDate, today: NaiveDate) -> RangeInclusive<NaiveDate> {
        let back = |n| today.checked_sub_days(Days::new(n)).unwrap_or(today);
        let start = match self {
            Self::Today => today,
            Self::Week => back(6),
            Self::Month => back(29),
            Self::All => first.min(today),
        };
        start..=today
    }
}

/// Tokens and what they cost.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Total {
    pub tokens: Tokens,
    pub cost: Cost,
}

impl Add for Total {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            tokens: self.tokens + other.tokens,
            cost: self.cost + other.cost,
        }
    }
}

impl From<&Day> for Total {
    fn from(day: &Day) -> Self {
        Self {
            tokens: day.tokens,
            cost: day.cost.into(),
        }
    }
}

/// A day of the chart, or a week from its Monday.
#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub start: NaiveDate,
    pub total: Total,
}

/// A breakdown row: an agent, a model with its agent, a project, or the rest as `Other (n)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub name: String,
    pub agent: Option<Agent>,
    pub total: Total,
}

/// A session counted within the range, a team's with its teammates'.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    /// The session's id, a team's lead's.
    pub id: String,
    pub agent: Agent,
    pub project: String,
    /// The model with the most tokens, and how many others there were.
    pub model: String,
    pub others: usize,
    pub last: DateTime<Utc>,
    pub total: Total,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    pub total: Total,
    pub sessions: usize,
    pub active_days: usize,
    /// How many days the range spans.
    pub days: usize,
    /// Each day of the range, or each week once it spans over 60 days; none for Today.
    pub bars: Vec<Bar>,
    pub weekly: bool,
    pub by_agent: Vec<Row>,
    pub by_model: Vec<Row>,
    pub by_project: Vec<Row>,
    /// The 8 sessions last active.
    pub recent: Vec<Session>,
}

/// The first day with usage.
pub fn first_day(records: &[Record]) -> Option<NaiveDate> {
    records.iter().flat_map(|r| &r.days).map(|d| d.day).min()
}

struct Group<'a> {
    agent: Agent,
    project: &'a str,
    models: HashMap<&'a str, u64>,
    last: DateTime<Utc>,
    total: Total,
}

pub fn stats(records: &[Record], range: Range, today: NaiveDate) -> Stats {
    let days = range.days(first_day(records).unwrap_or(today), today);
    let span = (*days.end() - *days.start()).num_days() as usize + 1;
    let weekly = span > 60;
    let mut total = Total::default();
    let mut active = HashSet::new();
    let mut buckets: BTreeMap<NaiveDate, Total> = BTreeMap::new();
    let mut by: [HashMap<&str, (Option<Agent>, Total)>; 3] = Default::default();
    let mut groups: HashMap<&str, Group> = HashMap::new();
    for record in records {
        let source = &record.source;
        let session = source.team.as_deref().unwrap_or(&record.session);
        // An empty day would add a row, a session or an unpriced model to a priced sum.
        let used = record
            .days
            .iter()
            .filter(|d| d.tokens.total() > 0 && days.contains(&d.day));
        for day in used {
            let sum = Total::from(day);
            total = total + sum;
            active.insert(day.day);
            let bucket = buckets.entry(bucket(day.day, weekly)).or_default();
            *bucket = *bucket + sum;
            // A model's tile is its maker's, and Teams runs Claude Code.
            let maker = match source.agent {
                Agent::ClaudeTeams => Agent::ClaudeCode,
                agent => agent,
            };
            let keys = [
                (source.agent.label(), Some(source.agent)),
                (day.model.as_str(), Some(maker)),
                (source.project.as_str(), None),
            ];
            for (map, (key, agent)) in by.iter_mut().zip(keys) {
                let row = map.entry(key).or_insert((agent, Total::default()));
                row.1 = row.1 + sum;
            }
            let group = groups.entry(session).or_insert_with(|| Group {
                agent: source.agent,
                project: &source.project,
                models: HashMap::new(),
                last: record.last,
                total: Total::default(),
            });
            if record.session == session {
                group.agent = source.agent;
                group.project = &source.project;
            }
            *group.models.entry(&day.model).or_default() += day.tokens.total();
            group.last = group.last.max(record.last);
            group.total = group.total + sum;
        }
    }
    let step = Days::new(if weekly { 7 } else { 1 });
    let bars = if range == Range::Today {
        Vec::new()
    } else {
        std::iter::successors(Some(bucket(*days.start(), weekly)), |start| {
            start
                .checked_add_days(step)
                .filter(|next| next <= days.end())
        })
        .map(|start| Bar {
            start,
            total: buckets.get(&start).copied().unwrap_or_default(),
        })
        .collect()
    };
    let sessions = groups.len();
    let mut recent: Vec<Session> = groups
        .into_iter()
        .map(|(id, group)| {
            let top = group
                .models
                .iter()
                .max_by_key(|&(model, tokens)| (*tokens, std::cmp::Reverse(*model)));
            Session {
                id: id.to_owned(),
                agent: group.agent,
                project: group.project.to_owned(),
                model: top.map_or_else(String::new, |(model, _)| (*model).to_owned()),
                others: group.models.len().saturating_sub(1),
                last: group.last,
                total: group.total,
            }
        })
        .collect();
    recent.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.id.cmp(&b.id)));
    recent.truncate(8);
    let [by_agent, by_model, by_project] = by.map(rows);
    Stats {
        total,
        sessions,
        active_days: active.len(),
        days: span,
        bars,
        weekly,
        by_agent,
        by_model,
        by_project,
        recent,
    }
}

/// `day`, or the Monday of its week.
fn bucket(day: NaiveDate, weekly: bool) -> NaiveDate {
    let back = if weekly {
        day.weekday().num_days_from_monday()
    } else {
        0
    };
    day.checked_sub_days(Days::new(back.into())).unwrap_or(day)
}

/// The top 5 by tokens, and the rest as one.
fn rows(map: HashMap<&str, (Option<Agent>, Total)>) -> Vec<Row> {
    let mut rows: Vec<Row> = map
        .into_iter()
        .map(|(name, (agent, total))| Row {
            name: name.to_owned(),
            agent,
            total,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.total
            .tokens
            .total()
            .cmp(&a.total.tokens.total())
            .then_with(|| a.name.cmp(&b.name))
    });
    if rows.len() > 5 {
        let rest = rows.split_off(5);
        rows.push(Row {
            name: format!("Other ({})", rest.len()),
            agent: None,
            total: rest
                .iter()
                .fold(Total::default(), |sum, row| sum + row.total),
        });
    }
    rows
}

/// `14:32` today, `Yesterday`, a weekday within the week, else `Nov 25`.
pub fn last_active<Tz: TimeZone>(at: &DateTime<Tz>, today: NaiveDate) -> String
where
    Tz::Offset: fmt::Display,
{
    match (today - at.date_naive()).num_days() {
        ..=0 => at.format("%H:%M").to_string(),
        1 => "Yesterday".into(),
        2..=6 => at.format("%a").to_string(),
        _ => at.format("%b %-d").to_string(),
    }
}

/// A bar's axis label: a week's month where it starts one, a weekday in a week's range, else
/// every 7th day back from today; empty in between.
pub fn bar_label(stats: &Stats, start: NaiveDate, today: NaiveDate) -> String {
    if stats.weekly {
        return if start.day() <= 7 {
            start.format("%b").to_string()
        } else {
            String::new()
        };
    }
    match (today - start).num_days() {
        0 if stats.days <= 7 => "Today".into(),
        _ if stats.days <= 7 => start.format("%a").to_string(),
        n if n % 7 == 0 => start.format("%b %-d").to_string(),
        _ => String::new(),
    }
}

/// A cost axis label: cents while the largest bar is under $10, whole dollars from there, and
/// `0` at the baseline.
pub fn cost_tick(usd: f64, max: f64) -> String {
    match usd {
        0. => "0".to_owned(),
        _ if max < 10. || usd >= 100. => Cost::from(Some(usd)).to_string(),
        _ => format!("${usd:.0}"),
    }
}

/// `Mon, Nov 23`, or `Week of Nov 2`.
pub fn bar_title(stats: &Stats, start: NaiveDate) -> String {
    if stats.weekly {
        start.format("Week of %b %-d").to_string()
    } else {
        start.format("%a, %b %-d").to_string()
    }
}

#[cfg(test)]
mod tests {
    use chrono::FixedOffset;

    use super::*;
    use crate::project::Host;
    use crate::usage::history::Source;

    const TODAY: NaiveDate = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();

    fn ago(days: u64) -> NaiveDate {
        TODAY.checked_sub_days(Days::new(days)).unwrap()
    }

    fn day(ago_days: u64, model: &str, input: u64, cost: Option<f64>) -> Day {
        Day {
            day: ago(ago_days),
            model: model.into(),
            tokens: Tokens {
                input,
                ..Tokens::default()
            },
            cost,
        }
    }

    fn record(session: &str, project: &str, days: Vec<Day>) -> Record {
        let at = TODAY.and_hms_opt(12, 0, 0).unwrap().and_utc();
        Record {
            session: session.into(),
            source: Source {
                agent: Agent::ClaudeCode,
                host: Host::Local,
                project: project.into(),
                worktree: "/repo".into(),
                team: None,
            },
            first: at,
            last: at,
            days,
        }
    }

    fn input(stats: &Stats) -> u64 {
        stats.total.tokens.input
    }

    #[test]
    fn each_range_should_count_only_its_days() {
        let records = [record(
            "s",
            "quay",
            vec![
                day(0, "m", 1, Some(1.0)),
                day(6, "m", 10, Some(1.0)),
                day(7, "m", 100, Some(1.0)),
                day(29, "m", 1_000, Some(1.0)),
                day(30, "m", 10_000, Some(1.0)),
            ],
        )];
        let input = |range| input(&stats(&records, range, TODAY));
        assert_eq!(input(Range::Today), 1);
        assert_eq!(input(Range::Week), 11);
        assert_eq!(input(Range::Month), 1_111);
        assert_eq!(input(Range::All), 11_111);
    }

    #[test]
    fn a_range_should_count_its_days_inclusively_and_active_ones_with_usage() {
        let records = [record(
            "s",
            "quay",
            vec![day(0, "m", 1, None), day(2, "m", 0, None)],
        )];
        let week = stats(&records, Range::Week, TODAY);
        assert_eq!((week.days, week.active_days, week.bars.len()), (7, 1, 7));
        assert_eq!(week.bars.last().unwrap().start, TODAY);
        let all = stats(&records, Range::All, TODAY);
        assert_eq!((all.days, all.bars.len()), (3, 3));
        assert!(stats(&records, Range::Today, TODAY).bars.is_empty());
    }

    #[test]
    fn empty_days_should_count_nowhere() {
        let records = [
            record("a", "quay", vec![day(0, "priced", 1, Some(2.0))]),
            record("b", "notes", vec![day(0, "free", 0, None)]),
        ];
        let today = stats(&records, Range::Today, TODAY);
        assert_eq!(today.total.cost.to_string(), "$2.00");
        assert_eq!((today.sessions, today.by_model.len()), (1, 1));
        assert_eq!(today.by_project.len(), 1);
    }

    #[test]
    fn over_60_days_should_chart_weeks_from_their_monday() {
        let records = [record(
            "s",
            "quay",
            vec![day(0, "m", 1, None), day(61, "m", 2, None)],
        )];
        let all = stats(&records, Range::All, TODAY);
        assert!(all.weekly);
        assert!(
            all.bars
                .iter()
                .all(|b| b.start.weekday() == chrono::Weekday::Mon)
        );
        let charted: u64 = all.bars.iter().map(|b| b.total.tokens.input).sum();
        assert_eq!(charted, 3);
    }

    #[test]
    fn breakdowns_should_keep_the_top_5_and_sum_the_rest() {
        let days = (1..=7)
            .map(|n| day(0, &format!("m{n}"), n * 10, Some(n as f64)))
            .collect();
        let month = stats(&[record("s", "quay", days)], Range::Month, TODAY);
        let names: Vec<_> = month.by_model.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["m7", "m6", "m5", "m4", "m3", "Other (2)"]);
        let other = month.by_model.last().unwrap();
        assert_eq!((other.total.tokens.input, other.total.cost.usd), (30, 3.0));
        for rows in [&month.by_agent, &month.by_model, &month.by_project] {
            let sum = rows.iter().fold(Total::default(), |sum, r| sum + r.total);
            assert_eq!(sum, month.total);
        }
    }

    #[test]
    fn a_row_should_be_partial_when_one_of_its_models_has_no_price() {
        let records = [
            record("a", "quay", vec![day(0, "priced", 1, Some(2.0))]),
            record("b", "notes", vec![day(0, "free", 1, None)]),
        ];
        let today = stats(&records, Range::Today, TODAY);
        assert_eq!(today.by_agent[0].total.cost.to_string(), "~$2.00");
        let notes = today.by_project.iter().find(|r| r.name == "notes").unwrap();
        assert_eq!(notes.total.cost.to_string(), "—");
    }

    #[test]
    fn teammates_should_count_with_their_lead_and_sessions_by_last_activity() {
        let mut lead = record("lead", "quay", vec![day(0, "opus", 5, None)]);
        lead.source.agent = Agent::ClaudeTeams;
        let mut mate = record("mate", "quay", vec![day(0, "sonnet", 3, None)]);
        mate.source = Source {
            team: Some("lead".into()),
            ..lead.source.clone()
        };
        let mut old = record("old", "notes", vec![day(1, "haiku", 1, None)]);
        old.last -= chrono::Duration::days(1);
        let week = stats(&[old, mate, lead], Range::Week, TODAY);
        assert_eq!(week.sessions, 2);
        let team = &week.recent[0];
        assert_eq!(
            (
                team.agent,
                team.model.as_str(),
                team.others,
                team.total.tokens.input
            ),
            (Agent::ClaudeTeams, "opus", 1, 8)
        );
        assert_eq!(week.recent[1].project, "notes");
        assert_eq!(week.by_model[0].agent, Some(Agent::ClaudeCode));
    }

    #[test]
    fn a_team_should_show_its_leads_agent_and_project() {
        let mut lead = record("lead", "quay", vec![day(0, "opus", 1, None)]);
        lead.source.agent = Agent::ClaudeTeams;
        let mut mate = record("mate", "elsewhere", vec![day(0, "sonnet", 1, None)]);
        mate.source.team = Some("lead".into());
        let today = stats(&[mate, lead], Range::Today, TODAY);
        let team = &today.recent[0];
        assert_eq!(
            (team.agent, team.project.as_str()),
            (Agent::ClaudeTeams, "quay")
        );
    }

    #[test]
    fn sessions_active_at_once_should_list_by_id() {
        let records = ["c", "a", "b"].map(|id| record(id, "quay", vec![day(0, "m", 1, None)]));
        let ids: Vec<_> = stats(&records, Range::Today, TODAY)
            .recent
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[test]
    fn cost_ticks_should_keep_cents_under_10_dollars() {
        let ticks = |max: f64| [0., max / 2., max].map(|usd| cost_tick(usd, max));
        assert_eq!(ticks(3.33), ["0", "$1.67", "$3.33"]);
        assert_eq!(ticks(26.36), ["0", "$13", "$26"]);
        assert_eq!(ticks(2568.), ["0", "$1,284", "$2,568"]);
    }

    #[test]
    fn last_active_should_read_as_time_day_or_date() {
        let at = |days, h| {
            let zone = FixedOffset::west_opt(5 * 3600).unwrap();
            zone.from_local_datetime(&ago(days).and_hms_opt(h, 32, 0).unwrap())
                .unwrap()
        };
        assert_eq!(last_active(&at(0, 14), TODAY), "14:32");
        assert_eq!(last_active(&at(1, 9), TODAY), "Yesterday");
        assert_eq!(last_active(&at(3, 9), TODAY), "Mon");
        assert_eq!(last_active(&at(8, 9), TODAY), "Nov 25");
    }

    #[test]
    fn bar_labels_should_name_weekdays_every_7th_day_or_months() {
        let week = Stats {
            days: 7,
            ..Stats::default()
        };
        assert_eq!(bar_label(&week, TODAY, TODAY), "Today");
        assert_eq!(bar_label(&week, ago(1), TODAY), "Wed");
        let month = Stats {
            days: 30,
            ..Stats::default()
        };
        assert_eq!(bar_label(&month, ago(7), TODAY), "Nov 26");
        assert_eq!(bar_label(&month, ago(8), TODAY), "");
        let all = Stats {
            days: 185,
            weekly: true,
            ..Stats::default()
        };
        let june = NaiveDate::from_ymd_opt(2026, 6, 1).unwrap();
        assert_eq!(bar_label(&all, june, TODAY), "Jun");
        assert_eq!(bar_label(&all, ago(10), TODAY), "");
        assert_eq!(bar_title(&all, june), "Week of Jun 1");
    }
}
