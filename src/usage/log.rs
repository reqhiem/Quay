use std::collections::HashMap;

use serde_json::Value;

use super::stats::Total;
use super::{Request, Tokens, Usage, price};

pub(super) enum Log {
    Claude(Claude),
    Codex(Codex),
}

impl Log {
    /// `main`: whether `line` comes from the pane's own log, the only one that sets context.
    pub(super) fn feed(&mut self, line: &str, main: bool) {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match self {
            Log::Claude(log) => log.feed(&row, main),
            Log::Codex(log) => log.feed(&row),
        }
    }

    pub(super) fn next_session(&mut self) {
        if let Log::Codex(log) = self {
            log.start = log.requests.len();
            log.total = Value::Null;
        }
    }

    /// Forgets what the current log added, to read it again; Claude requests are counted once
    /// anyway.
    pub(super) fn rewind(&mut self) {
        if let Log::Codex(log) = self {
            log.requests.truncate(log.start);
            log.total = Value::Null;
        }
    }

    pub(super) fn usage(&self) -> Usage {
        let (requests, context) = match self {
            Log::Claude(log) => (
                &log.requests,
                log.context
                    .as_ref()
                    .map(|(prompt, model)| *prompt as f32 / claude_window(model, *prompt) as f32),
            ),
            Log::Codex(log) => (&log.requests, log.context),
        };
        let mut total = Total::default();
        let mut unpriced = Vec::new();
        // An empty request would make a priced sum partial.
        for r in requests.iter().filter(|r| r.tokens.total() > 0) {
            let cost = price::cost(&r.model, &r.tokens);
            if cost.is_none() && !r.model.trim().is_empty() && !unpriced.contains(&r.model) {
                unpriced.push(r.model.clone());
            }
            total = total
                + Total {
                    tokens: r.tokens,
                    cost: cost.into(),
                };
        }
        unpriced.sort();
        Usage {
            total,
            unpriced,
            context,
            requests: requests.clone(),
        }
    }
}

#[derive(Default)]
pub(super) struct Claude {
    /// Where each request is in `requests`. A request logs a row per content block, each with
    /// its usage; the last row's tokens win. Kept across sessions, so a resumed one isn't counted
    /// twice.
    ids: HashMap<String, usize>,
    requests: Vec<Request>,
    /// The last main-thread call's prompt size, and its model.
    context: Option<(u64, String)>,
}

impl Claude {
    /// `usage.iterations` lists each model call of a request; the top-level fields sum the main
    /// model's calls and leave out the advisor's.
    pub(super) fn feed(&mut self, row: &Value, main: bool) {
        if row["type"] != "assistant" {
            return;
        }
        let message = &row["message"];
        let usage = &message["usage"];
        let tokens = claude_tokens(usage);
        let Some(id) = row["requestId"].as_str().or(message["id"].as_str()) else {
            return;
        };
        if tokens.total() == 0 {
            return;
        }
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let model = text(&message["model"]);
        let iterations = usage["iterations"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        if main && row["isSidechain"] != true {
            let last = iterations.iter().rfind(|call| call["type"] == "message");
            let prompt = last.map_or(tokens, claude_tokens).prompt();
            self.context = Some((prompt, model.clone()));
        }
        let request = |model, tokens| Request {
            session: text(&row["sessionId"]),
            model,
            at: text(&row["timestamp"]),
            tokens,
        };
        self.count(id.to_owned(), request(model, tokens));
        for (i, call) in iterations.iter().enumerate() {
            if call["type"] == "advisor_message" {
                let advisor = request(text(&call["model"]), claude_tokens(call));
                self.count(format!("{id}#{i}"), advisor);
            }
        }
    }

    fn count(&mut self, id: String, request: Request) {
        let next = self.requests.len();
        let i = *self.ids.entry(id).or_insert(next);
        if i == next {
            self.requests.push(request);
        } else {
            // A forked session's copy of a request stays in the session that first logged it.
            let first = &mut self.requests[i];
            first.model = request.model;
            first.tokens = request.tokens;
        }
    }
}

fn claude_tokens(usage: &Value) -> Tokens {
    let n = |value: &Value| value.as_u64().unwrap_or(0);
    let cache_write = n(&usage["cache_creation_input_tokens"]);
    Tokens {
        input: n(&usage["input_tokens"]),
        output: n(&usage["output_tokens"]),
        cache_read: n(&usage["cache_read_input_tokens"]),
        cache_write,
        cache_write_1h: n(&usage["cache_creation"]["ephemeral_1h_input_tokens"]).min(cache_write),
    }
}

/// The model's context window, which the log doesn't record. Current models have 1M; older
/// ones 200k unless the 1M beta was on, which a larger prompt gives away.
pub(super) fn claude_window(model: &str, prompt: u64) -> u64 {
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
pub(super) struct Codex {
    /// From the rollout's `session_meta` and latest `turn_context`.
    session: String,
    model: String,
    /// The last event's running totals; an event repeating them is skipped.
    total: Value,
    /// Where the current rollout's requests start.
    start: usize,
    requests: Vec<Request>,
    context: Option<f32>,
}

impl Codex {
    pub(super) fn feed(&mut self, row: &Value) {
        let payload = &row["payload"];
        let text = |value: &Value| value.as_str().map(str::to_owned);
        match row["type"].as_str() {
            Some("session_meta") => self.session = text(&payload["id"]).unwrap_or_default(),
            Some("turn_context") => {
                if let Some(model) = text(&payload["model"]) {
                    self.model = model;
                }
            }
            Some("event_msg") if payload["type"] == "token_count" => {
                self.count(
                    &payload["info"],
                    text(&row["timestamp"]).unwrap_or_default(),
                );
            }
            _ => {}
        }
    }

    /// `token_count` events carry the last call's tokens and running totals; one without `info`
    /// changes nothing.
    fn count(&mut self, info: &Value, at: String) {
        if info.is_null() {
            return;
        }
        let last = &info["last_token_usage"];
        let window = info["model_context_window"].as_u64().filter(|&w| w > 0);
        if let (Some(tokens), Some(window)) = (last["total_tokens"].as_u64(), window) {
            self.context = Some(tokens as f32 / window as f32);
        }
        let total = &info["total_token_usage"];
        if !total.is_null() && *total == self.total {
            return;
        }
        self.total = total.clone();
        self.requests.push(Request {
            session: self.session.clone(),
            model: self.model.clone(),
            at,
            tokens: codex_tokens(last),
        });
    }
}

/// Cached input is part of `input_tokens` and reasoning of `output_tokens`. Cache-written input
/// is assumed part of `input_tokens` too, as `total_tokens` is input plus output.
fn codex_tokens(usage: &Value) -> Tokens {
    let n = |key: &str| usage[key].as_u64().unwrap_or(0);
    let (cache_read, cache_write) = (n("cached_input_tokens"), n("cache_write_input_tokens"));
    Tokens {
        input: n("input_tokens").saturating_sub(cache_read + cache_write),
        output: n("output_tokens"),
        cache_read,
        cache_write,
        cache_write_1h: 0,
    }
}
