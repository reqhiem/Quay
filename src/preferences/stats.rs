//! The Usage & Stats section: the usage history by range, read off the main thread.

use std::rc::Rc;
use std::time::Duration;

use chrono::{Local, NaiveDate};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, button::Button,
    chart::BarChart, h_flex, notification::Notification, scroll::ScrollableElement as _,
    skeleton::Skeleton, tooltip::Tooltip, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{neighbour, row, segmented, set};
use crate::agent::Agent;
use crate::editor::{Choice, confirm};
use crate::settings::{Appearance, UsageLabel};
use crate::usage as tokens;
use crate::usage::history::{self, Record};
use crate::usage::stats::{self, Range, Row, Session, Stats, Total};
use crate::workspace::agent_tile;

#[derive(Clone, Copy, PartialEq)]
enum Metric {
    Tokens,
    Cost,
}

#[derive(Clone, Copy, PartialEq)]
enum By {
    Agent,
    Model,
    Project,
}

pub(super) struct UsageStats {
    /// The whole history; `None` until first read.
    records: Option<Vec<Record>>,
    /// Bumped by Clear, so a read that started before it can't bring the history back.
    generation: u64,
    /// The sections list, which takes focus when the focused control goes away.
    nav: FocusHandle,
    today: NaiveDate,
    range: Range,
    stats: Stats,
    metric: Metric,
    by: By,
    range_focus: FocusHandle,
    metric_focus: FocusHandle,
    by_focus: FocusHandle,
    status_focus: FocusHandle,
    clear_focus: FocusHandle,
    scroll: ScrollHandle,
    _watch: Task<()>,
    _reveal: [Subscription; 4],
}

impl UsageStats {
    pub(super) fn new(nav: FocusHandle, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = |cx: &mut Context<Self>, ix| cx.focus_handle().tab_index(ix).tab_stop(true);
        let (metric_focus, by_focus) = (focus(cx, 2), focus(cx, 3));
        let (status_focus, clear_focus) = (focus(cx, 4), focus(cx, 5));
        // Tab moves into the pane; scroll the control it lands on into view. Today has no chart.
        let chart = |this: &Self| usize::from(this.range != Range::Today);
        let _reveal = [
            cx.on_focus(&metric_focus, window, |this, _, cx| this.reveal(1, cx)),
            cx.on_focus(&by_focus, window, move |this, _, cx| {
                this.reveal(1 + chart(this), cx)
            }),
            cx.on_focus(&status_focus, window, move |this, _, cx| {
                this.reveal(4 + chart(this), cx)
            }),
            cx.on_focus(&clear_focus, window, move |this, _, cx| {
                this.reveal(4 + chart(this), cx)
            }),
        ];
        Self {
            records: None,
            generation: 0,
            nav,
            today: Local::now().date_naive(),
            range: Range::Month,
            stats: Stats::default(),
            metric: Metric::Tokens,
            by: By::Agent,
            range_focus: focus(cx, 1),
            metric_focus,
            by_focus,
            status_focus,
            clear_focus,
            scroll: ScrollHandle::new(),
            _watch: Self::watch(cx),
            _reveal,
        }
    }

