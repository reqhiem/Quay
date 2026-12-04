//! What tokens would cost at API list prices, not what a subscription bills. USD per million
//! tokens, taken on 2026-12-03 from <https://platform.claude.com/docs/en/about-claude/pricing>
//! and the standard tier of <https://developers.openai.com/api/docs/pricing>.

use std::fmt;
use std::iter::Sum;
use std::ops::Add;

use super::Tokens;

struct Rates {
    input: f64,
    write_5m: f64,
    write_1h: f64,
    read: f64,
    output: f64,
}

/// In the order of Anthropic's table.
const fn claude(input: f64, write_5m: f64, write_1h: f64, read: f64, output: f64) -> Rates {
    Rates {
        input,
        write_5m,
        write_1h,
        read,
        output,
    }
}

/// In the order of OpenAI's table. Codex logs no cache lifetime: writes take the default 30
/// minute price.
const fn openai(input: f64, output: f64, read: f64, write: f64) -> Rates {
    Rates {
        input,
        write_5m: write,
        write_1h: write,
        read,
        output,
    }
}

/// Each model's rates.
const PRICES: &[(&str, Rates)] = &[
    ("claude-fable-5-2", claude(8.0, 10.0, 16.0, 0.2, 40.0)),
    ("claude-mythos-5-2", claude(8.0, 10.0, 16.0, 0.2, 40.0)),
    ("claude-fable-5-1", claude(10.0, 12.5, 20.0, 0.25, 50.0)),
    ("claude-mythos-5-1", claude(10.0, 12.5, 20.0, 0.25, 50.0)),
    ("claude-fable-5", claude(10.0, 12.5, 20.0, 1.0, 50.0)),
    ("claude-mythos-5", claude(10.0, 12.5, 20.0, 1.0, 50.0)),
    ("claude-opus-5-5", claude(4.0, 5.0, 8.0, 0.2, 20.0)),
    ("claude-opus-5", claude(5.0, 6.25, 10.0, 0.5, 25.0)),
    ("claude-opus-4-8", claude(5.0, 6.25, 10.0, 0.5, 25.0)),
    ("claude-opus-4-7", claude(5.0, 6.25, 10.0, 0.5, 25.0)),
    ("claude-opus-4-6", claude(5.0, 6.25, 10.0, 0.5, 25.0)),
    ("claude-opus-4-5", claude(5.0, 6.25, 10.0, 0.5, 25.0)),
    ("claude-opus-4-1", claude(15.0, 18.75, 30.0, 1.5, 75.0)),
    ("claude-opus-4", claude(15.0, 18.75, 30.0, 1.5, 75.0)),
    ("claude-sonnet-5-5", claude(2.0, 2.5, 4.0, 0.1, 10.0)),
    ("claude-sonnet-5", claude(2.0, 2.5, 4.0, 0.2, 10.0)),
    ("claude-sonnet-4-6", claude(3.0, 3.75, 6.0, 0.3, 15.0)),
    ("claude-sonnet-4-5", claude(3.0, 3.75, 6.0, 0.3, 15.0)),
    ("claude-sonnet-4", claude(3.0, 3.75, 6.0, 0.3, 15.0)),
    ("claude-haiku-5-5", claude(0.1, 0.125, 0.2, 0.01, 0.5)),
    ("claude-haiku-4-5", claude(1.0, 1.25, 2.0, 0.1, 5.0)),
    ("gpt-6-astra", openai(10.0, 50.0, 1.0, 12.5)),
    ("gpt-6.1-sol", openai(2.0, 10.0, 0.1, 2.5)),
    ("gpt-5.6-luna", openai(0.2, 1.2, 0.02, 0.25)),
];

/// The rates of a request whose prompt is over a size.
const LONG_PROMPT: &[(&str, u64, Rates)] = &[
    (
        "claude-haiku-5-5",
        100_000,
        claude(0.5, 0.625, 1.0, 0.05, 2.5),
    ),
    ("gpt-6-astra", 272_000, openai(20.0, 75.0, 2.0, 25.0)),
    ("gpt-6.1-sol", 272_000, openai(4.0, 15.0, 0.2, 5.0)),
    ("gpt-5.6-luna", 272_000, openai(0.4, 1.8, 0.04, 0.5)),
];

/// A request's estimated cost in USD; `None` for a model without a price.
pub fn cost(model: &str, tokens: &Tokens) -> Option<f64> {
    let model = normalize(model);
    // shortcut: a request whose calls used the advisor sums their prompts, overstating its size;
    // price per call once a tiered model runs with the advisor.
    let rates = LONG_PROMPT
        .iter()
        .find(|(id, over, _)| *id == model && tokens.prompt() > *over)
        .map(|(.., rates)| rates)
        .or_else(|| {
            PRICES
                .iter()
                .find(|(id, _)| *id == model)
                .map(|(_, rates)| rates)
        })?;
    let write_5m = tokens.cache_write.saturating_sub(tokens.cache_write_1h);
    let usd = tokens.input as f64 * rates.input
        + write_5m as f64 * rates.write_5m
        + tokens.cache_write_1h as f64 * rates.write_1h
        + tokens.cache_read as f64 * rates.read
        + tokens.output as f64 * rates.output;
    Some(usd / 1e6)
}

/// `model` without a `[1m]` suffix or a date stamp, as in `claude-haiku-4-5-20251001` or
/// `gpt-4o-2024-08-06`.
fn normalize(model: &str) -> &str {
    let model = model.strip_suffix("[1m]").unwrap_or(model);
    ["-########", "-####-##-##"]
        .iter()
        .find_map(|stamp| {
            let base = model.get(..model.len().checked_sub(stamp.len())?)?;
            model[base.len()..]
                .bytes()
                .zip(stamp.bytes())
                .all(|(c, s)| c == s || s == b'#' && c.is_ascii_digit())
                .then_some(base)
        })
        .unwrap_or(model)
}

