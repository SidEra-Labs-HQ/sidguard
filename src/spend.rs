//! AI spending: token counts read from provider responses (plain JSON or streamed events),
//! priced per model, with a per-session limit.

use crate::config::{Ai, Price};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// List prices in US dollars per million tokens (Anthropic API, November 2026). Cache writes
/// are priced at 1.25x input unless set. Override or add models under `[budget.prices]`.
const BUILT_IN: &[(&str, f64, f64, f64)] = &[
    // (model name start, input, output, cache read)
    ("claude-fable-5-2", 8.0, 40.0, 0.20),
    ("claude-mythos-5-2", 8.0, 40.0, 0.20),
    ("claude-fable-5-1", 10.0, 50.0, 1.00),
    ("claude-mythos-5-1", 10.0, 50.0, 1.00),
    ("claude-fable-5", 10.0, 50.0, 1.00),
    ("claude-opus-5-5", 4.0, 20.0, 0.20),
    ("claude-opus-5", 5.0, 25.0, 0.50),
    ("claude-opus-4-8", 5.0, 25.0, 0.50),
    ("claude-opus-4-7", 5.0, 25.0, 0.50),
    ("claude-opus-4-6", 5.0, 25.0, 0.50),
    ("claude-sonnet-5-5", 2.0, 10.0, 0.10),
    ("claude-sonnet-5", 2.0, 10.0, 0.20),
    ("claude-sonnet-4-6", 3.0, 15.0, 0.30),
    ("claude-haiku-5-5", 0.10, 0.50, 0.01),
    ("claude-haiku-4-5", 1.0, 5.0, 0.10),
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Uncached input tokens.
    pub input: u64,
    pub output: u64,
    pub cache_write: u64,
    pub cache_read: u64,
}

/// Price for a model: the longest matching name start, configured prices first.
pub fn price(model: &str, custom: &BTreeMap<String, Price>) -> Option<Price> {
    let m = model.to_ascii_lowercase();
    let custom_hit = custom
        .iter()
        .filter(|(k, _)| m.starts_with(&k.to_ascii_lowercase()))
        .max_by_key(|(k, _)| k.len())
        .map(|(_, p)| p.clone());
    custom_hit.or_else(|| {
        BUILT_IN
            .iter()
            .filter(|(k, ..)| m.starts_with(k))
            .max_by_key(|(k, ..)| k.len())
            .map(|&(_, input, output, read)| Price {
                input,
                output,
                cache_write: None,
                cache_read: Some(read),
            })
    })
}

pub fn cost(u: &Usage, p: &Price) -> f64 {
    let m = 1_000_000.0;
    u.input as f64 * p.input / m
        + u.output as f64 * p.output / m
        + u.cache_write as f64 * p.cache_write.unwrap_or(p.input * 1.25) / m
        + u.cache_read as f64 * p.cache_read.unwrap_or(p.input * 0.1) / m
}

fn n(v: &serde_json::Value) -> Option<u64> {
    v.as_u64()
}

/// Read a `usage` object in any of the shapes Anthropic and OpenAI use.
fn read_usage(u: &serde_json::Value, into: &mut Usage) {
    if let Some(p) = n(&u["prompt_tokens"]) {
        // OpenAI chat completions: prompt tokens include the cached ones.
        let cached = n(&u["prompt_tokens_details"]["cached_tokens"]).unwrap_or(0);
        into.input = p.saturating_sub(cached);
        into.cache_read = cached;
        into.output = n(&u["completion_tokens"]).unwrap_or(into.output);
        return;
    }
    if u.get("input_tokens_details").is_some() {
        // OpenAI responses API: input tokens include the cached ones.
        let cached = n(&u["input_tokens_details"]["cached_tokens"]).unwrap_or(0);
        if let Some(i) = n(&u["input_tokens"]) {
            into.input = i.saturating_sub(cached);
        }
        into.cache_read = cached;
        into.output = n(&u["output_tokens"]).unwrap_or(into.output);
        return;
    }
    // Anthropic: each figure is separate. Streamed deltas repeat running totals.
    if let Some(i) = n(&u["input_tokens"]) {
        into.input = into.input.max(i);
    }
    if let Some(o) = n(&u["output_tokens"]) {
        into.output = into.output.max(o);
    }
    if let Some(c) = n(&u["cache_creation_input_tokens"]) {
        into.cache_write = into.cache_write.max(c);
    }
    if let Some(c) = n(&u["cache_read_input_tokens"]) {
        into.cache_read = into.cache_read.max(c);
    }
}

/// Collects the model and token counts from one response as it streams past.
#[derive(Debug, Default)]
pub struct Meter {
    pub model: Option<String>,
    pub usage: Usage,
    pub seen: bool,
    line: Vec<u8>,
    body: Vec<u8>,
    streaming: bool,
}

const MAX_JSON_BODY: usize = 32 << 20;