    /// Reads the history, then again whenever its folder or the day changes.
    fn watch(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut seen = None;
            loop {
                let Ok(generation) = this.read_with(cx, |this, _| this.generation) else {
                    break;
                };
                let (key, records) = cx
                    .background_spawn(async move {
                        let dir = history::dir();
                        let modified = dir
                            .as_deref()
                            .and_then(|dir| std::fs::metadata(dir).and_then(|m| m.modified()).ok());
                        let key = (modified, Local::now().date_naive());
                        let records = (seen != Some(key)).then(|| {
                            dir.map_or_else(Vec::new, |dir| {
                                history::load(&dir, NaiveDate::MIN..=NaiveDate::MAX)
                            })
                        });
                        (key, records)
                    })
                    .await;
                let Ok(fresh) = this.update(cx, |this, cx| {
                    let fresh = this.generation == generation;
                    if fresh && let Some(records) = records {
                        this.today = key.1;
                        this.set_records(records, cx);
                    }
                    fresh
                }) else {
                    break;
                };
                seen = fresh.then_some(key);
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        })
    }

    fn set_records(&mut self, records: Vec<Record>, cx: &mut Context<Self>) {
        self.stats = stats::stats(&records, self.range, self.today);
        self.records = Some(records);
        cx.notify();
    }

    fn set_range(&mut self, range: Range, cx: &mut Context<Self>) {
        self.range = range;
        if let Some(records) = &self.records {
            self.stats = stats::stats(records, range, self.today);
        }
        cx.notify();
    }

    fn reveal(&mut self, item: usize, cx: &mut Context<Self>) {
        self.scroll.scroll_to_item(item);
        cx.notify();
    }

    /// Arrow keys move the focused control's selection.
    pub(super) fn step(&mut self, forward: bool, window: &Window, cx: &mut Context<Self>) {
        if self.range_focus.is_focused(window) {
            self.set_range(neighbour(&Range::ALL, self.range, forward), cx);
        } else if self.metric_focus.is_focused(window) {
            self.metric = neighbour(&[Metric::Tokens, Metric::Cost], self.metric, forward);
            cx.notify();
        } else if self.by_focus.is_focused(window) {
            self.by = neighbour(&[By::Agent, By::Model, By::Project], self.by, forward);
            cx.notify();
        } else if self.status_focus.is_focused(window) {
            let current = *cx.global::<Appearance>();
            let usage = neighbour(
                &[UsageLabel::Tokens, UsageLabel::Cost],
                current.usage,
                forward,
            );
            set(Appearance { usage, ..current }, cx);
        }
    }

    /// Scrolls the pane by `pages` of its height, stopping at either end.
    pub(super) fn scroll(&mut self, pages: f32, cx: &mut Context<Self>) {
        let page = self.scroll.bounds().size.height;
        if page <= px(0.) {
            return;
        }
        let mut offset = self.scroll.offset();
        offset.y = (offset.y - page * pages)
            .max(-self.scroll.max_offset().y)
            .min(px(0.));
        self.scroll.set_offset(offset);
        cx.notify();
    }

    /// ` since Jun 2`: when the history starts, or nothing when it's empty.
    fn since(&self) -> String {
        self.records
            .as_deref()
            .and_then(stats::first_day)
            .map_or_else(String::new, |day| day.format(" since %b %-d").to_string())
    }

    fn confirm_clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = format!(
            "Deletes the usage saved{}, for every range. This can't be undone.",
            self.since()
        );
        let this = cx.weak_entity();
        let clear: Choice = (
            "Clear history",
            true,
            Rc::new(move |window, cx| {
                this.update(cx, |this, cx| this.clear(window, cx)).ok();
            }),
        );
        confirm(
            window,
            cx,
            "Clear all usage history?".into(),
            vec![body.into()],
            vec![clear],
        );
    }

    fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = history::dir() else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let cleared = cx
                .background_spawn(async move { history::clear(&dir) })
                .await;
            this.update_in(cx, |this, window, cx| match cleared {
                Ok(()) => {
                    this.generation += 1;
                    this.set_records(Vec::new(), cx);
                }
                Err(e) => window.push_notification(
                    Notification::error(format!("Couldn't clear the usage history: {e}")),
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    fn header(&self, empty: bool, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ranges = Range::ALL.map(|range| (range, range.label(), None));
        let ring = window.last_input_was_keyboard() && self.range_focus.is_focused(window);
        let this = cx.entity();
        let control = segmented(
            "range",
            Some(&self.range_focus),
            &ranges,
            self.range,
            ring,
            cx,
            move |range, cx| this.update(cx, |this, cx| this.set_range(range, cx)),
        )
        .w(rems(15.5));
        v_flex()
            .gap_4()
            .px_6()
            .pt_6()
            .child(
                h_flex()
                    .h_7()
                    .child(
                        div()
                            .flex_1()
                            .text_base()
                            .font_semibold()
                            .child("Usage & Stats"),
                    )
                    .when(!empty, |row| row.child(control)),
            )
            .child(div().h_px().w_full().bg(cx.theme().border))
    }

    fn content(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stats = &self.stats;
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let this = cx.entity();
        let clear = Button::new("clear-history")
            .small()
            .label("Clear history…")
            .track_focus(&self.clear_focus)
            .tab_index(5)
            .on_click(move |_, window, cx| {
                this.update(cx, |this, cx| this.confirm_clear(window, cx))
            });
        v_flex()
            .id("usage")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .px_6()
            .pt_4()
            .pb_6()
            .gap_6()
            .child(self.totals(cx))
            .when(self.range != Range::Today, |pane| {
                pane.child(self.chart(window, cx))
            })
            .child(self.breakdown(window, cx))
            .child(sessions(stats, self.today, cx))
            .child(div().text_xs().text_color(muted).child(
                if stats.total.cost.partial && stats.total.cost.priced {
                    concat!(
                        "Costs are estimates at API list prices, not what a Pro or Max plan bills.",
                        " ~ marks a sum that leaves out a model with no price."
                    )
                } else {
                    "Costs are estimates at API list prices, not what a Pro or Max plan bills."
                },
            ))
            .child(
                self.settings(window, cx)
                    .child(div().h_px().bg(border))
                    .child(row(
                        "History",
                        &format!("Saved on this computer{}.", self.since()),
                        clear,
                        cx,
                    )),
            )
            .vertical_scrollbar(&self.scroll)
    }

    fn settings(&self, window: &Window, cx: &App) -> Div {
        let current = *cx.global::<Appearance>();
        let ring = window.last_input_was_keyboard() && self.status_focus.is_focused(window);
        let status = segmented(
            "usage-label",
            Some(&self.status_focus),
            &[
                (UsageLabel::Tokens, "Tokens", None),
                (UsageLabel::Cost, "Cost", None),
            ],
            current.usage,
            ring,
            cx,
            move |usage, cx| set(Appearance { usage, ..current }, cx),
        )
        .w(rems(8.));
        v_flex()
            .gap_3()
            .child(div().text_sm().font_medium().child("Settings"))
            .child(row(
                "Status bar",
                "What the usage label counts.",
                status,
                cx,
            ))
    }

    fn totals(&self, cx: &App) -> impl IntoElement {
        let stats = &self.stats;
        let total = &stats.total;
        let prompt = total.tokens.prompt();
        let share = if prompt == 0 {
            0.
        } else {
            total.tokens.cache_read as f64 / prompt as f64 * 100.
        };
        let sessions = match stats.sessions {
            1 => "1 session".to_owned(),
            n => format!("{n} sessions"),
        };
        let partial = total.cost.partial && total.cost.priced;
        h_flex()
            .gap_4()
            .items_start()
            .child(stat(
                "Tokens",
                tokens::short(total.tokens.total()),
                sessions,
                cx,
            ))
            .child(stat(
                "Cost",
                total.cost.to_string(),
                if partial { "Partial" } else { "at API prices" },
                cx,
            ))
            .child(stat("Cache share", format!("{share:.0}%"), "of input", cx))
            .map(|row| match self.range {
                // Keep the tiles where they are in the other ranges.
                Range::Today => row.child(div().flex_1()),
                _ => row.child(stat(
                    "Active days",
                    stats.active_days.to_string(),
                    format!("of {}", stats.days),
                    cx,
                )),
            })
    }

    fn chart(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stats = &self.stats;
        let points: Vec<Point> = stats
            .bars
            .iter()
            .map(|bar| Point {
                band: Band(
                    bar.start,
                    stats::bar_label(stats, bar.start, self.today).into(),
                ),
                title: stats::bar_title(stats, bar.start).into(),
                total: bar.total,
            })
            .collect();
        let cost = self.metric == Metric::Cost;
        let max = stats
            .bars
            .iter()
            .map(|bar| bar.total.cost.usd)
            .fold(0., f64::max);
        // An all-zero chart would label every tick 0.
        let any = if cost {
            stats.total.cost.usd > 0.
        } else {
            stats.total.tokens.total() > 0
        };
        let ring = window.last_input_was_keyboard() && self.metric_focus.is_focused(window);
        let this = cx.entity();
        let metric = segmented(
            "metric",
            Some(&self.metric_focus),
            &[
                (Metric::Tokens, "Tokens", None),
                (Metric::Cost, "Cost", None),
            ],
            self.metric,
            ring,
            cx,
            move |metric, cx| {
                this.update(cx, |this, cx| {
                    this.metric = metric;
                    cx.notify();
                })
            },
        )
        .w(rems(8.));
        let fill = cx.theme().primary;
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_medium()
                            .child(if stats.weekly { "Per week" } else { "Per day" }),
                    )
                    .child(metric),
            )
            .child(
                div().h(rems(9.)).child(
                    BarChart::new(points)
                        .band(|point: &Point| point.band.clone())
                        .value(move |point: &Point| {
                            if cost {
                                point.total.cost.usd
                            } else {
                                point.total.tokens.total() as f64
                            }
                        })
                        .fill(move |_, _, _, _| fill)
                        // Room for the last bar's label, which the chart centres under it.
                        .padding_outer(1.)
                        .value_axis(any)
                        .value_tick_count(3)
                        .value_tick_format(move |value| match value {
                            _ if cost => stats::cost_tick(value, max),
                            0. => "0".to_owned(),
                            _ => tokens::short(value as u64),
                        })
                        .grid_dashed(false)
                        .tooltip_content(|point: &Point, _, cx| tooltip(point, cx)),
                ),
            )
    }

    fn breakdown(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stats = &self.stats;
        let (column, rows) = match self.by {
            By::Agent => ("Agent", &stats.by_agent),
            By::Model => ("Model", &stats.by_model),
            By::Project => ("Project", &stats.by_project),
        };
        let ring = window.last_input_was_keyboard() && self.by_focus.is_focused(window);
        let this = cx.entity();
        let by = segmented(
            "by",
            Some(&self.by_focus),
            &[
                (By::Agent, "Agent", None),
                (By::Model, "Model", None),
                (By::Project, "Project", None),
            ],
            self.by,
            ring,
            cx,
            move |by, cx| {
                this.update(cx, |this, cx| {
                    this.by = by;
                    cx.notify();
                })
            },
        )
        .w(rems(13.5));
        let all = stats.total.tokens.total();
        let model = self.by == By::Model;
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .child(div().flex_1().text_sm().font_medium().child("Breakdown"))
                    .child(by),
            )
            .child(
                v_flex()
                    .child(header(
                        column,
                        div().w(rems(2.5)).text_right().child("Share"),
                        cx,
                    ))
                    .children(rows.iter().map(|row| breakdown_row(row, all, model, cx))),
            )
    }
}

