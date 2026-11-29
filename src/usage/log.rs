use std::collections::HashMap;

use serde_json::Value;

use super::Usage;

pub(super) enum Log {
    Claude(Claude),
    Codex(Codex),
}

impl Log {
    pub(super) fn feed(&mut self, line: &str) {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match self {
            Log::Claude(log) => log.feed(&row),
            Log::Codex(log) => log.feed(&row),
        }
    }

    pub(super) fn next_session(&mut self) {
        if let Log::Codex(log) = self {
            log.earlier += std::mem::take(&mut log.tokens);
        }
    }

    pub(super) fn usage(&self) -> Usage {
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
pub(super) struct Claude {
    /// Tokens per request. A request logs a row per content block, each with its usage; the
    /// last row wins. Kept across sessions, so a resumed one isn't counted twice.
    pub(super) requests: HashMap<String, u64>,
    pub(super) tokens: u64,
    /// The last main-thread request's prompt size, and its model.
    pub(super) context: Option<(u64, String)>,
}

impl Claude {
    pub(super) fn feed(&mut self, row: &Value) {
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
    /// Tokens of the pane's earlier sessions (`/new`).
    pub(super) earlier: u64,
    pub(super) tokens: u64,
    pub(super) context: Option<f32>,
}

impl Codex {
    /// `token_count` events carry running totals; one without `info` changes nothing.
    pub(super) fn feed(&mut self, row: &Value) {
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
