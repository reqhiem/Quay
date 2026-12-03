//! Account quotas (5-hour and weekly use) for the agents' accounts, summarised in the status bar.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::agent::Agent;
use crate::project::Host;

const REFRESH: Duration = Duration::from_secs(5 * 60);
/// Three missed refreshes: the last good reading is no longer current.
const STALE_SECS: u64 = 15 * 60;
const PROVIDERS: [&str; 3] = ["Claude", "Codex", "Antigravity"];
const AGENTS: [Agent; 3] = [Agent::ClaudeCode, Agent::Codex, Agent::Antigravity];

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

#[derive(Clone, Default)]
struct HostQuota {
    loaded: bool,
    readings: Readings,
    agy_billed: bool,
    fetched_at: Option<u64>,
}

impl HostQuota {
    fn needs_fetch(&self, at: u64) -> bool {
        !self.loaded
            || self
                .fetched_at
                .is_none_or(|t| at.saturating_sub(t) >= STALE_SECS)
    }

    fn apply(&mut self, outcome: FetchOutcome, at: u64) {
        // A failed read keeps the last good one: a 429 or a slow agy shouldn't blank it.
        for (old, new) in self.readings.iter_mut().zip(outcome.readings) {
            if new.is_some() {
                *old = new;
            }
        }
        self.agy_billed |= outcome.agy_billed;
        self.loaded = true;
        self.fetched_at = Some(at);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostSwitch {
    Unchanged,
    Cached,
    NeedsFetch,
}

struct QuotaCache {
    active: Host,
    hosts: HashMap<Host, HostQuota>,
}

impl QuotaCache {
    fn new() -> Self {
        Self {
            active: Host::Local,
            hosts: HashMap::new(),
        }
    }

    fn switch_host(&mut self, host: Host, at: u64) -> HostSwitch {
        if self.active == host {
            return HostSwitch::Unchanged;
        }
        self.active = host;
        if self
            .hosts
            .get(&self.active)
            .is_none_or(|entry| entry.needs_fetch(at))
        {
            HostSwitch::NeedsFetch
        } else {
            HostSwitch::Cached
        }
    }

    fn active_entry(&self) -> Option<&HostQuota> {
        self.hosts.get(&self.active)
    }

    fn agy_billed(&self, host: &Host) -> bool {
        self.hosts.get(host).is_some_and(|entry| entry.agy_billed)
    }

    fn apply(&mut self, host: &Host, outcome: FetchOutcome, at: u64) {
        self.hosts
            .entry(host.clone())
            .or_default()
            .apply(outcome, at);
    }
}

pub struct QuotaSummary {
    cache: QuotaCache,
    pending: HashMap<Host, Task<()>>,
    /// Whether the status bar's card is showing.
    open: bool,
    _refresh: Task<()>,
}

impl QuotaSummary {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            cache: QuotaCache::new(),
            pending: HashMap::new(),
            open: false,
            _refresh: Self::refresh_loop(cx),
        };
        this.fetch_host(Host::Local, cx);
        this
    }

    pub fn toggle(&mut self, cx: &mut Context<Self>) {
        self.open = !self.open;
        cx.notify();
    }

    /// The card as the floating window shows it.
    fn card(&self, cx: &App) -> Div {
        let readings = self
            .cache
            .active_entry()
            .map_or(Readings::default(), |e| e.readings.clone());
        card(&self.cache.active, &readings, cx)
    }

    pub fn set_host(&mut self, host: Host, cx: &mut Context<Self>) {
        match self.cache.switch_host(host.clone(), now()) {
            HostSwitch::Unchanged => return,
            HostSwitch::Cached => {}
            HostSwitch::NeedsFetch => {
                self.fetch_host(host, cx);
                self._refresh = Self::refresh_loop(cx);
            }
        }
        cx.notify();
    }

    fn refresh_loop(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async |this, cx| {
            loop {
                cx.background_executor().timer(REFRESH).await;
                let ok = this.update(cx, |this, cx| {
                    let host = this.cache.active.clone();
                    this.fetch_host(host, cx);
                });
                if ok.is_err() {
                    break;
                }
            }
        })
    }

    fn fetch_host(&mut self, host: Host, cx: &mut Context<Self>) {
        if self.pending.contains_key(&host) {
            return;
        }
        let agy_billed = self.cache.agy_billed(&host);
        let key = host.clone();
        let fetch_host = host.clone();
        let task = cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move { fetch(&fetch_host, agy_billed) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pending.remove(&host);
                this.cache.apply(&host, outcome, now());
                if this.cache.active == host {
                    cx.notify();
                }
            });
        });
        self.pending.insert(key, task);
    }
}

fn tile(agent: Agent, dim: bool, cx: &App) -> Div {
    crate::workspace::agent_tile(agent, cx).when(dim, |t| t.opacity(0.5))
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
        let Some(entry) = self.cache.active_entry() else {
            return text("Reading quotas…").into_any_element();
        };
        if !entry.loaded {
            return text("Reading quotas…").into_any_element();
        }
        let host = self.cache.active.clone();
        let readings = entry.readings.clone();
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
        let this = cx.entity();
        Popover::new("quota-card")
            .open(self.open)
            .on_open_change(move |open, _, cx| {
                this.update(cx, |this, cx| {
                    this.open = *open;
                    cx.notify();
                })
            })
            .anchor(Anchor::BottomCenter)
            .appearance(false)
            .trigger(
                Button::new("quota-chip")
                    .ghost()
                    .h(px(20.))
                    .px_2()
                    .rounded_sm()
                    .accessibility_label("Quota")
                    .child(chip),
            )
            .content(move |_, _, cx| card(&host, &readings, cx))
            .into_any_element()
    }
}

fn card(host: &Host, readings: &Readings, cx: &App) -> Div {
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
                .gap_2()
                .child(
                    h_flex()
                        .min_w_0()
                        .flex_1()
                        .gap_1()
                        .text_size(rems(0.8125))
                        .font_weight(FontWeight::MEDIUM)
                        .child(div().text_color(theme.foreground).child("Quota"))
                        .child(
                            div()
                                .truncate()
                                .text_color(subtle)
                                .child(format!("· {}", host.label())),
                        ),
                )
                .children(newest.map(|t| {
                    div()
                        .flex_shrink_0()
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

mod fetch;
mod window;
use fetch::{FetchOutcome, fetch};
pub(crate) use fetch::{kill_running, run};
pub use window::{init, open_window};

#[cfg(test)]
mod tests;