/// A chart bar's band: its first day, labelled on the axis with `.1`.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Band(NaiveDate, SharedString);

impl From<Band> for SharedString {
    fn from(band: Band) -> Self {
        band.1
    }
}

struct Point {
    band: Band,
    title: SharedString,
    total: Total,
}

fn stat(
    label: &'static str,
    value: String,
    hint: impl Into<SharedString>,
    cx: &App,
) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    v_flex()
        .flex_1()
        .min_w_0()
        .gap_0p5()
        .child(div().text_xs().text_color(muted).child(label))
        .child(div().text_xl().font_semibold().truncate().child(value))
        .child(
            div()
                .text_xs()
                .text_color(muted)
                .truncate()
                .child(hint.into()),
        )
}

fn mono(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .font_family(cx.theme().mono_font_family.clone())
        .text_xs()
        .child(text.into())
}

/// A table's column headings: `name` fills, `second` is Share or Last active.
fn header(name: &'static str, second: Div, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    h_flex()
        .h_6()
        .gap_3()
        .border_b_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(div().flex_1().min_w_0().child(name))
        .child(second)
        .child(div().w(rems(3.5)).text_right().child("Tokens"))
        .child(div().w(rems(4.)).text_right().child("Cost"))
}

fn tile(agent: Agent, id: String, cx: &App) -> impl IntoElement + use<> {
    agent_tile(agent, cx)
        .id(SharedString::from(id))
        .tooltip(move |window, cx| Tooltip::new(agent.label()).build(window, cx))
}