/// The cost of several requests; partial when one had no price, priced when one had.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cost {
    pub usd: f64,
    pub partial: bool,
    pub priced: bool,
}

impl From<Option<f64>> for Cost {
    fn from(usd: Option<f64>) -> Self {
        Self {
            usd: usd.unwrap_or(0.0),
            partial: usd.is_none(),
            priced: usd.is_some(),
        }
    }
}

impl Add for Cost {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            usd: self.usd + other.usd,
            partial: self.partial || other.partial,
            priced: self.priced || other.priced,
        }
    }
}

impl Sum<Option<f64>> for Cost {
    fn sum<I: Iterator<Item = Option<f64>>>(costs: I) -> Self {
        costs.map(Self::from).fold(Self::default(), Add::add)
    }
}

/// `<$0.01`, `$12.40` under $100 and `$1,284` from there; `~` marks a partial sum and `—` one
/// with nothing priced.
impl fmt::Display for Cost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.partial && !self.priced {
            return f.write_str("—");
        }
        if self.partial {
            f.write_str("~")?;
        }
        let cents = (self.usd * 100.0).round();
        if cents == 0.0 && self.usd > 0.0 {
            return f.write_str("<$0.01");
        }
        if cents < 10_000.0 {
            return write!(f, "${:.2}", cents / 100.0);
        }
        let digits = (self.usd.round() as u64).to_string();
        f.write_str("$")?;
        for (i, digit) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                f.write_str(",")?;
            }
            write!(f, "{digit}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_usd(model: &str, tokens: Tokens, expected: f64) {
        let usd = cost(model, &tokens).expect("priced");
        assert!(
            (usd - expected).abs() < 1e-9,
            "{model}: {usd} != {expected}"
        );
    }

    #[test]
    fn claude_should_price_each_cache_write_tier() {
        let tokens = Tokens {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write: 2_000_000,
            cache_write_1h: 1_000_000,
        };
        assert_usd("claude-opus-5-5", tokens, 4.0 + 20.0 + 0.20 + 5.0 + 8.0);
    }

    #[test]
    fn codex_should_charge_cached_input_once() {
        let tokens = Tokens {
            input: 60_000,
            output: 10_000,
            cache_read: 40_000,
            ..Tokens::default()
        };
        assert_usd(
            "gpt-6.1-sol",
            tokens,
            0.06 * 2.0 + 0.04 * 0.10 + 0.01 * 10.0,
        );
    }

    #[test]
    fn codex_cache_writes_should_take_the_30_minute_price() {
        let tokens = Tokens {
            cache_write: 100_000,
            ..Tokens::default()
        };
        assert_usd("gpt-6.1-sol", tokens, 0.1 * 2.50);
    }

    #[test]
    fn prompt_over_the_threshold_should_take_the_long_context_price() {
        let at = Tokens {
            input: 100_000,
            ..Tokens::default()
        };
        assert_usd("claude-haiku-5-5", at, 0.1 * 0.10);
        let over = Tokens {
            input: 100_000,
            cache_read: 1,
            ..Tokens::default()
        };
        assert_usd("claude-haiku-5-5", over, (100_000.0 * 0.50 + 0.05) / 1e6);
    }

    #[test]
    fn unknown_model_should_have_no_cost() {
        assert_eq!(cost("codex-auto-review", &Tokens::default()), None);
        assert_eq!(cost("claude-opus-5-9", &Tokens::default()), None);
    }

    #[test]
    fn sum_should_be_partial_when_a_request_has_no_price() {
        let sum: Cost = [Some(1.0), None, Some(0.5)].into_iter().sum();
        assert_eq!(
            sum,
            Cost {
                usd: 1.5,
                partial: true,
                priced: true,
            }
        );
        let sum: Cost = [Some(1.0)].into_iter().sum();
        assert!(!sum.partial);
    }

    #[test]
    fn cost_should_format_cents_under_100_dollars_and_whole_dollars_from_there() {
        let usd = |usd| Cost::from(Some(usd)).to_string();
        assert_eq!(Cost::default().to_string(), "$0.00");
        assert_eq!(usd(0.004), "<$0.01");
        assert_eq!(usd(12.4), "$12.40");
        assert_eq!(usd(99.994), "$99.99");
        assert_eq!(usd(99.996), "$100");
        assert_eq!(usd(231.4), "$231");
        assert_eq!(usd(1284.0), "$1,284");
        assert_eq!(usd(1_234_567.0), "$1,234,567");
    }

    #[test]
    fn cost_should_mark_a_partial_sum_and_one_with_nothing_priced() {
        let partial: Cost = [Some(12.4), None].into_iter().sum();
        assert_eq!(partial.to_string(), "~$12.40");
        let unpriced: Cost = [None, None].into_iter().sum();
        assert_eq!(unpriced.to_string(), "—");
    }

    #[test]
    fn model_ids_should_be_normalized() {
        assert_eq!(normalize("claude-haiku-4-5-20251001"), "claude-haiku-4-5");
        assert_eq!(normalize("claude-opus-4-20250514"), "claude-opus-4");
        assert_eq!(normalize("claude-opus-4-6[1m]"), "claude-opus-4-6");
        assert_eq!(
            normalize("claude-sonnet-4-5-20250929[1m]"),
            "claude-sonnet-4-5"
        );
        assert_eq!(normalize("gpt-4o-2024-08-06"), "gpt-4o");
        assert_eq!(normalize("claude-opus-5-5"), "claude-opus-5-5");
        let output = Tokens {
            output: 1_000_000,
            ..Tokens::default()
        };
        assert_usd("claude-opus-4-20250514", output, 75.0);
    }
}