impl Meter {
    pub fn new(content_type: &str) -> Meter {
        Meter {
            streaming: content_type.contains("event-stream"),
            ..Default::default()
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        if !self.streaming {
            if self.body.len() + chunk.len() <= MAX_JSON_BODY {
                self.body.extend_from_slice(chunk);
            }
            return;
        }
        for &b in chunk {
            if b == b'\n' {
                let line = std::mem::take(&mut self.line);
                self.sse_line(&line);
            } else {
                self.line.push(b);
            }
        }
    }

    fn sse_line(&mut self, line: &[u8]) {
        let line = String::from_utf8_lossy(line);
        let Some(data) = line.trim_end_matches('\r').strip_prefix("data:") else {
            return;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(data.trim()) else {
            return;
        };
        self.event(&v);
    }

    fn event(&mut self, v: &serde_json::Value) {
        // Anthropic stream: message_start carries the model and input counts, message_delta
        // the running output count. OpenAI: the last chunk (or response.completed) has usage.
        let msg = if v["type"] == "message_start" {
            &v["message"]
        } else if v["type"] == "response.completed" {
            &v["response"]
        } else {
            v
        };
        if let Some(m) = msg["model"].as_str() {
            self.model.get_or_insert_with(|| m.to_string());
        }
        if msg["usage"].is_object() {
            read_usage(&msg["usage"], &mut self.usage);
            self.seen = true;
        }
    }

    pub fn finish(&mut self) {
        if self.streaming {
            if !self.line.is_empty() {
                let line = std::mem::take(&mut self.line);
                self.sse_line(&line);
            }
        } else if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&self.body) {
            self.event(&v);
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelSpend {
    pub calls: u64,
    pub usage: Usage,
    pub usd: f64,
}

/// Spending for one session, saved as `spend.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Spend {
    pub usd: f64,
    pub calls: u64,
    /// Calls whose model has no known price: counted in tokens only.
    pub unpriced_calls: u64,
    pub refused_calls: u64,
    pub limit_usd: Option<f64>,
    pub by_model: BTreeMap<String, ModelSpend>,
    #[serde(default)]
    pub warned: bool,
}

impl Spend {
    pub fn over_limit(&self) -> bool {
        self.limit_usd.is_some_and(|l| self.usd >= l)
    }

    pub fn line(&self) -> String {
        let mut s = format!(
            "{} across {} call{}",
            usd(self.usd),
            self.calls,
            if self.calls == 1 { "" } else { "s" }
        );
        if let Some(l) = self.limit_usd {
            s.push_str(&format!(" (limit {})", usd(l)));
        }
        if self.unpriced_calls > 0 {
            s.push_str(&format!(", {} without a known price", self.unpriced_calls));
        }
        if self.refused_calls > 0 {
            s.push_str(&format!(", {} refused at the limit", self.refused_calls));
        }
        s
    }
}

/// 12345 → "12,345"
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn usd(x: f64) -> String {
    if x > 0.0 && x < 0.01 {
        format!("${x:.4}")
    } else {
        format!("${x:.2}")
    }
}

/// The error body an AI client understands, for a refused call.
pub fn refusal(ai: Ai, message: &str) -> serde_json::Value {
    match ai {
        Ai::Anthropic => serde_json::json!({
            "type": "error",
            "error": { "type": "permission_error", "message": message }
        }),
        Ai::Openai => serde_json::json!({
            "error": { "message": message, "type": "insufficient_quota", "code": "sidguard_budget" }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_stream_and_price() {
        let mut m = Meter::new("text/event-stream");
        m.feed(b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-5-5\",\"usage\":{\"input_tokens\":1000,\"cache_read_input_tokens\":2000,\"cache_creation_input_tokens\":0,\"output_tokens\":1}}}\n\n");
        m.feed(b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_");
        m.feed(b"tokens\":500}}\n\n");
        m.finish();
        assert_eq!(m.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(
            m.usage,
            Usage {
                input: 1000,
                output: 500,
                cache_write: 0,
                cache_read: 2000
            }
        );
        let p = price("claude-opus-5-5", &BTreeMap::new()).unwrap();
        let c = cost(&m.usage, &p);
        assert!((c - (0.004 + 0.01 + 0.0004)).abs() < 1e-9, "{c}");
        // Longest match: opus-5-5 isn't priced as opus-5.
        assert_eq!(price("claude-opus-5", &BTreeMap::new()).unwrap().input, 5.0);
        assert!(price("gpt-something", &BTreeMap::new()).is_none());
    }

    #[test]
    fn openai_json() {
        let mut m = Meter::new("application/json");
        m.feed(br#"{"model":"gpt-x","usage":{"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":40}}}"#);
        m.finish();
        assert_eq!(m.usage.input, 60);
        assert_eq!(m.usage.cache_read, 40);
        assert_eq!(m.usage.output, 7);
    }
}