fn breakdown_row(row: &Row, all: u64, model: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let tokens = row.total.tokens.total();
    let share = if all == 0 {
        0.
    } else {
        tokens as f64 / all as f64 * 100.
    };
    let name = if model && row.agent.is_some() {
        mono(row.name.clone(), cx)
    } else {
        div().text_sm().child(row.name.clone())
    };
    h_flex()
        .h_7()
        .gap_3()
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_1p5()
                .map(|cell| match row.agent {
                    Some(agent) => cell.child(tile(agent, format!("breakdown-{}", row.name), cx)),
                    None => cell.child(div().size_4().flex_shrink_0()),
                })
                .child(name.truncate()),
        )
        .child(
            mono(format!("{share:.0}%"), cx)
                .w(rems(2.5))
                .text_right()
                .text_color(theme.muted_foreground),
        )
        .child(mono(tokens::short(tokens), cx).w(rems(3.5)).text_right())
        .child(
            mono(row.total.cost.to_string(), cx)
                .w(rems(4.))
                .text_right(),
        )
}

fn sessions(stats: &Stats, today: NaiveDate, cx: &App) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    v_flex()
        .gap_2()
        .child(
            h_flex()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .text_sm()
                        .font_medium()
                        .child("Recent sessions"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child(format!("{} in range", stats.sessions)),
                ),
        )
        .child(
            v_flex()
                .child(header(
                    "Session",
                    div().w(rems(4.5)).child("Last active"),
                    cx,
                ))
                .children(stats.recent.iter().map(|s| session_row(s, today, cx))),
        )
}

