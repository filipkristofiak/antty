//! Built-in list prices (USD per million tokens) used only when a transcript recorded no cost.

use std::borrow::Cow;

use crate::model::Usage;

pub struct Rates {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl Rates {
    const fn new(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Self {
        Self { input, output, cache_read, cache_write }
    }
}

pub struct Price {
    pub base: Rates,
    /// Prompt-token threshold and the rates above it.
    pub long: Option<(u64, Rates)>,
}

impl Price {
    const fn new(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Self {
        Self { base: Rates::new(input, output, cache_read, cache_write), long: None }
    }

    const fn with_long(mut self, threshold: u64, rates: Rates) -> Self {
        self.long = Some((threshold, rates));
        self
    }
}

pub fn price(model: &str) -> Option<&'static Price> {
    let id = model.rsplit('/').next().unwrap_or(model);
    let id = match id.rsplit_once('-') {
        Some((base, suffix)) if suffix.len() == 8 && suffix.bytes().all(|c| c.is_ascii_digit()) => base,
        _ => id,
    };
    let id = if id.bytes().any(|c| c.is_ascii_uppercase()) {
        Cow::Owned(id.to_ascii_lowercase())
    } else {
        Cow::Borrowed(id)
    };
    Some(match id.as_ref() {
        "claude-opus-4-5" | "claude-opus-4-6" | "claude-opus-4-7" | "claude-opus-4-8" | "claude-opus-5" => {
            &const { Price::new(5.0, 25.0, 0.5, 6.25) }
        }
        "claude-opus-5-5" => &const { Price::new(4.0, 20.0, 0.2, 5.0) },
        "claude-sonnet-4-5" | "claude-sonnet-4-6" => &const { Price::new(3.0, 15.0, 0.3, 3.75) },
        "claude-sonnet-5" => &const { Price::new(2.0, 10.0, 0.2, 2.5) },
        "claude-sonnet-5-5" => &const { Price::new(2.0, 10.0, 0.1, 2.5) },
        "claude-haiku-4-5" => &const { Price::new(1.0, 5.0, 0.1, 1.25) },
        "claude-haiku-5-5" => {
            &const { Price::new(0.1, 0.5, 0.01, 0.125).with_long(100_000, Rates::new(0.5, 2.5, 0.05, 0.625)) }
        }
        "gpt-5" | "gpt-5-codex" | "gpt-5.1" | "gpt-5.1-codex" | "gpt-5.1-codex-max" => {
            &const { Price::new(1.25, 10.0, 0.125, 0.0) }
        }
        "gpt-5-mini" | "gpt-5.1-codex-mini" => &const { Price::new(0.25, 2.0, 0.025, 0.0) },
        "gpt-5.2" | "gpt-5.2-codex" | "gpt-5.3-codex" => &const { Price::new(1.75, 14.0, 0.175, 0.0) },
        "gpt-5.4" => &const { Price::new(2.5, 15.0, 0.25, 0.0) },
        "gpt-5.5" => &const { Price::new(5.0, 30.0, 0.5, 0.0) },
        "gpt-6-sol" => {
            &const { Price::new(2.0, 10.0, 0.2, 2.5).with_long(272_000, Rates::new(4.0, 15.0, 0.4, 5.0)) }
        }
        "gpt-6.1-sol" => &const { Price::new(2.0, 10.0, 0.1, 2.5) },
        "gpt-6.1-terra" => {
            &const { Price::new(1.0, 5.0, 0.05, 1.25).with_long(272_000, Rates::new(2.0, 7.5, 0.1, 2.5)) }
        }
        "gpt-6.2-sol" => {
            &const { Price::new(2.0, 10.0, 0.1, 2.5).with_long(272_000, Rates::new(4.0, 15.0, 0.2, 5.0)) }
        }
        "gpt-6.2-astra" => {
            &const { Price::new(8.0, 40.0, 0.4, 10.0).with_long(272_000, Rates::new(16.0, 60.0, 0.8, 20.0)) }
        }
        "gpt-6-astra" => {
            &const { Price::new(10.0, 50.0, 1.0, 12.5).with_long(272_000, Rates::new(20.0, 75.0, 2.0, 25.0)) }
        }
        "gpt-6-luna" => {
            &const { Price::new(0.1, 0.5, 0.01, 0.125).with_long(272_000, Rates::new(0.2, 0.75, 0.02, 0.25)) }
        }
        _ => return None,
    })
}

pub fn estimate(u: &Usage) -> Option<f64> {
    let price = price(u.model.as_deref()?)?;
    let t = u.tokens;
    let prompt = t.input.saturating_add(t.cache_read).saturating_add(t.cache_write);
    let r = match &price.long {
        Some((threshold, long)) if prompt > *threshold => long,
        _ => &price.base,
    };
    let write_1h = u.cache_write_1h.min(t.cache_write);
    Some(
        (t.input as f64 * r.input
            + t.output as f64 * r.output
            + t.cache_read as f64 * r.cache_read
            + (t.cache_write - write_1h) as f64 * r.cache_write
            + write_1h as f64 * 2.0 * r.input) / 1e6,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::TimeEvidence;
    use crate::model::{Tokens, Ts};

    fn usage(model: &str, tokens: Tokens, cache_write_1h: u64) -> Usage {
        Usage {
            at: Ts::UNIX_EPOCH,
            time_evidence: TimeEvidence::Recorded,
            model: Some(model.into()),
            tokens,
            cache_write_1h,
            reported_usd: None,
            cwd: None,
        }
    }

    #[test]
    fn estimates_one_hour_cache_writes_at_twice_the_input_rate() {
        let u = usage("claude-opus-5-5", Tokens { input: 4, output: 280, cache_read: 17047, cache_write: 9552 }, 9552);
        assert!((estimate(&u).unwrap() - 0.0854414).abs() < 1e-9);
    }

    #[test]
    fn resolves_provider_prefixed_and_dated_model_names() {
        for name in ["anthropic/claude-opus-4-5-20251101", "ANTHROPIC/Claude-Opus-4-5"] {
            let r = &price(name).unwrap().base;
            assert_eq!((r.input, r.output, r.cache_read, r.cache_write), (5.0, 25.0, 0.5, 6.25));
        }
        assert!(price("claude-opus-4-5-unlisted").is_none());
    }

    #[test]
    fn applies_long_context_rates_only_above_the_prompt_threshold() {
        let mut u = usage("gpt-6.2-astra", Tokens { input: 200_000, cache_read: 100_000, ..Tokens::default() }, 0);
        assert!((estimate(&u).unwrap() - 3.28).abs() < 1e-9);
        u.tokens.input = 172_000;
        assert!((estimate(&u).unwrap() - 1.416).abs() < 1e-9);
    }
}