fn session_row(session: &Session, today: NaiveDate, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let model = match session.others {
        0 => session.model.clone(),
        n => format!("{} +{n}", session.model),
    };
    h_flex()
        .items_start()
        .gap_3()
        .py_1()
        .border_b_1()
        .border_color(theme.border)
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(tile(session.agent, format!("session-{}", session.id), cx))
                        .child(div().text_sm().truncate().child(session.project.clone())),
                )
                .child(
                    mono(model, cx)
                        .pl(rems(1.375))
                        .line_height(rems(0.875))
                        .text_size(rems(0.6875))
                        .text_color(theme.muted_foreground)
                        .truncate(),
                ),
        )
        .child(
            div()
                .w(rems(4.5))
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(stats::last_active(
                    &session.last.with_timezone(&Local),
                    today,
                )),
        )
        .child(
            mono(tokens::short(session.total.tokens.total()), cx)
                .w(rems(3.5))
                .text_right(),
        )
        .child(
            mono(session.total.cost.to_string(), cx)
                .w(rems(4.))
                .text_right(),
        )
}

fn tooltip(point: &Point, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let tokens = point.total.tokens;
    let cell = |label: &'static str, value: u64| {
        h_flex()
            .flex_1()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
            .child(mono(tokens::short(value), cx))
    };
    let pair = |left, right| h_flex().gap_4().child(left).child(right);
    v_flex()
        .line_height(rems(1.))
        .gap_1()
        .text_xs()
        .child(
            h_flex()
                .justify_between()
                .gap_4()
                .child(div().font_medium().child(point.title.clone()))
                .child(mono(point.total.cost.to_string(), cx)),
        )
        .child(pair(cell("In", tokens.input), cell("Out", tokens.output)))
        .child(pair(
            cell("Read", tokens.cache_read),
            cell("Write", tokens.cache_write),
        ))
}

fn loading(cx: &App) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    let tile = |label: &'static str| {
        v_flex()
            .flex_1()
            .gap_1p5()
            .child(div().text_xs().text_color(muted).child(label))
            .child(Skeleton::new().w(rems(3.5)).h_5().rounded_sm())
            .child(Skeleton::new().w_10().h_2().rounded_sm())
    };
    v_flex()
        .px_6()
        .pt_4()
        .gap_6()
        .child(
            h_flex()
                .gap_4()
                .children(["Tokens", "Cost", "Cache share", "Active days"].map(tile)),
        )
        .child(Skeleton::new().h_40().rounded_md())
}

fn empty(settings: Div, cx: &App) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    v_flex()
        .items_center()
        .gap_2()
        .px_6()
        .pt_6()
        .child(Icon::new(IconName::ChartColumn).size_6().text_color(muted))
        .child(div().text_lg().font_semibold().child("No usage yet"))
        .child(div().text_sm().text_center().text_color(muted).child(
            "Quay saves the tokens of Claude Code and Codex tabs as they run. Totals, a \
                     daily chart and recent sessions show up here.",
        ))
        .child(settings.w_full().mt_4())
}

impl Render for UsageStats {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty_history = self.records.as_ref().is_some_and(Vec::is_empty);
        let content = self
            .records
            .as_ref()
            .is_some_and(|records| !records.is_empty());
        let shown = [
            (&self.range_focus, !empty_history),
            (&self.metric_focus, content && self.range != Range::Today),
            (&self.by_focus, content),
            (&self.status_focus, self.records.is_some()),
            (&self.clear_focus, content),
        ];
        if shown
            .iter()
            .any(|(focus, shown)| !shown && focus.is_focused(window))
        {
            // After this frame, so the sections list repaints with the focus ring.
            let nav = self.nav.clone();
            window.defer(cx, move |window, cx| window.focus(&nav, cx));
        }
        let body = match &self.records {
            None => loading(cx).into_any_element(),
            Some(records) if records.is_empty() => {
                empty(self.settings(window, cx), cx).into_any_element()
            }
            Some(_) => self.content(window, cx).into_any_element(),
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(self.header(empty_history, window, cx))
            .child(body)
    }
}
