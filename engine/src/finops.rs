//! Layer A — token FinOps engine.
//!
//! Stateful but dependency-free: a rolling loop window in memory, a prefix map
//! for duplicate-context / cache estimates, and an append-only JSONL ledger
//! (no prompts, no responses — only hashes, token counts, and costs).

use crate::config::{
    resolve_price, BudgetCaps, CtxraConfig, ModelPrice, CTXRA_VERSION, PRICING_NOTE,
};
use crate::image_tokens::without_images;
use crate::tokens::{canonical_json, estimate_tokens, js_string, sha256_hex};
use crate::util::{
    day_key_of, fmt_amount, iso_string, month_key_of, now_ms, parse_iso_ms, ser_js_f64,
    ser_js_opt_f64,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write as IoWrite;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Allow,
    Warn,
    Block,
}

impl Action {
    pub fn as_str(&self) -> &'static str {
        match self {
            Action::Allow => "allow",
            Action::Warn => "warn",
            Action::Block => "block",
        }
    }
}

impl std::fmt::Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RecordOutcome {
    #[default]
    Completed,
    Blocked,
    Error,
}

impl RecordOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            RecordOutcome::Completed => "completed",
            RecordOutcome::Blocked => "blocked",
            RecordOutcome::Error => "error",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DecisionReason {
    pub code: String,
    pub action: Action,
    pub message: String,
}

/* -------------------------------------------------------------------------- */
/*                              usage normalization                           */
/* -------------------------------------------------------------------------- */

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedUsage {
    /// Non-cached prompt tokens (Anthropic `input_tokens`, OpenAI prompt minus cached).
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    /// The part of `cache_creation_tokens` written with the 1-hour TTL, which costs more.
    pub cache_creation_1h_tokens: u64,
    /// true when the provider reported explicit prompt-cache fields.
    pub cache_reported: bool,
}

impl NormalizedUsage {
    pub fn zero() -> Self {
        NormalizedUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_reported: false,
        }
    }
}

fn count_of(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.is_finite() && f > 0.0 => f.floor() as u64,
            _ => 0,
        },
        _ => 0,
    }
}

fn non_null(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

/// Normalize provider usage payloads into one shape.
/// Understands Anthropic Messages (`input_tokens` / `output_tokens` /
/// `cache_read_input_tokens` / `cache_creation_input_tokens`) and OpenAI
/// (`prompt_tokens` / `completion_tokens` / `prompt_tokens_details.cached_tokens`,
/// plus the Responses API `input_tokens` / `output_tokens` / `input_tokens_details.cached_tokens`).
pub fn normalize_usage(raw: Option<&Value>) -> NormalizedUsage {
    let obj = match raw.and_then(|v| v.as_object()) {
        Some(o) => o,
        None => return NormalizedUsage::zero(),
    };
    let details = obj
        .get("prompt_tokens_details")
        .filter(|v| v.is_object())
        .or_else(|| obj.get("input_tokens_details").filter(|v| v.is_object()));

    let raw_input = if obj.contains_key("input_tokens") {
        count_of(obj.get("input_tokens"))
    } else {
        count_of(obj.get("prompt_tokens"))
    };
    let output = if obj.contains_key("output_tokens") {
        count_of(obj.get("output_tokens"))
    } else {
        count_of(obj.get("completion_tokens"))
    };
    let cache_read = count_of(
        non_null(obj.get("cache_read_input_tokens"))
            .or_else(|| non_null(details.and_then(|d| d.get("cached_tokens"))))
            .or_else(|| non_null(obj.get("cache_read_tokens"))),
    );
    let cache_creation = count_of(
        non_null(obj.get("cache_creation_input_tokens"))
            .or_else(|| non_null(details.and_then(|d| d.get("cache_write_tokens"))))
            .or_else(|| non_null(obj.get("cache_write_tokens"))),
    );
    let cache_reported = obj.contains_key("cache_read_input_tokens")
        || obj.contains_key("cache_creation_input_tokens")
        || details.map_or(false, |d| {
            d.as_object()
                .map_or(false, |o| o.contains_key("cached_tokens"))
        });
    // OpenAI prompt tokens include cache reads and writes; Anthropic input_tokens exclude them.
    let includes_cached = obj.contains_key("prompt_tokens") || details.is_some();
    let input_tokens = if includes_cached {
        raw_input
            .saturating_sub(cache_read)
            .saturating_sub(count_of(details.and_then(|d| d.get("cache_write_tokens"))))
    } else {
        raw_input
    };

    NormalizedUsage {
        input_tokens,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        cache_creation_1h_tokens: count_of(
            obj.get("cache_creation")
                .and_then(|c| c.get("ephemeral_1h_input_tokens")),
        )
        .min(cache_creation),
        cache_reported,
    }
}

/// Anthropic bills 1-hour cache writes at twice the input rate; `cache_write_per_m_tok` is the 5-minute rate.
const CACHE_WRITE_1H_INPUT_MULTIPLIER: f64 = 2.0;

pub fn compute_cost_usd(
    price: &ModelPrice,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
) -> f64 {
    compute_cost_usd_for(
        price,
        &NormalizedUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            ..NormalizedUsage::zero()
        },
    )
}

pub fn compute_cost_usd_for(price: &ModelPrice, usage: &NormalizedUsage) -> f64 {
    let prompt_tokens =
        (usage.input_tokens + usage.cache_read_tokens + usage.cache_creation_tokens) as f64;
    let (input, output, cache_read, cache_write) = match &price.long_context {
        Some(long) if prompt_tokens > long.over_prompt_tokens => (
            long.input_per_m_tok,
            long.output_per_m_tok,
            long.cache_read_per_m_tok,
            long.cache_write_per_m_tok,
        ),
        _ => (
            price.input_per_m_tok,
            price.output_per_m_tok,
            price.cache_read_per_m_tok,
            price.cache_write_per_m_tok,
        ),
    };
    let written_1h = usage.cache_creation_1h_tokens;
    (usage.input_tokens as f64 * input
        + usage.output_tokens as f64 * output
        + usage.cache_read_tokens as f64 * cache_read
        + (usage.cache_creation_tokens - written_1h) as f64 * cache_write
        + written_1h as f64 * input * CACHE_WRITE_1H_INPUT_MULTIPLIER)
        / 1_000_000.0
}

/* -------------------------------------------------------------------------- */
/*                             request feature extraction                      */
/* -------------------------------------------------------------------------- */

const MESSAGE_OVERHEAD_TOKENS: u64 = 4;

fn extract_content_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let parts: Vec<String> = blocks
                .iter()
                .map(block_to_text)
                .filter(|t| !t.is_empty())
                .collect();
            parts.join("\n")
        }
        Some(v @ Value::Object(_)) => block_to_text(v),
        Some(other) => js_string(other),
    }
}

fn block_to_text(block: &Value) -> String {
    if let Value::String(s) = block {
        return s.clone();
    }
    let obj = match block.as_object() {
        Some(o) => o,
        None => {
            if block.is_null() {
                return String::new();
            }
            return js_string(block);
        }
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(Value::String(s)) = obj.get("text") {
        parts.push(s.clone());
    }
    if let Some(Value::String(s)) = obj.get("thinking") {
        parts.push(s.clone());
    }
    if let Some(Value::String(s)) = obj.get("name") {
        parts.push(s.clone());
    }
    if let Some(Value::String(s)) = obj.get("arguments") {
        parts.push(s.clone());
    }
    if let Some(v) = obj.get("output") {
        parts.push(match v {
            Value::String(s) => s.clone(),
            other => canonical_json(other),
        });
    }
    if let Some(v) = obj.get("input") {
        parts.push(canonical_json(v));
    }
    if let Some(v) = obj.get("content") {
        parts.push(extract_content_text(Some(v)));
    }
    if parts.is_empty() {
        return canonical_json(block);
    }
    parts.join(" ")
}

struct NormalizedMessage {
    role: String,
    text: String,
}

fn extract_messages(body: &serde_json::Map<String, Value>) -> Vec<NormalizedMessage> {
    if let Some(Value::Array(raw_messages)) = body.get("messages") {
        return raw_messages
            .iter()
            .map(|message| match message.as_object() {
                None => NormalizedMessage {
                    role: "user".to_string(),
                    text: match message {
                        Value::String(s) => s.clone(),
                        other => canonical_json(other),
                    },
                },
                Some(msg) => {
                    let role = msg
                        .get("role")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    let mut parts: Vec<String> = Vec::new();
                    let text = extract_content_text(msg.get("content"));
                    if !text.is_empty() {
                        parts.push(text);
                    }
                    if let Some(Value::String(name)) = msg.get("name") {
                        parts.push(name.clone());
                    }
                    if let Some(tc) = msg.get("tool_calls") {
                        parts.push(canonical_json(tc));
                    }
                    if let Some(fc) = msg.get("function_call") {
                        parts.push(canonical_json(fc));
                    }
                    NormalizedMessage {
                        role,
                        text: parts.join("\n"),
                    }
                }
            })
            .collect();
    }

    // OpenAI Responses API shape: `input` is a string or an array of items.
    match body.get("input") {
        Some(Value::String(input)) => vec![NormalizedMessage {
            role: "user".to_string(),
            text: input.clone(),
        }],
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item.as_object() {
                None => NormalizedMessage {
                    role: "user".to_string(),
                    text: match item {
                        Value::String(s) => s.clone(),
                        other => canonical_json(other),
                    },
                },
                Some(obj) => {
                    let role = obj
                        .get("role")
                        .and_then(|v| v.as_str())
                        .or_else(|| obj.get("type").and_then(|v| v.as_str()))
                        .unwrap_or("user")
                        .to_string();
                    let text = match obj.get("content") {
                        Some(v) => extract_content_text(Some(v)),
                        None => block_to_text(item),
                    };
                    NormalizedMessage { role, text }
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Tool calls and their results that belong together: one step of an agent.
#[derive(Default, PartialEq)]
struct ToolStep {
    calls: Vec<Value>,
    results: Vec<String>,
}

impl ToolStep {
    fn call(steps: &mut Vec<ToolStep>, current: &mut ToolStep, name: &str, input: Option<&Value>) {
        if !current.results.is_empty() {
            steps.push(std::mem::take(current));
        }
        current
            .calls
            .push(json!([name, input.cloned().unwrap_or(Value::Null)]));
    }

    fn key(&self) -> String {
        canonical_json(&json!({ "calls": self.calls, "results": self.results }))
    }
}

/// Text the user typed, not a note that the agent added by itself.
fn is_typed_text(block: &serde_json::Map<String, Value>) -> bool {
    if block.get("type").and_then(|v| v.as_str()) != Some("text") {
        return false;
    }
    let text = block.get("text").and_then(|v| v.as_str()).unwrap_or("");
    let text = text.trim();
    !text.is_empty() && !text.starts_with("<system-reminder>")
}

/// The tool steps at the end of the conversation, oldest first. Empty unless the
/// request ends with a tool result; words from the user start over. Ids are left
/// out, so the same call with the same result is the same step.
fn trailing_tool_steps(body: &serde_json::Map<String, Value>) -> Vec<ToolStep> {
    let items = match (body.get("messages"), body.get("input")) {
        (Some(Value::Array(items)), _) | (_, Some(Value::Array(items))) => items,
        _ => return Vec::new(),
    };
    let text = |v: Option<&Value>| v.and_then(|v| v.as_str()).unwrap_or("").to_string();
    let mut steps: Vec<ToolStep> = Vec::new();
    let mut current = ToolStep::default();

    for item in items.iter().filter_map(|item| item.as_object()) {
        let role = text(item.get("role"));
        let kind = text(item.get("type"));
        if role == "tool" || kind.ends_with("_call_output") {
            let result = non_null(item.get("content")).or_else(|| item.get("output"));
            current.results.push(extract_content_text(result));
            continue;
        }
        if kind.ends_with("_call") {
            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or(&kind);
            let input = ["arguments", "input", "action"]
                .iter()
                .find_map(|key| non_null(item.get(*key)));
            ToolStep::call(&mut steps, &mut current, name, input);
            continue;
        }
        let blocks: Vec<&serde_json::Map<String, Value>> = match item.get("content") {
            Some(Value::Array(blocks)) => blocks.iter().filter_map(|b| b.as_object()).collect(),
            _ => Vec::new(),
        };
        let mut has_result = false;
        for block in &blocks {
            if text(block.get("type")) == "tool_result" {
                has_result = true;
                current
                    .results
                    .push(extract_content_text(block.get("content")));
            }
        }
        if role == "user" && !has_result {
            steps.clear();
            current = ToolStep::default();
            continue;
        }
        // Claude Code puts what the user typed after a stop next to the last tool result.
        if role == "user" && blocks.iter().any(|block| is_typed_text(block)) {
            steps.clear();
        }
        for block in &blocks {
            if text(block.get("type")) == "tool_use" {
                let name = text(block.get("name"));
                ToolStep::call(&mut steps, &mut current, &name, block.get("input"));
            }
        }
        if let Some(Value::Array(calls)) = item.get("tool_calls") {
            for function in calls.iter().filter_map(|call| call.get("function")) {
                let name = text(function.get("name"));
                ToolStep::call(&mut steps, &mut current, &name, function.get("arguments"));
            }
        }
    }
    if current.results.is_empty() {
        return Vec::new();
    }
    steps.push(current);
    steps
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestFeatures {
    pub model: String,
    pub stream: bool,
    /// sha256 of the canonical request body — identical requests share this hash.
    pub request_hash: String,
    /// sha256 of the last tool call plus its result, else of the last message; null for tiny messages.
    pub step_hash: Option<String>,
    /// How many times in a row the conversation ends with that same tool call and result (0: no tool result).
    pub step_run: u64,
    /// sha256 of the reusable prefix: model + system + tools + every message except the last one.
    pub prefix_hash: String,
    /// Estimated tokens of the system prompt plus tool schemas.
    pub system_tokens: u64,
    /// Estimated tokens of all messages.
    pub message_tokens: u64,
    /// Estimated tokens that are identical across consecutive turns (system + tools + prior messages).
    pub prefix_tokens: u64,
    /// Estimated total prompt tokens (system + tools + messages).
    pub prompt_tokens: u64,
    pub max_output_tokens: Option<u64>,
    /// Prompt-only preflight cost estimate (what the projected budget check uses).
    #[serde(serialize_with = "ser_js_f64")]
    pub estimated_input_cost_usd: f64,
    /// Prompt + max_tokens ceiling, when the request declares max_tokens.
    #[serde(serialize_with = "ser_js_opt_f64")]
    pub estimated_max_cost_usd: Option<f64>,
}

fn normalize_step_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Estimated tokens of each message, with images counted by their size.
fn message_tokens_of(record: &serde_json::Map<String, Value>) -> Vec<u64> {
    let mut images: Vec<u64> = Vec::new();
    let mut texts = serde_json::Map::new();
    for key in ["messages", "input"] {
        match record.get(key) {
            Some(Value::Array(items)) => {
                let (items, tokens): (Vec<Value>, _) = items.iter().map(without_images).unzip();
                texts.insert(key.to_string(), Value::Array(items));
                images = tokens;
                break; // `messages` wins, as in `extract_messages`
            }
            Some(other) => {
                texts.insert(key.to_string(), other.clone());
            }
            None => {}
        }
    }
    extract_messages(&texts)
        .iter()
        .enumerate()
        .map(|(i, m)| {
            estimate_tokens(&format!("{}: {}", m.role, m.text))
                + MESSAGE_OVERHEAD_TOKENS
                + images.get(i).unwrap_or(&0)
        })
        .collect()
}

pub fn extract_request_features(body: &Value, config: &CtxraConfig) -> RequestFeatures {
    let empty = serde_json::Map::new();
    let record = body.as_object().unwrap_or(&empty);

    let model = record
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();

    let system_raw = record.get("system").cloned().unwrap_or(Value::Null);
    let tools_raw = record.get("tools").cloned().unwrap_or(Value::Null);
    let messages_raw = non_null(record.get("messages"))
        .or_else(|| non_null(record.get("input")))
        .cloned()
        .unwrap_or(Value::Null);

    let system_text = if system_raw.is_null() {
        String::new()
    } else if let Value::String(s) = &system_raw {
        s.clone()
    } else {
        extract_content_text(Some(&system_raw))
    };
    let tools_text = if tools_raw.is_null() {
        String::new()
    } else {
        canonical_json(&tools_raw)
    };
    let system_tokens = estimate_tokens(&system_text) + estimate_tokens(&tools_text);

    let messages = extract_messages(record);
    let message_token_list = message_tokens_of(record);
    let message_tokens: u64 = message_token_list.iter().sum();

    let last_index: i64 = messages.len() as i64 - 1;
    let prior_message_tokens: u64 = if last_index > 0 {
        message_token_list[..last_index as usize].iter().sum()
    } else {
        0
    };
    let prefix_tokens = system_tokens + prior_message_tokens;
    let prompt_tokens = system_tokens + message_tokens;

    let mut step_hash: Option<String> = None;
    let mut step_run: u64 = 0;
    let tool_steps = trailing_tool_steps(record);
    if let Some(last_step) = tool_steps.last() {
        step_hash = Some(sha256_hex(&format!(
            "step:{}:tool:{}",
            model,
            last_step.key()
        )));
        step_run = tool_steps
            .iter()
            .rev()
            .take_while(|step| *step == last_step)
            .count() as u64;
    } else if last_index >= 0 {
        if let Some(last_message) = messages.get(last_index as usize) {
            let normalized_step = normalize_step_text(&last_message.text);
            if normalized_step.encode_utf16().count() >= config.loop_guard.min_step_chars as usize {
                step_hash = Some(sha256_hex(&format!(
                    "step:{}:{}:{}",
                    model, last_message.role, normalized_step
                )));
            }
        }
    }

    let empty_obj = Value::Object(serde_json::Map::new());
    let record_value = if body.is_object() { body } else { &empty_obj };
    let request_hash = sha256_hex(&format!("req:{}", canonical_json(record_value)));

    let prefix_messages = if messages_raw.is_null() {
        Value::Null
    } else if let Value::Array(arr) = &messages_raw {
        let keep = arr.len().saturating_sub(1);
        Value::Array(arr[..keep].to_vec())
    } else {
        Value::Null
    };
    let mut prefix_obj = serde_json::Map::new();
    prefix_obj.insert("model".to_string(), Value::String(model.clone()));
    prefix_obj.insert("system".to_string(), system_raw.clone());
    prefix_obj.insert("tools".to_string(), tools_raw.clone());
    prefix_obj.insert("messages".to_string(), prefix_messages);
    let prefix_hash = sha256_hex(&format!(
        "prefix:{}",
        canonical_json(&Value::Object(prefix_obj))
    ));

    let max_out_raw = non_null(record.get("max_tokens"))
        .or_else(|| non_null(record.get("max_completion_tokens")))
        .or_else(|| non_null(record.get("max_output_tokens")));
    let max_output_tokens = match max_out_raw {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| f.floor() as u64),
        _ => None,
    };

    let resolved = resolve_price(config, &model);
    let estimated_input_cost_usd = compute_cost_usd(&resolved.price, prompt_tokens, 0, 0, 0);
    let estimated_max_cost_usd = max_output_tokens
        .map(|max_out| compute_cost_usd(&resolved.price, prompt_tokens, max_out, 0, 0));

    RequestFeatures {
        model,
        stream: matches!(record.get("stream"), Some(Value::Bool(true))),
        request_hash,
        step_hash,
        step_run,
        prefix_hash,
        system_tokens,
        message_tokens,
        prefix_tokens,
        prompt_tokens,
        max_output_tokens,
        estimated_input_cost_usd,
        estimated_max_cost_usd,
    }
}

/* -------------------------------------------------------------------------- */
/*                                  verdicts                                  */
/* -------------------------------------------------------------------------- */

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopCheck {
    pub action: Action,
    pub kind: Option<String>,
    /// Highest repeat count observed (including the current request).
    pub repeats: u64,
    pub request_repeats: u64,
    pub step_repeats: u64,
    pub request_hash: String,
    pub step_hash: Option<String>,
    pub warn_threshold: u64,
    pub block_threshold: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetUsage {
    pub day_key: String,
    pub month_key: String,
    #[serde(serialize_with = "ser_js_f64")]
    pub day_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub day_cost_usd: f64,
    pub day_requests: u64,
    #[serde(serialize_with = "ser_js_f64")]
    pub month_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub month_cost_usd: f64,
    pub month_requests: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetRatios {
    #[serde(serialize_with = "ser_js_f64")]
    pub daily_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub monthly_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub daily_usd: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub monthly_usd: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Projection {
    #[serde(serialize_with = "ser_js_f64")]
    pub tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cost_usd: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetCheck {
    pub action: Action,
    pub reasons: Vec<DecisionReason>,
    pub usage: BudgetUsage,
    pub projected: Option<Projection>,
    pub caps: BudgetCaps,
    pub ratios: BudgetRatios,
}

/// Who sent a request, from the ids agents put in their request headers. Never derived from the prompt.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Caller {
    pub session_id: Option<String>,
    /// Subagent id; `None` for the session's main agent.
    pub agent_id: Option<String>,
}

/// An id as agents send it (a UUID or a short name). Anything else is dropped, so free text cannot reach the ledger.
pub fn clean_id(value: Option<&str>) -> Option<String> {
    value
        .filter(|id| (1..=128).contains(&id.len()))
        .filter(|id| {
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:@-".contains(&b))
        })
        .map(str::to_string)
}

/// Whether the prompt cache of the session behind a request has expired, and what that costs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdleCheck {
    pub action: Action,
    pub idle_ms: i64,
    pub ttl_ms: i64,
    /// Tokens that have to be written to the cache again.
    pub tokens: u64,
    /// What writing them costs on top of reading them from the cache; 0 when there is nothing to report.
    #[serde(serialize_with = "ser_js_f64")]
    pub extra_usd: f64,
    /// The packet drafted for this return, if there is one.
    pub handoff_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightResult {
    pub caller: Caller,
    pub action: Action,
    pub reasons: Vec<DecisionReason>,
    pub features: RequestFeatures,
    #[serde(rename = "loop")]
    pub loop_check: LoopCheck,
    pub idle: IdleCheck,
    /// Set when this session's first message carries a packet that was drafted for an idle session.
    pub from_handoff_id: Option<String>,
    pub budget: BudgetCheck,
    pub now: i64,
}

#[derive(Clone, Debug, Default)]
pub struct RecordOptions {
    /// Raw provider usage object (normalized internally) for completed requests.
    pub usage: Option<Value>,
    /// Already-normalized usage (e.g. merged from an SSE stream); wins over `usage`, and is charged on errors too.
    pub normalized_usage: Option<NormalizedUsage>,
    /// Output size estimated from the response; used when the provider reported no usage.
    pub output_tokens_est: u64,
    /// true when `normalized_usage` contains an estimate.
    pub usage_estimated: bool,
    pub outcome: RecordOutcome,
    pub http_status: Option<u16>,
    pub now: Option<i64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRecord {
    pub ts: String,
    pub day_key: String,
    pub month_key: String,
    pub model: String,
    /// `None` when the client sent no session id.
    pub session_id: Option<String>,
    /// `None` for the session's main agent.
    pub agent_id: Option<String>,
    pub outcome: RecordOutcome,
    pub action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(serialize_with = "ser_js_f64")]
    pub tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub input_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub output_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cache_read_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cache_creation_tokens: f64,
    /// The part of `cache_creation_tokens` written with the 1-hour TTL.
    #[serde(rename = "cacheCreation1hTokens", serialize_with = "ser_js_f64")]
    pub cache_creation_1h_tokens: f64,
    pub cache_reported: bool,
    /// true when the provider did not report (all of) the usage and Ctxra estimated it.
    pub usage_estimated: bool,
    #[serde(serialize_with = "ser_js_f64")]
    pub cost_usd: f64,
    #[serde(serialize_with = "ser_js_opt_f64")]
    pub cache_hit_ratio: Option<f64>,
    pub loop_action: Action,
    #[serde(serialize_with = "ser_js_f64")]
    pub loop_repeats: f64,
    pub idle_action: Action,
    /// Estimated extra cost of continuing after the cache expired; 0 when it had not.
    #[serde(serialize_with = "ser_js_f64")]
    pub idle_extra_usd: f64,
    /// How long the session was idle before this late request; 0 when its cache had not expired.
    #[serde(serialize_with = "ser_js_f64")]
    pub idle_ms: f64,
    /// Estimated tokens that continuing writes to the cache again.
    #[serde(serialize_with = "ser_js_f64")]
    pub idle_tokens: f64,
    /// The packet drafted for this return. On a request that was not blocked, the user continued anyway.
    pub handoff_id: Option<String>,
    /// The drafted packet this session started from; on its first request only.
    pub from_handoff_id: Option<String>,
    pub duplicate_prefix: bool,
    #[serde(serialize_with = "ser_js_f64")]
    pub prefix_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub prompt_tokens_est: f64,
    pub request_hash: String,
    pub prefix_hash: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    pub requests: u64,
    #[serde(serialize_with = "ser_js_f64")]
    pub tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cost_usd: f64,
}

impl ModelUsage {
    fn add(&mut self, record: &UsageRecord) {
        self.requests += 1;
        self.tokens += record.tokens;
        self.cost_usd += record.cost_usd;
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsage {
    #[serde(flatten)]
    pub total: ModelUsage,
    pub first_at: String,
    pub last_at: String,
    /// The same totals split by subagent id; `main` is the session's own agent.
    pub agents: BTreeMap<String, ModelUsage>,
}

/// A session whose cache expired in the last day, or is about to.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdleSession {
    pub session_id: String,
    /// `None` for the session's main agent.
    pub agent_id: Option<String>,
    pub model: String,
    pub last_at: String,
    pub ttl_minutes: i64,
    /// Minutes until the cache is gone; 0 when it already is.
    pub expires_in_minutes: i64,
    pub tokens: u64,
    #[serde(serialize_with = "ser_js_f64")]
    pub extra_usd: f64,
}

/// `extra_usd` is an estimate for the requests that went through after the cache expired.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdleSnapshot {
    pub warned: u64,
    pub paused: u64,
    #[serde(serialize_with = "ser_js_f64")]
    pub extra_usd: f64,
    pub sessions: Vec<IdleSession>,
}

/// Session key for requests that carried no session id.
pub const NO_SESSION: &str = "unattributed";
pub const MAIN_AGENT: &str = "main";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestStats {
    pub total: u64,
    pub completed: u64,
    pub blocked: u64,
    pub errors: u64,
    pub warned: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokensSnapshot {
    #[serde(serialize_with = "ser_js_f64")]
    pub input: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub output: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cache_read: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cache_creation: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub total: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheSnapshot {
    pub reported: bool,
    pub reported_requests: u64,
    #[serde(serialize_with = "ser_js_opt_f64")]
    pub hit_ratio: Option<f64>,
    #[serde(serialize_with = "ser_js_f64")]
    pub read_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub creation_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub estimated_hit_ratio: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub estimated_read_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub estimated_creation_tokens: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateContext {
    #[serde(serialize_with = "ser_js_f64")]
    pub prefix_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub duplicate_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub duplicate_ratio: f64,
    pub repeated_requests: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopsSnapshot {
    pub detected: u64,
    pub warned: u64,
    pub blocked: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotBudget {
    pub action: Action,
    pub reasons: Vec<DecisionReason>,
    pub usage: BudgetUsage,
    pub caps: BudgetCaps,
    pub ratios: BudgetRatios,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PricingSnapshot {
    pub note: String,
    pub models: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinOpsSnapshot {
    pub service: String,
    pub version: String,
    pub now: String,
    pub request_stats: RequestStats,
    pub tokens: TokensSnapshot,
    #[serde(serialize_with = "ser_js_f64")]
    pub cost_usd: f64,
    pub cache: CacheSnapshot,
    pub duplicate_context: DuplicateContext,
    pub loops: LoopsSnapshot,
    /// Absent from older proxies.
    #[serde(default)]
    pub idle: Option<IdleSnapshot>,
    pub budget: SnapshotBudget,
    pub by_model: BTreeMap<String, ModelUsage>,
    /// Adds up to the overall totals. Absent from older proxies.
    #[serde(default)]
    pub by_session: BTreeMap<String, SessionUsage>,
    pub pricing: PricingSnapshot,
}

/* -------------------------------------------------------------------------- */
/*                                   state                                    */
/* -------------------------------------------------------------------------- */

#[derive(Clone)]
struct LoopEntry {
    at: i64,
    caller: Caller,
    request_hash: String,
    step_hash: Option<String>,
}

/// What a session's agent last had in the prompt cache.
#[derive(Clone)]
struct CachedContext {
    at: i64,
    ttl_ms: i64,
    tokens: u64,
    /// Ctxra's own estimate for that prompt, to compare the next prompt with.
    prompt_tokens_est: f64,
    /// The user was already asked once since the cache expired.
    paused: bool,
    /// The packet drafted since the cache expired.
    handoff_id: Option<String>,
}

/// Session, subagent and model: caches belong to one model, and subagents have their own.
type ContextKey = (String, Option<String>, String);

#[derive(Clone)]
struct Bucket {
    key: String,
    tokens: f64,
    cost_usd: f64,
    requests: u64,
}

#[derive(Clone, Default)]
struct Totals {
    requests: u64,
    completed: u64,
    blocked: u64,
    errors: u64,
    warned: u64,
    input_tokens: f64,
    output_tokens: f64,
    cache_read_tokens: f64,
    cache_creation_tokens: f64,
    tokens: f64,
    cost_usd: f64,
    reported_cache_requests: u64,
    reported_prompt_tokens: f64,
    reported_cache_read_tokens: f64,
    reported_cache_creation_tokens: f64,
    estimated_cache_read_tokens: f64,
    estimated_cache_creation_tokens: f64,
    prefix_tokens: f64,
    duplicate_context_tokens: f64,
    repeated_prefix_requests: u64,
    loops_detected: u64,
    loops_warned: u64,
    loops_blocked: u64,
    idle_warned: u64,
    idle_paused: u64,
    idle_extra_usd: f64,
}

const MINUTE_MS: i64 = 60_000;
const CACHE_TTL_5M_MS: i64 = 5 * MINUTE_MS;
const CACHE_TTL_1H_MS: i64 = 60 * MINUTE_MS;
const IDLE_SESSION_SHOWN_MS: i64 = 24 * CACHE_TTL_1H_MS;
const MAX_OPEN_HANDOFFS: usize = 20;
const PREFIX_TTL_MS: i64 = 30 * 60_000;
const MAX_SEEN_PREFIXES: usize = 1000;

/// Insertion-ordered map of prefixHash → last seen timestamp (oldest first).
#[derive(Default)]
struct PrefixMap {
    map: HashMap<String, (i64, u64)>,
    order: VecDeque<(String, u64)>,
    seq: u64,
}

impl PrefixMap {
    fn get(&self, key: &str) -> Option<i64> {
        self.map.get(key).map(|(ts, _)| *ts)
    }

    fn touch(&mut self, key: String, ts: i64) {
        self.seq += 1;
        self.map.insert(key.clone(), (ts, self.seq));
        self.order.push_back((key, self.seq));
        while self.map.len() > MAX_SEEN_PREFIXES {
            match self.order.pop_front() {
                Some((k, seq)) => {
                    if self.map.get(&k).map_or(false, |(_, s)| *s == seq) {
                        self.map.remove(&k);
                    }
                }
                None => break,
            }
        }
    }
}

struct EngineState {
    day: Bucket,
    month: Bucket,
    totals: Totals,
    by_model: BTreeMap<String, ModelUsage>,
    by_session: BTreeMap<String, SessionUsage>,
    loop_window: VecDeque<LoopEntry>,
    cached_contexts: BTreeMap<ContextKey, CachedContext>,
    seen_prefixes: PrefixMap,
    /// Drafted packets that no session has started from yet, with the session each came from.
    open_handoffs: VecDeque<(String, String)>,
}

pub struct FinOpsEngine {
    pub config: CtxraConfig,
    pub data_dir: PathBuf,
    pub ledger_path: PathBuf,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    persist: bool,
    on_error: Arc<dyn Fn(&str, &str) + Send + Sync>,
    state: Mutex<EngineState>,
}

pub struct FinOpsEngineOptions {
    pub config: CtxraConfig,
    /// Base for resolving relative dataDir / ledgerFile paths (default: current dir).
    pub cwd: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub ledger_file: Option<PathBuf>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    /// Set false to keep everything in memory (useful for `ctxra metrics` on a ledger).
    pub persist: Option<bool>,
    pub on_error: Option<Arc<dyn Fn(&str, &str) + Send + Sync>>,
}

fn resolve_from(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn context_key(caller: &Caller, model: &str) -> Option<ContextKey> {
    let session_id = caller.session_id.clone()?;
    Some((session_id, caller.agent_id.clone(), model.to_string()))
}

/// The drafted packet in the first message of another session. Later messages can quote any packet.
fn find_handoff(
    open: &VecDeque<(String, String)>,
    body: &Value,
    caller: &Caller,
) -> Option<String> {
    let session_id = caller.session_id.as_ref()?;
    if open.is_empty() || caller.agent_id.is_some() {
        return None;
    }
    let messages = body.get("messages").or_else(|| body.get("input"))?;
    let first = match messages {
        Value::Array(list) => list.first()?.to_string(),
        other => other.to_string(),
    };
    open.iter()
        .find(|(id, from)| from != session_id && first.contains(id.as_str()))
        .map(|(id, _)| id.clone())
}

/// Keeps the packets a new session may start from, also when they are read back from the ledger.
fn track_handoff(st: &mut EngineState, record: &UsageRecord) {
    if let Some(used) = &record.from_handoff_id {
        st.open_handoffs.retain(|(id, _)| id != used);
    }
    let (Some(id), Some(session_id), RecordOutcome::Blocked) =
        (&record.handoff_id, &record.session_id, record.outcome)
    else {
        return;
    };
    st.open_handoffs.retain(|(open, _)| open != id);
    st.open_handoffs.push_back((id.clone(), session_id.clone()));
    if st.open_handoffs.len() > MAX_OPEN_HANDOFFS {
        st.open_handoffs.pop_front();
    }
    let key = (
        session_id.clone(),
        record.agent_id.clone(),
        record.model.clone(),
    );
    if let Some(context) = st.cached_contexts.get_mut(&key) {
        context.handoff_id = Some(id.clone());
    }
}

impl FinOpsEngine {
    pub fn new(config: CtxraConfig, cwd: impl Into<PathBuf>) -> Self {
        FinOpsEngine::with_options(FinOpsEngineOptions {
            config,
            cwd: Some(cwd.into()),
            data_dir: None,
            ledger_file: None,
            now: None,
            persist: None,
            on_error: None,
        })
    }

    pub fn with_clock(
        config: CtxraConfig,
        cwd: impl Into<PathBuf>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        FinOpsEngine::with_options(FinOpsEngineOptions {
            config,
            cwd: Some(cwd.into()),
            data_dir: None,
            ledger_file: None,
            now: Some(now),
            persist: None,
            on_error: None,
        })
    }

    pub fn with_options(options: FinOpsEngineOptions) -> Self {
        let config = options.config;
        let cwd = options
            .cwd
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let data_dir = match &options.data_dir {
            Some(d) => resolve_from(&cwd, d),
            None => resolve_from(&cwd, Path::new(&config.data_dir)),
        };
        let ledger_path = match &options.ledger_file {
            Some(f) => resolve_from(&cwd, f),
            None => data_dir.join("usage.jsonl"),
        };
        let clock: Arc<dyn Fn() -> i64 + Send + Sync> =
            options.now.unwrap_or_else(|| Arc::new(now_ms));
        let on_error: Arc<dyn Fn(&str, &str) + Send + Sync> =
            options.on_error.unwrap_or_else(|| Arc::new(|_, _| {}));

        let now_ts = clock();
        let state = EngineState {
            day: Bucket {
                key: day_key_of(now_ts),
                tokens: 0.0,
                cost_usd: 0.0,
                requests: 0,
            },
            month: Bucket {
                key: month_key_of(now_ts),
                tokens: 0.0,
                cost_usd: 0.0,
                requests: 0,
            },
            totals: Totals::default(),
            by_model: BTreeMap::new(),
            by_session: BTreeMap::new(),
            loop_window: VecDeque::new(),
            cached_contexts: BTreeMap::new(),
            seen_prefixes: PrefixMap::default(),
            open_handoffs: VecDeque::new(),
        };

        let engine = FinOpsEngine {
            config,
            data_dir,
            ledger_path,
            clock,
            persist: options.persist.unwrap_or(true),
            on_error,
            state: Mutex::new(state),
        };
        engine.load_ledger();
        engine
    }

    /* ----------------------------- preflight ----------------------------- */

    /// Evaluate a request before it is sent upstream: updates the loop window,
    /// projects usage against the budget caps, and returns allow / warn / block
    /// with human-readable reasons.
    pub fn preflight(&self, body: &Value) -> PreflightResult {
        self.preflight_from(body, Caller::default())
    }

    /// `preflight` for a request whose sender is known.
    pub fn preflight_from(&self, body: &Value, caller: Caller) -> PreflightResult {
        let now = (self.clock)();
        let mut st = self.state.lock().unwrap();
        self.roll_periods(&mut st, now);

        let features = extract_request_features(body, &self.config);
        let loop_check = self.check_loop(&mut st, &features, &caller, now);
        let idle = self.check_idle(&st, &features, &caller, now);
        let budget = self.evaluate_budget(
            &st,
            Some(Projection {
                tokens: features.prompt_tokens as f64,
                cost_usd: features.estimated_input_cost_usd,
            }),
        );

        let mut reasons: Vec<DecisionReason> = Vec::new();
        if loop_check.action != Action::Allow {
            if let Some(kind) = &loop_check.kind {
                let noun = if kind == "step" {
                    "tool call / step"
                } else {
                    "request"
                };
                let action = loop_check.action;
                reasons.push(DecisionReason {
                    code: if kind == "step" { "loop_step_repeat" } else { "loop_request_repeat" }.to_string(),
                    action,
                    message: if action == Action::Block {
                        format!(
                            "Identical {} repeated {} times within the loop window — blocked to stop a runaway loop",
                            noun, loop_check.repeats
                        )
                    } else {
                        format!(
                            "Identical {} repeated {} times within the loop window",
                            noun, loop_check.repeats
                        )
                    },
                });
            }
        }
        if idle.action != Action::Allow {
            reasons.push(DecisionReason {
                code: "cache_expired".to_string(),
                action: idle.action,
                message: format!(
                    "this session was idle for {} min and its {}-min prompt cache has expired; continuing writes about {} tokens again, about ${:.2} extra",
                    idle.idle_ms / MINUTE_MS,
                    idle.ttl_ms / MINUTE_MS,
                    idle.tokens,
                    idle.extra_usd
                ),
            });
        }
        reasons.extend(budget.reasons.iter().cloned());

        let action = if reasons.iter().any(|r| r.action == Action::Block) {
            Action::Block
        } else if reasons.iter().any(|r| r.action == Action::Warn) {
            Action::Warn
        } else {
            Action::Allow
        };

        // Asked once: the next request of this session goes through, unless something else blocked this one.
        let other_block = reasons
            .iter()
            .any(|r| r.action == Action::Block && r.code != "cache_expired");
        if idle.action == Action::Block && !other_block {
            if let Some(context) = context_key(&caller, &features.model)
                .and_then(|key| st.cached_contexts.get_mut(&key))
            {
                context.paused = true;
            }
        }

        let from_handoff_id = find_handoff(&st.open_handoffs, body, &caller);
        PreflightResult {
            caller,
            action,
            reasons,
            features,
            loop_check,
            idle,
            from_handoff_id,
            budget,
            now,
        }
    }

    /// Notes the packet that was drafted for a paused request, so the request and its repeats are
    /// recorded with it.
    pub fn attach_handoff(&self, decision: &mut PreflightResult, handoff_id: &str) {
        decision.idle.handoff_id = Some(handoff_id.to_string());
        let mut st = self.state.lock().unwrap();
        if let Some(context) = context_key(&decision.caller, &decision.features.model)
            .and_then(|key| st.cached_contexts.get_mut(&key))
        {
            context.handoff_id = Some(handoff_id.to_string());
        }
    }

    /// What it costs extra to write `tokens` to the cache again instead of reading them.
    fn rewrite_extra_usd(&self, model: &str, ttl_ms: i64, tokens: u64) -> f64 {
        let price = resolve_price(&self.config, model).price;
        let write = NormalizedUsage {
            cache_creation_tokens: tokens,
            cache_creation_1h_tokens: if ttl_ms == CACHE_TTL_1H_MS { tokens } else { 0 },
            ..NormalizedUsage::zero()
        };
        let read = NormalizedUsage {
            cache_read_tokens: tokens,
            ..NormalizedUsage::zero()
        };
        compute_cost_usd_for(&price, &write) - compute_cost_usd_for(&price, &read)
    }

    fn check_idle(
        &self,
        st: &EngineState,
        features: &RequestFeatures,
        caller: &Caller,
        now: i64,
    ) -> IdleCheck {
        let cfg = &self.config.idle_guard;
        let none = IdleCheck {
            action: Action::Allow,
            idle_ms: 0,
            ttl_ms: 0,
            tokens: 0,
            extra_usd: 0.0,
            handoff_id: None,
        };
        let context = context_key(caller, &features.model)
            .filter(|_| cfg.enabled)
            .and_then(|key| st.cached_contexts.get(&key))
            .filter(|context| now - context.at > context.ttl_ms);
        let Some(context) = context else {
            return none;
        };

        // A compacted or cleared session no longer sends all of its old context.
        let kept = if context.prompt_tokens_est > 0.0 {
            (features.prompt_tokens as f64 / context.prompt_tokens_est).min(1.0)
        } else {
            1.0
        };
        let tokens = (context.tokens as f64 * kept).floor() as u64;
        let extra_usd = self.rewrite_extra_usd(&features.model, context.ttl_ms, tokens);
        if extra_usd < cfg.min_extra_usd {
            return none;
        }
        IdleCheck {
            action: if (cfg.pause_on_expired || cfg.auto_handoff) && !context.paused {
                Action::Block
            } else {
                Action::Warn
            },
            idle_ms: now - context.at,
            ttl_ms: context.ttl_ms,
            tokens,
            extra_usd,
            handoff_id: context.handoff_id.clone(),
        }
    }

    /// Sessions the user may want to hand off before (or instead of) coming back to them.
    fn idle_sessions(&self, st: &EngineState, now: i64) -> Vec<IdleSession> {
        let cfg = &self.config.idle_guard;
        let mut found: Vec<IdleSession> = Vec::new();
        if !cfg.enabled {
            return found;
        }
        for ((session_id, agent_id, model), context) in &st.cached_contexts {
            let idle_ms = now - context.at;
            let shown_from = (cfg.warn_after_minutes * MINUTE_MS as f64).min(context.ttl_ms as f64);
            if (idle_ms as f64) < shown_from || idle_ms > IDLE_SESSION_SHOWN_MS {
                continue;
            }
            let extra_usd = self.rewrite_extra_usd(model, context.ttl_ms, context.tokens);
            if extra_usd < cfg.min_extra_usd {
                continue;
            }
            let left_ms = (context.ttl_ms - idle_ms).max(0);
            found.push(IdleSession {
                session_id: session_id.clone(),
                agent_id: agent_id.clone(),
                model: model.clone(),
                last_at: iso_string(context.at),
                ttl_minutes: context.ttl_ms / MINUTE_MS,
                expires_in_minutes: (left_ms + MINUTE_MS - 1) / MINUTE_MS,
                tokens: context.tokens,
                extra_usd,
            });
        }
        found.sort_by(|a, b| b.last_at.cmp(&a.last_at));
        found
    }

    /// Remembers what the provider said is in the cache. Only Anthropic reports it with a known lifetime.
    fn track_context(&self, st: &mut EngineState, record: &UsageRecord) {
        let tokens = (record.cache_read_tokens + record.cache_creation_tokens) as u64;
        if tokens == 0 || !record.model.to_lowercase().contains("claude") {
            return;
        }
        let Some(session_id) = record.session_id.clone() else {
            return;
        };
        let key = (session_id, record.agent_id.clone(), record.model.clone());
        let ttl_ms = if record.cache_creation_1h_tokens > 0.0 {
            CACHE_TTL_1H_MS
        } else if record.cache_read_tokens == 0.0 {
            CACHE_TTL_5M_MS
        } else if let Some(context) = st.cached_contexts.get(&key) {
            context.ttl_ms
        } else if record.cache_creation_tokens > 0.0 {
            CACHE_TTL_5M_MS
        } else {
            CACHE_TTL_1H_MS
        };
        let context = CachedContext {
            at: parse_iso_ms(&record.ts).unwrap_or(0),
            ttl_ms,
            tokens,
            prompt_tokens_est: record.prompt_tokens_est,
            paused: false,
            handoff_id: None,
        };
        st.cached_contexts.insert(key, context);
    }

    fn check_loop(
        &self,
        st: &mut EngineState,
        features: &RequestFeatures,
        caller: &Caller,
        now: i64,
    ) -> LoopCheck {
        let cfg = &self.config.loop_guard;
        let base = LoopCheck {
            action: Action::Allow,
            kind: None,
            repeats: 1,
            request_repeats: 1,
            step_repeats: 0,
            request_hash: features.request_hash.clone(),
            step_hash: features.step_hash.clone(),
            warn_threshold: cfg.repeat_threshold,
            block_threshold: cfg.block_threshold,
        };
        if !cfg.enabled {
            return base;
        }

        let ttl = cfg.ttl_ms;
        st.loop_window
            .retain(|entry| (now - entry.at) as f64 <= ttl);
        let window_size = cfg.window_size as usize;
        while st.loop_window.len() > window_size {
            st.loop_window.pop_front();
        }

        let mut request_matches: u64 = 0;
        let mut step_matches: u64 = 0;
        for entry in &st.loop_window {
            // Parallel sessions and subagents often start with the same request; only one agent repeating itself is a loop.
            if entry.caller != *caller {
                continue;
            }
            if entry.request_hash == features.request_hash {
                request_matches += 1;
            }
            if let Some(step_hash) = &features.step_hash {
                if entry.step_hash.as_deref() == Some(step_hash.as_str()) {
                    step_matches += 1;
                }
            }
        }
        let request_repeats = request_matches + 1;
        let step_repeats = if features.step_hash.is_none() {
            0
        } else {
            (step_matches + 1).max(features.step_run)
        };

        st.loop_window.push_back(LoopEntry {
            at: now,
            caller: caller.clone(),
            request_hash: features.request_hash.clone(),
            step_hash: features.step_hash.clone(),
        });
        while st.loop_window.len() > window_size {
            st.loop_window.pop_front();
        }

        let mut kind: Option<String> = None;
        let mut repeats: u64 = 1;
        if request_repeats >= cfg.repeat_threshold || step_repeats >= cfg.repeat_threshold {
            kind = Some(
                if step_repeats > request_repeats {
                    "step"
                } else {
                    "request"
                }
                .to_string(),
            );
            repeats = request_repeats.max(step_repeats);
        }

        // A step seen again after other work is normal (re-running the tests), so it only warns.
        // Blocking needs the same request, or the same tool call and result several times in a row.
        let action = if request_repeats.max(features.step_run) >= cfg.block_threshold {
            Action::Block
        } else if repeats >= cfg.repeat_threshold {
            Action::Warn
        } else {
            Action::Allow
        };

        LoopCheck {
            action,
            kind,
            repeats,
            request_repeats,
            step_repeats,
            ..base
        }
    }

    fn evaluate_budget(&self, st: &EngineState, projected: Option<Projection>) -> BudgetCheck {
        let caps = &self.config.budgets;
        let proj_tokens = projected.as_ref().map_or(0.0, |p| p.tokens);
        let proj_cost = projected.as_ref().map_or(0.0, |p| p.cost_usd);

        let day_tokens = st.day.tokens + proj_tokens;
        let month_tokens = st.month.tokens + proj_tokens;
        let day_usd = st.day.cost_usd + proj_cost;
        let month_usd = st.month.cost_usd + proj_cost;

        let ratio_of = |used: f64, cap: f64| -> f64 {
            if cap <= 0.0 {
                if used > 0.0 {
                    f64::INFINITY
                } else {
                    0.0
                }
            } else {
                used / cap
            }
        };

        let ratios = BudgetRatios {
            daily_tokens: ratio_of(day_tokens, caps.daily_tokens),
            monthly_tokens: ratio_of(month_tokens, caps.monthly_tokens),
            daily_usd: ratio_of(day_usd, caps.daily_usd),
            monthly_usd: ratio_of(month_usd, caps.monthly_usd),
        };

        struct Dim {
            code: &'static str,
            label: &'static str,
            used: f64,
            cap: f64,
            is_usd: bool,
            ratio: f64,
        }
        let dims = [
            Dim {
                code: "daily_tokens_cap",
                label: "daily token",
                used: day_tokens,
                cap: caps.daily_tokens,
                is_usd: false,
                ratio: ratios.daily_tokens,
            },
            Dim {
                code: "monthly_tokens_cap",
                label: "monthly token",
                used: month_tokens,
                cap: caps.monthly_tokens,
                is_usd: false,
                ratio: ratios.monthly_tokens,
            },
            Dim {
                code: "daily_usd_cap",
                label: "daily USD",
                used: day_usd,
                cap: caps.daily_usd,
                is_usd: true,
                ratio: ratios.daily_usd,
            },
            Dim {
                code: "monthly_usd_cap",
                label: "monthly USD",
                used: month_usd,
                cap: caps.monthly_usd,
                is_usd: true,
                ratio: ratios.monthly_usd,
            },
        ];

        let mut reasons: Vec<DecisionReason> = Vec::new();
        for dim in dims.iter() {
            if dim.used > dim.cap {
                reasons.push(DecisionReason {
                    code: dim.code.to_string(),
                    action: Action::Block,
                    message: format!(
                        "{} cap reached: {} would exceed the {} cap",
                        dim.label,
                        fmt_amount(dim.is_usd, dim.used),
                        fmt_amount(dim.is_usd, dim.cap)
                    ),
                });
            } else if dim.ratio >= caps.warn_ratio {
                reasons.push(DecisionReason {
                    code: dim.code.to_string(),
                    action: Action::Warn,
                    message: format!(
                        "{} budget at {:.0}% ({} / {})",
                        dim.label,
                        dim.ratio * 100.0,
                        fmt_amount(dim.is_usd, dim.used),
                        fmt_amount(dim.is_usd, dim.cap)
                    ),
                });
            }
        }

        let action = if reasons.iter().any(|r| r.action == Action::Block) {
            Action::Block
        } else if reasons.iter().any(|r| r.action == Action::Warn) {
            Action::Warn
        } else {
            Action::Allow
        };

        BudgetCheck {
            action,
            reasons,
            usage: BudgetUsage {
                day_key: st.day.key.clone(),
                month_key: st.month.key.clone(),
                day_tokens: st.day.tokens,
                day_cost_usd: st.day.cost_usd,
                day_requests: st.day.requests,
                month_tokens: st.month.tokens,
                month_cost_usd: st.month.cost_usd,
                month_requests: st.month.requests,
            },
            projected,
            caps: caps.clone(),
            ratios,
        }
    }

    /* ------------------------------- record ------------------------------- */

    /// Record the outcome of a request that went through `preflight`, update the
    /// aggregates, and append one line to the JSONL ledger.
    pub fn record(&self, decision: &PreflightResult, options: RecordOptions) -> UsageRecord {
        let now = options.now.unwrap_or_else(|| (self.clock)());
        let mut st = self.state.lock().unwrap();
        self.roll_periods(&mut st, now);

        let features = &decision.features;
        let price = resolve_price(&self.config, &features.model).price;
        let mut usage_estimated = false;
        let usage = match (&options.normalized_usage, options.outcome) {
            (_, RecordOutcome::Blocked) | (None, RecordOutcome::Error) => NormalizedUsage::zero(),
            (Some(usage), _) => {
                usage_estimated = options.usage_estimated;
                usage.clone()
            }
            (None, RecordOutcome::Completed) => match &options.usage {
                Some(usage) if usage.is_object() => normalize_usage(Some(usage)),
                _ => {
                    usage_estimated = true;
                    NormalizedUsage {
                        input_tokens: features.prompt_tokens,
                        output_tokens: options.output_tokens_est,
                        ..NormalizedUsage::zero()
                    }
                }
            },
        };

        let cost_usd = compute_cost_usd_for(&price, &usage);
        let tokens = usage.input_tokens
            + usage.output_tokens
            + usage.cache_read_tokens
            + usage.cache_creation_tokens;

        let reported_prompt =
            usage.input_tokens + usage.cache_read_tokens + usage.cache_creation_tokens;
        let cache_hit_ratio = if usage.cache_reported && reported_prompt > 0 {
            Some(usage.cache_read_tokens as f64 / reported_prompt as f64)
        } else {
            None
        };

        let mut duplicate_prefix = false;
        let mut prefix_tokens: u64 = 0;
        if options.outcome == RecordOutcome::Completed && features.prefix_tokens > 0 {
            prefix_tokens = features.prefix_tokens;
            let seen_at = st.seen_prefixes.get(&features.prefix_hash);
            duplicate_prefix = seen_at.map_or(false, |at| now - at <= PREFIX_TTL_MS);
            st.seen_prefixes.touch(features.prefix_hash.clone(), now);
        }

        let record = UsageRecord {
            ts: iso_string(now),
            day_key: day_key_of(now),
            month_key: month_key_of(now),
            model: features.model.clone(),
            session_id: decision.caller.session_id.clone(),
            agent_id: decision.caller.agent_id.clone(),
            outcome: options.outcome,
            action: decision.action,
            http_status: options.http_status,
            tokens: tokens as f64,
            input_tokens: usage.input_tokens as f64,
            output_tokens: usage.output_tokens as f64,
            cache_read_tokens: usage.cache_read_tokens as f64,
            cache_creation_tokens: usage.cache_creation_tokens as f64,
            cache_creation_1h_tokens: usage.cache_creation_1h_tokens as f64,
            cache_reported: usage.cache_reported,
            usage_estimated,
            cost_usd: round_to(cost_usd, 10),
            cache_hit_ratio,
            loop_action: decision.loop_check.action,
            loop_repeats: decision.loop_check.repeats as f64,
            idle_action: decision.idle.action,
            idle_extra_usd: round_to(decision.idle.extra_usd, 10),
            idle_ms: decision.idle.idle_ms as f64,
            idle_tokens: decision.idle.tokens as f64,
            handoff_id: decision.idle.handoff_id.clone(),
            from_handoff_id: decision.from_handoff_id.clone(),
            duplicate_prefix,
            prefix_tokens: prefix_tokens as f64,
            prompt_tokens_est: features.prompt_tokens as f64,
            request_hash: features.request_hash.clone(),
            prefix_hash: features.prefix_hash.clone(),
        };

        self.accumulate(&mut st, &record);
        if self.persist {
            self.append_ledger(&record);
        }
        record
    }

    fn accumulate(&self, st: &mut EngineState, record: &UsageRecord) {
        let t = &mut st.totals;
        t.requests += 1;
        match record.outcome {
            RecordOutcome::Blocked => t.blocked += 1,
            RecordOutcome::Error => t.errors += 1,
            RecordOutcome::Completed => t.completed += 1,
        }
        if record.action == Action::Warn && record.outcome != RecordOutcome::Blocked {
            t.warned += 1;
        }

        t.input_tokens += record.input_tokens;
        t.output_tokens += record.output_tokens;
        t.cache_read_tokens += record.cache_read_tokens;
        t.cache_creation_tokens += record.cache_creation_tokens;
        t.tokens += record.tokens;
        t.cost_usd += record.cost_usd;

        if record.cache_reported {
            t.reported_cache_requests += 1;
            t.reported_cache_read_tokens += record.cache_read_tokens;
            t.reported_cache_creation_tokens += record.cache_creation_tokens;
            t.reported_prompt_tokens +=
                record.input_tokens + record.cache_read_tokens + record.cache_creation_tokens;
        }

        if record.prefix_tokens > 0.0 {
            t.prefix_tokens += record.prefix_tokens;
            if record.duplicate_prefix {
                t.duplicate_context_tokens += record.prefix_tokens;
                t.repeated_prefix_requests += 1;
                t.estimated_cache_read_tokens += record.prefix_tokens;
            } else {
                t.estimated_cache_creation_tokens += record.prefix_tokens;
            }
        }

        if record.loop_action == Action::Warn {
            t.loops_detected += 1;
            t.loops_warned += 1;
        } else if record.loop_action == Action::Block {
            t.loops_detected += 1;
            t.loops_blocked += 1;
        }

        if record.outcome == RecordOutcome::Blocked {
            if record.idle_action == Action::Block {
                t.idle_paused += 1;
            }
        } else if record.idle_action == Action::Warn {
            t.idle_warned += 1;
            t.idle_extra_usd += record.idle_extra_usd;
        }
        self.track_context(st, record);
        track_handoff(st, record);

        let capped_tokens = (record.tokens - record.cache_read_tokens).max(0.0);
        if record.day_key == st.day.key {
            st.day.tokens += capped_tokens;
            st.day.cost_usd += record.cost_usd;
            st.day.requests += 1;
        }
        if record.month_key == st.month.key {
            st.month.tokens += capped_tokens;
            st.month.cost_usd += record.cost_usd;
            st.month.requests += 1;
        }

        st.by_model
            .entry(record.model.clone())
            .or_default()
            .add(record);

        let key = |id: &Option<String>, none: &str| id.as_deref().unwrap_or(none).to_string();
        let session = st
            .by_session
            .entry(key(&record.session_id, NO_SESSION))
            .or_insert_with(|| SessionUsage {
                first_at: record.ts.clone(),
                ..Default::default()
            });
        session.total.add(record);
        session.last_at = record.ts.clone();
        session
            .agents
            .entry(key(&record.agent_id, MAIN_AGENT))
            .or_default()
            .add(record);
    }

    fn append_ledger(&self, record: &UsageRecord) {
        let result = (|| -> std::io::Result<()> {
            if let Some(parent) = self.ledger_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.ledger_path)?;
            let line = serde_json::to_string(record).unwrap_or_else(|_| "{}".to_string());
            file.write_all(format!("{}\n", line).as_bytes())?;
            Ok(())
        })();
        if let Err(error) = result {
            (self.on_error)(
                &error.to_string(),
                &format!("append ledger {}", self.ledger_path.display()),
            );
        }
    }

    fn load_ledger(&self) {
        let raw = match fs::read_to_string(&self.ledger_path) {
            Ok(r) => r,
            Err(error) => {
                if self.ledger_path.exists() {
                    (self.on_error)(
                        &error.to_string(),
                        &format!("read ledger {}", self.ledger_path.display()),
                    );
                }
                return;
            }
        };
        let mut st = self.state.lock().unwrap();
        for line in raw.split('\n') {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parsed: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(_) => continue, // skip a torn line rather than failing the whole engine
            };
            let record = match parse_usage_record(&parsed) {
                Some(r) => r,
                None => continue,
            };
            self.accumulate(&mut st, &record);
            if record.outcome == RecordOutcome::Completed
                && record.prefix_tokens > 0.0
                && !record.prefix_hash.is_empty()
            {
                let ts_ms = parse_iso_ms(&record.ts).unwrap_or(0);
                st.seen_prefixes.touch(record.prefix_hash.clone(), ts_ms);
            }
        }
    }

    fn roll_periods(&self, st: &mut EngineState, now_ts: i64) {
        let dk = day_key_of(now_ts);
        if dk != st.day.key {
            st.day = Bucket {
                key: dk,
                tokens: 0.0,
                cost_usd: 0.0,
                requests: 0,
            };
        }
        let mk = month_key_of(now_ts);
        if mk != st.month.key {
            st.month = Bucket {
                key: mk,
                tokens: 0.0,
                cost_usd: 0.0,
                requests: 0,
            };
        }
    }

    /* ------------------------------ snapshot ------------------------------ */

    /// Current budget verdict without any projection (what the dashboard shows).
    pub fn budget_status(&self) -> BudgetCheck {
        let now = (self.clock)();
        let mut st = self.state.lock().unwrap();
        self.roll_periods(&mut st, now);
        self.evaluate_budget(&st, None)
    }

    pub fn snapshot(&self) -> FinOpsSnapshot {
        let now = (self.clock)();
        let mut st = self.state.lock().unwrap();
        self.roll_periods(&mut st, now);
        let budget = self.evaluate_budget(&st, None);
        let t = st.totals.clone();

        let reported_prompt = t.reported_prompt_tokens;
        let hit_ratio = if t.reported_cache_requests > 0 && reported_prompt > 0.0 {
            Some(t.reported_cache_read_tokens / reported_prompt)
        } else {
            None
        };
        let estimated_total = t.estimated_cache_read_tokens + t.estimated_cache_creation_tokens;
        let estimated_hit_ratio = if estimated_total > 0.0 {
            t.estimated_cache_read_tokens / estimated_total
        } else {
            0.0
        };
        let duplicate_ratio = if t.prefix_tokens > 0.0 {
            t.duplicate_context_tokens / t.prefix_tokens
        } else {
            0.0
        };

        let mut by_model: BTreeMap<String, ModelUsage> = BTreeMap::new();
        for (model, usage) in st.by_model.iter() {
            by_model.insert(model.clone(), usage.clone());
        }

        FinOpsSnapshot {
            service: "ctxra".to_string(),
            version: CTXRA_VERSION.to_string(),
            now: iso_string(now),
            request_stats: RequestStats {
                total: t.requests,
                completed: t.completed,
                blocked: t.blocked,
                errors: t.errors,
                warned: t.warned,
            },
            tokens: TokensSnapshot {
                input: t.input_tokens,
                output: t.output_tokens,
                cache_read: t.cache_read_tokens,
                cache_creation: t.cache_creation_tokens,
                total: t.tokens,
            },
            cost_usd: t.cost_usd,
            cache: CacheSnapshot {
                reported: t.reported_cache_requests > 0,
                reported_requests: t.reported_cache_requests,
                hit_ratio,
                read_tokens: t.reported_cache_read_tokens,
                creation_tokens: t.reported_cache_creation_tokens,
                estimated_hit_ratio,
                estimated_read_tokens: t.estimated_cache_read_tokens,
                estimated_creation_tokens: t.estimated_cache_creation_tokens,
            },
            duplicate_context: DuplicateContext {
                prefix_tokens: t.prefix_tokens,
                duplicate_tokens: t.duplicate_context_tokens,
                duplicate_ratio,
                repeated_requests: t.repeated_prefix_requests,
            },
            loops: LoopsSnapshot {
                detected: t.loops_detected,
                warned: t.loops_warned,
                blocked: t.loops_blocked,
            },
            idle: Some(IdleSnapshot {
                warned: t.idle_warned,
                paused: t.idle_paused,
                extra_usd: t.idle_extra_usd,
                sessions: self.idle_sessions(&st, now),
            }),
            budget: SnapshotBudget {
                action: budget.action,
                reasons: budget.reasons,
                usage: budget.usage,
                caps: budget.caps,
                ratios: budget.ratios,
            },
            by_model,
            by_session: st.by_session.clone(),
            pricing: PricingSnapshot {
                note: PRICING_NOTE.to_string(),
                models: self.config.prices.keys().cloned().collect(),
            },
        }
    }
}

fn round_to(value: f64, decimals: i32) -> f64 {
    let factor = 10f64.powi(decimals);
    (value * factor).round() / factor
}

fn num_or_zero(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.is_finite() && f >= 0.0 => f,
            _ => 0.0,
        },
        _ => 0.0,
    }
}

fn parse_usage_record(raw: &Value) -> Option<UsageRecord> {
    let obj = raw.as_object()?;
    let ts = obj.get("ts")?.as_str()?.to_string();
    let ts_ms = parse_iso_ms(&ts)?;

    let outcome = match obj.get("outcome").and_then(|v| v.as_str()) {
        Some("blocked") => RecordOutcome::Blocked,
        Some("error") => RecordOutcome::Error,
        _ => RecordOutcome::Completed,
    };
    let action = match obj.get("action").and_then(|v| v.as_str()) {
        Some("block") => Action::Block,
        Some("warn") => Action::Warn,
        _ => Action::Allow,
    };
    let loop_action = match obj.get("loopAction").and_then(|v| v.as_str()) {
        Some("block") => Action::Block,
        Some("warn") => Action::Warn,
        _ => Action::Allow,
    };
    let day_key = obj
        .get("dayKey")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| day_key_of(ts_ms));
    let month_key = obj
        .get("monthKey")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| month_key_of(ts_ms));
    let model = obj
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();
    let http_status = obj
        .get("httpStatus")
        .and_then(|v| v.as_u64())
        .map(|v| v as u16);

    Some(UsageRecord {
        ts,
        day_key,
        month_key,
        model,
        session_id: clean_id(obj.get("sessionId").and_then(|v| v.as_str())),
        agent_id: clean_id(obj.get("agentId").and_then(|v| v.as_str())),
        outcome,
        action,
        http_status,
        tokens: num_or_zero(obj.get("tokens")),
        input_tokens: num_or_zero(obj.get("inputTokens")),
        output_tokens: num_or_zero(obj.get("outputTokens")),
        cache_read_tokens: num_or_zero(obj.get("cacheReadTokens")),
        cache_creation_tokens: num_or_zero(obj.get("cacheCreationTokens")),
        cache_creation_1h_tokens: num_or_zero(obj.get("cacheCreation1hTokens")),
        cache_reported: matches!(obj.get("cacheReported"), Some(Value::Bool(true))),
        usage_estimated: matches!(obj.get("usageEstimated"), Some(Value::Bool(true))),
        cost_usd: num_or_zero(obj.get("costUsd")),
        cache_hit_ratio: obj.get("cacheHitRatio").and_then(|v| v.as_f64()),
        loop_action,
        loop_repeats: num_or_zero(obj.get("loopRepeats")),
        idle_action: match obj.get("idleAction").and_then(|v| v.as_str()) {
            Some("block") => Action::Block,
            Some("warn") => Action::Warn,
            _ => Action::Allow,
        },
        idle_extra_usd: num_or_zero(obj.get("idleExtraUsd")),
        idle_ms: num_or_zero(obj.get("idleMs")),
        idle_tokens: num_or_zero(obj.get("idleTokens")),
        handoff_id: clean_id(obj.get("handoffId").and_then(|v| v.as_str())),
        from_handoff_id: clean_id(obj.get("fromHandoffId").and_then(|v| v.as_str())),
        duplicate_prefix: matches!(obj.get("duplicatePrefix"), Some(Value::Bool(true))),
        prefix_tokens: num_or_zero(obj.get("prefixTokens")),
        prompt_tokens_est: num_or_zero(obj.get("promptTokensEst")),
        request_hash: obj
            .get("requestHash")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        prefix_hash: obj
            .get("prefixHash")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{default_config, merge_config};
    use std::sync::atomic::{AtomicI64, Ordering};

    const FIXED: i64 = 1_798_590_600_000; // 2026-12-30T00:30:00.000Z

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let tag = format!(
            "{}-{}",
            tag,
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(format!(
            "ctxra-finops-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn config_with(overrides: Value) -> CtxraConfig {
        merge_config(&default_config(), &overrides, "test").unwrap()
    }

    fn engine_for(
        overrides: Value,
        now: Option<Arc<AtomicI64>>,
        cwd: Option<PathBuf>,
    ) -> FinOpsEngine {
        let clock: Arc<dyn Fn() -> i64 + Send + Sync> = match now {
            Some(cell) => Arc::new(move || cell.load(Ordering::SeqCst)),
            None => Arc::new(|| FIXED),
        };
        let dir = cwd.unwrap_or_else(|| temp_dir("engine"));
        FinOpsEngine::with_options(FinOpsEngineOptions {
            config: config_with(overrides),
            cwd: Some(dir),
            data_dir: None,
            ledger_file: None,
            now: Some(clock),
            persist: None,
            on_error: None,
        })
    }

    fn body(messages: Value, extra: Value) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("model".into(), json!("claude-sonnet-4-5"));
        map.insert("max_tokens".into(), json!(1024));
        map.insert(
            "system".into(),
            json!("You are a careful coding agent. ".repeat(10)),
        );
        map.insert("messages".into(), messages);
        if let Some(obj) = extra.as_object() {
            for (k, v) in obj {
                map.insert(k.clone(), v.clone());
            }
        }
        Value::Object(map)
    }

    /* --------------------------------- usage --------------------------------- */

    #[test]
    fn normalize_usage_anthropic_fields() {
        let usage = normalize_usage(Some(&json!({
            "input_tokens": 1000,
            "output_tokens": 200,
            "cache_read_input_tokens": 8000,
            "cache_creation_input_tokens": 500,
        })));
        assert_eq!(
            usage,
            NormalizedUsage {
                input_tokens: 1000,
                output_tokens: 200,
                cache_read_tokens: 8000,
                cache_creation_tokens: 500,
                cache_creation_1h_tokens: 0,
                cache_reported: true,
            }
        );
    }

    #[test]
    fn normalize_usage_openai_subtracts_cached_tokens() {
        let usage = normalize_usage(Some(&json!({
            "prompt_tokens": 1200,
            "completion_tokens": 300,
            "prompt_tokens_details": {"cached_tokens": 1000},
        })));
        assert_eq!(usage.input_tokens, 200);
        assert_eq!(usage.output_tokens, 300);
        assert_eq!(usage.cache_read_tokens, 1000);
        assert!(usage.cache_reported);
    }

    #[test]
    fn normalize_usage_responses_and_garbage() {
        let responses = normalize_usage(Some(&json!({
            "input_tokens": 500,
            "output_tokens": 50,
            "input_tokens_details": {"cached_tokens": 100},
        })));
        assert_eq!(responses.input_tokens, 400);
        assert_eq!(responses.cache_read_tokens, 100);

        assert_eq!(normalize_usage(None), NormalizedUsage::zero());
        assert_eq!(
            normalize_usage(Some(&json!({"input_tokens": "nope"}))).input_tokens,
            0
        );
    }

    #[test]
    fn compute_cost_applies_per_mtok_prices_including_cache_rows() {
        let price = ModelPrice {
            input_per_m_tok: 3.0,
            output_per_m_tok: 15.0,
            cache_read_per_m_tok: 0.3,
            cache_write_per_m_tok: 3.75,
            long_context: None,
        };
        let cost = compute_cost_usd(&price, 1_000_000, 1_000_000, 1_000_000, 1_000_000);
        assert_eq!((cost * 1e6).round() / 1e6, 22.05);
    }

    /* ---------------------------- request features ---------------------------- */

    #[test]
    fn extract_features_counts_system_tools_and_messages_separately() {
        let config = default_config();
        let features = extract_request_features(
            &body(
                json!([
                    {"role": "user", "content": "first message"},
                    {"role": "assistant", "content": "second message about the proxy handler"}
                ]),
                json!({"tools": [{"name": "Read", "input_schema": {"type": "object"}}]}),
            ),
            &config,
        );
        assert_eq!(features.model, "claude-sonnet-4-5");
        assert!(features.system_tokens > 0);
        assert!(features.message_tokens > 0);
        assert_eq!(
            features.prompt_tokens,
            features.system_tokens + features.message_tokens
        );
        assert!(features.prefix_tokens > features.system_tokens);
        assert!(features.prefix_tokens < features.prompt_tokens);
        assert_eq!(features.max_output_tokens, Some(1024));
        assert!(features.estimated_max_cost_usd.unwrap() > features.estimated_input_cost_usd);
        assert_eq!(features.request_hash.len(), 64);
        assert_eq!(features.prefix_hash.len(), 64);
        assert!(features.step_hash.is_some());
    }

    #[test]
    fn extract_features_identical_bodies_hash_identically() {
        let config = default_config();
        let a = extract_request_features(
            &body(
                json!([{"role": "user", "content": "hello world, please continue"}]),
                json!({}),
            ),
            &config,
        );
        let b = extract_request_features(
            &body(
                json!([{"role": "user", "content": "hello world, please continue"}]),
                json!({}),
            ),
            &config,
        );
        assert_eq!(a.request_hash, b.request_hash);
        assert_eq!(a.step_hash, b.step_hash);
    }

    #[test]
    fn extract_features_tiny_last_messages_are_not_steps() {
        let config = default_config();
        let features = extract_request_features(
            &json!({
                "model": "gpt-5-codex",
                "input": [
                    {"role": "system", "content": "system prompt"},
                    {"role": "user", "content": "ok"}
                ]
            }),
            &config,
        );
        assert_eq!(features.model, "gpt-5-codex");
        assert!(features.step_hash.is_none());
        assert!(features.prompt_tokens > 0);
    }

    #[test]
    fn extract_features_unknown_models_still_meter() {
        let features = extract_request_features(
            &json!({"model": "my-local-llm", "messages": [{"role": "user", "content": "hi there"}]}),
            &default_config(),
        );
        assert_eq!(features.model, "my-local-llm");
        assert!(features.estimated_input_cost_usd > 0.0);
    }

    /* ------------------------------- loop guard ------------------------------- */

    #[test]
    fn loop_guard_warns_at_threshold_and_blocks_at_cap() {
        let engine = engine_for(json!({}), None, None);
        let same = body(
            json!([{"role": "user", "content": "run the tests again please"}]),
            json!({}),
        );

        let first = engine.preflight(&same);
        assert_eq!(first.action, Action::Allow);
        assert_eq!(first.loop_check.request_repeats, 1);
        assert_eq!(first.loop_check.kind, None);

        engine.preflight(&same);
        let third = engine.preflight(&same);
        assert_eq!(third.loop_check.request_repeats, 3);
        assert_eq!(third.loop_check.kind.as_deref(), Some("request"));
        assert_eq!(third.action, Action::Warn);
        assert!(third
            .reasons
            .iter()
            .any(|r| r.code == "loop_request_repeat" && r.action == Action::Warn));

        engine.preflight(&same);
        let fifth = engine.preflight(&same);
        assert_eq!(fifth.loop_check.request_repeats, 5);
        assert_eq!(fifth.action, Action::Block);
        assert!(fifth
            .reasons
            .iter()
            .any(|r| r.code == "loop_request_repeat" && r.action == Action::Block));
    }

    #[test]
    fn loop_guard_catches_repeated_tool_calls() {
        let engine = engine_for(json!({}), None, None);
        let step = "Read(src/proxy/server.ts) — read the whole file to find the bug";
        let attempt = |context: String| {
            body(
                json!([
                    {"role": "user", "content": context},
                    {"role": "assistant", "content": "looking into it"},
                    {"role": "user", "content": step}
                ]),
                json!({}),
            )
        };
        for i in 0..2 {
            engine.preflight(&attempt(format!("attempt {i} with different context")));
        }
        let result = engine.preflight(&attempt("attempt 2 with different context".to_string()));

        assert_eq!(result.loop_check.request_repeats, 1);
        assert_eq!(result.loop_check.step_repeats, 3);
        assert_eq!(result.loop_check.kind.as_deref(), Some("step"));
        assert_eq!(result.action, Action::Warn);
    }

    /// One agent step in Anthropic shape: a tool call and its result, with fresh ids.
    fn tool_step(n: usize, input: Value, result: &str) -> Vec<Value> {
        let id = format!("t{}", n);
        vec![
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": id, "name": "Edit", "input": input}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": result}]}),
        ]
    }

    /// Sends the growing conversation after every step and returns what the guard decided each time.
    fn run_steps(steps: Vec<Vec<Value>>) -> Vec<Action> {
        let engine = engine_for(json!({}), None, None);
        let mut messages = vec![json!({"role": "user", "content": "fix every file"})];
        steps
            .into_iter()
            .map(|step| {
                messages.extend(step);
                engine.preflight(&body(json!(messages), json!({}))).action
            })
            .collect()
    }

    const SAME_RESULT: &str = "The file has been updated successfully.";

    #[test]
    fn loop_guard_different_calls_with_the_same_result_are_not_a_loop() {
        let steps =
            (0..8).map(|i| tool_step(i, json!({"file": format!("f{}.ts", i)}), SAME_RESULT));
        assert_eq!(run_steps(steps.collect()), vec![Action::Allow; 8]);
    }

    #[test]
    fn loop_guard_same_call_and_result_in_a_row_is_blocked() {
        let steps = (0..5).map(|i| tool_step(i, json!({"file": "a.ts"}), SAME_RESULT));
        use Action::{Allow, Block, Warn};
        assert_eq!(
            run_steps(steps.collect()),
            vec![Allow, Allow, Warn, Warn, Block]
        );
    }

    #[test]
    fn loop_guard_words_typed_next_to_a_tool_result_start_over() {
        let action_after = |text: &str| {
            let mut steps: Vec<Vec<Value>> = (0..5)
                .map(|i| tool_step(i, json!({"file": "a.ts"}), SAME_RESULT))
                .collect();
            let content = steps[4][1]["content"].as_array_mut().unwrap();
            content.push(json!({"type": "text", "text": text}));
            let same_again = (5..9).map(|i| tool_step(i, json!({"file": "a.ts"}), SAME_RESULT));
            steps.extend(same_again);
            run_steps(steps).split_off(4)
        };
        use Action::{Block, Warn};
        assert_eq!(
            action_after("try another way"),
            vec![Warn, Warn, Warn, Warn, Block]
        );
        assert_eq!(
            action_after("<system-reminder>\nnote\n</system-reminder>"),
            vec![Block; 5]
        );
    }

    #[test]
    fn loop_guard_repeating_a_call_between_other_work_only_warns() {
        let steps = (0..12).map(|i| match i % 2 {
            0 => tool_step(i, json!({"file": format!("f{}.ts", i)}), SAME_RESULT),
            _ => tool_step(i, json!({"run": "npm test"}), "3 failed, 82 passed"),
        });
        let actions = run_steps(steps.collect());
        assert!(actions.contains(&Action::Warn));
        assert!(!actions.contains(&Action::Block));
    }

    #[test]
    fn step_run_counts_openai_chat_and_responses_shapes() {
        let config = default_config();
        let user = json!({"role": "user", "content": "go"});
        let chat: Vec<Value> = (1..=3)
            .flat_map(|n| {
                let id = format!("c{}", n);
                [
                    json!({"role": "assistant", "content": null, "tool_calls": [{"id": id, "type": "function", "function": {"name": "ls", "arguments": "{}"}}]}),
                    json!({"role": "tool", "tool_call_id": id, "content": "a.ts"}),
                ]
            })
            .collect();
        let responses: Vec<Value> = (1..=3)
            .flat_map(|n| {
                let id = format!("c{}", n);
                [
                    json!({"type": "function_call", "call_id": id, "name": "ls", "arguments": "{}"}),
                    json!({"type": "function_call_output", "call_id": id, "output": "a.ts"}),
                ]
            })
            .collect();
        let run = |key: &str, items: Vec<Value>| {
            let mut request = json!({"model": "gpt-5"});
            request[key] = json!(items);
            extract_request_features(&request, &config).step_run
        };
        let one = std::slice::from_ref(&user);
        assert_eq!(run("messages", [one, &chat[..]].concat()), 3);
        assert_eq!(run("input", [one, &responses[..]].concat()), 3);
        // a new user message starts over
        assert_eq!(run("messages", [&chat[..], one].concat()), 0);
        assert_eq!(run("messages", [&chat[..], one, &chat[..2]].concat()), 1);
    }

    #[test]
    fn token_caps_count_cache_reads_in_usd_only() {
        let engine = engine_for(json!({}), None, None);
        let decision = engine.preflight(&body(
            json!([{"role": "user", "content": "hello there"}]),
            json!({}),
        ));
        let record = engine.record(
            &decision,
            RecordOptions {
                usage: Some(json!({"input_tokens": 200, "output_tokens": 600, "cache_read_input_tokens": 100_000, "cache_creation_input_tokens": 50})),
                outcome: RecordOutcome::Completed,
                ..Default::default()
            },
        );
        assert_eq!(record.tokens, 100_850.0);
        assert_eq!(engine.snapshot().budget.usage.day_tokens, 850.0);
        assert!(record.cost_usd > 0.03);
    }

    #[test]
    fn missing_usage_is_estimated_and_marked() {
        let engine = engine_for(json!({}), None, None);
        let decision = engine.preflight(&body(
            json!([{"role": "user", "content": "hello there"}]),
            json!({}),
        ));
        let record = engine.record(
            &decision,
            RecordOptions {
                output_tokens_est: 40,
                outcome: RecordOutcome::Completed,
                ..Default::default()
            },
        );
        assert_eq!(record.input_tokens as u64, decision.features.prompt_tokens);
        assert_eq!(record.output_tokens as u64, 40);
        assert!(record.usage_estimated);
        let reported = engine.record(
            &decision,
            RecordOptions {
                usage: Some(json!({"input_tokens": 5, "output_tokens": 1})),
                outcome: RecordOutcome::Completed,
                ..Default::default()
            },
        );
        assert!(!reported.usage_estimated);
    }

    #[test]
    fn normalize_usage_openai_cache_writes_are_part_of_the_prompt() {
        let usage = normalize_usage(Some(&json!({
            "prompt_tokens": 1000,
            "completion_tokens": 10,
            "prompt_tokens_details": {"cached_tokens": 600, "cache_write_tokens": 300},
        })));
        assert_eq!(
            (
                usage.input_tokens,
                usage.cache_read_tokens,
                usage.cache_creation_tokens
            ),
            (100, 600, 300)
        );
    }

    #[test]
    fn one_hour_cache_writes_cost_twice_the_input_rate() {
        // Numbers from a real Claude Code session; 1.9141298 is the cost Claude Code itself reported.
        let usage = normalize_usage(Some(&json!({
            "input_tokens": 631,
            "output_tokens": 18602,
            "cache_read_input_tokens": 4_158_829,
            "cache_creation_input_tokens": 88_475,
            "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 88_475},
        })));
        let price = resolve_price(&default_config(), "claude-opus-5-5").price;
        assert_eq!(round_to(compute_cost_usd_for(&price, &usage), 7), 1.9141298);
    }

    #[test]
    fn long_context_rates_apply_to_the_whole_request_above_the_threshold() {
        let price = resolve_price(&default_config(), "claude-haiku-5-5").price;
        let cost =
            |cache_read| (compute_cost_usd(&price, 0, 1000, cache_read, 0) * 1e8).round() / 1e8;
        assert_eq!(cost(100_000), 0.0015);
        assert_eq!(cost(100_001), 0.00750005);
    }

    fn caller(session: &str, agent: Option<&str>) -> Caller {
        Caller {
            session_id: Some(session.to_string()),
            agent_id: agent.map(str::to_string),
        }
    }

    #[test]
    fn sessions_and_subagents_add_up_to_the_totals_and_survive_a_reload() {
        let dir = temp_dir("sessions");
        let engine = engine_for(json!({}), None, Some(dir.clone()));
        let callers = [
            caller("s1", None),
            caller("s1", Some("a1")),
            caller("s1", Some("a1")),
            caller("s2", None),
            Caller::default(),
        ];
        for (i, from) in callers.into_iter().enumerate() {
            let request = body(
                json!([{"role": "user", "content": format!("secret prompt {}", i)}]),
                json!({}),
            );
            engine.record(
                &engine.preflight_from(&request, from),
                RecordOptions {
                    usage: Some(json!({"input_tokens": 100 * (i + 1), "output_tokens": 10})),
                    outcome: RecordOutcome::Completed,
                    ..Default::default()
                },
            );
        }
        let ledger = std::fs::read_to_string(dir.join(".ctxra/usage.jsonl")).unwrap();
        assert!(!ledger.contains("secret prompt"));

        for snap in [
            engine.snapshot(),
            engine_for(json!({}), None, Some(dir)).snapshot(),
        ] {
            let s1 = &snap.by_session["s1"];
            assert_eq!((s1.total.requests, s1.total.tokens), (3, 630.0));
            assert_eq!(s1.agents["main"].tokens, 110.0);
            assert_eq!(s1.agents["a1"].requests, 2);
            assert_eq!(snap.by_session["unattributed"].total.requests, 1);
            let tokens: f64 = snap.by_session.values().map(|s| s.total.tokens).sum();
            let cost: f64 = snap.by_session.values().map(|s| s.total.cost_usd).sum();
            assert_eq!(tokens, snap.tokens.total);
            assert!((cost - snap.cost_usd).abs() < 1e-9);
        }
    }

    #[test]
    fn clean_id_drops_anything_that_is_not_an_id() {
        assert_eq!(
            clean_id(Some("researcher@team-1")).as_deref(),
            Some("researcher@team-1")
        );
        for bad in ["", "has spaces in it", "줄", "a\nb", &"x".repeat(129)] {
            assert_eq!(clean_id(Some(bad)), None, "{bad}");
        }
    }

    #[test]
    fn loop_guard_counts_each_agent_on_its_own() {
        let engine = engine_for(json!({}), None, None);
        let same = body(
            json!([{"role": "user", "content": "the same opening request"}]),
            json!({}),
        );
        for i in 0..6 {
            let from = caller("s1", Some(&format!("a{}", i)));
            assert_eq!(engine.preflight_from(&same, from).action, Action::Allow);
        }
        let last = (0..5).map(|_| engine.preflight_from(&same, caller("s2", None)).action);
        assert_eq!(last.last(), Some(Action::Block));
    }

    #[test]
    fn images_count_by_size_not_by_the_length_of_their_data() {
        let request = |width: u32| {
            let data = crate::image_tokens::tests::png(width, 1350, 400_000);
            let image = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}});
            let messages = json!([
                {"role": "user", "content": "look at the page"},
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "Read", "input": {"file_path": "a.png"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": [image]}]},
            ]);
            extract_request_features(&body(messages, json!({})), &default_config())
        };
        let features = request(1080); // 39 × 49 patches
        assert!(
            (1911..1960).contains(&features.message_tokens),
            "{}",
            features.message_tokens
        );
        // Another image is still another step for the loop guard.
        assert_eq!(features.step_hash, request(1080).step_hash);
        assert_ne!(features.step_hash, request(1000).step_hash);
    }

    /* ------------------------------- idle guard ------------------------------- */

    const MINUTE: i64 = 60_000;

    /// An engine on a movable clock, for requests whose context is about 210,000 tokens.
    struct IdleHarness {
        engine: FinOpsEngine,
        clock: Arc<AtomicI64>,
        turn: std::cell::Cell<u32>,
    }

    impl IdleHarness {
        fn new(idle_guard: Value, dir: PathBuf) -> Self {
            let clock = Arc::new(AtomicI64::new(FIXED));
            let big = json!({"dailyTokens": 1e9, "monthlyTokens": 1e9, "dailyUsd": 1e6, "monthlyUsd": 1e6});
            let config = json!({"budgets": big, "idleGuard": idle_guard});
            IdleHarness {
                engine: engine_for(config, Some(clock.clone()), Some(dir)),
                clock,
                turn: Default::default(),
            }
        }

        fn wait(&self, minutes: i64) {
            self.clock.fetch_add(minutes * MINUTE, Ordering::SeqCst);
        }

        fn ask_as(&self, tokens: usize, from: Caller, model: &str) -> PreflightResult {
            self.turn.set(self.turn.get() + 1);
            let text = format!("turn {} {}", self.turn.get(), "word".repeat(tokens));
            let messages = json!([{"role": "user", "content": text}]);
            self.engine
                .preflight_from(&body(messages, json!({"model": model})), from)
        }

        fn ask(&self) -> PreflightResult {
            self.ask_as(210_000, caller("s1", None), "claude-opus-5-5")
        }

        fn finish(&self, decision: &PreflightResult, read: u64, write_1h: u64, write_5m: u64) {
            let usage = json!({
                "input_tokens": 1,
                "output_tokens": 1,
                "cache_read_input_tokens": read,
                "cache_creation_input_tokens": write_1h + write_5m,
                "cache_creation": {"ephemeral_1h_input_tokens": write_1h},
            });
            self.engine.record(
                decision,
                RecordOptions {
                    usage: Some(usage),
                    outcome: RecordOutcome::Completed,
                    ..Default::default()
                },
            );
        }
    }

    fn usd(value: f64) -> f64 {
        round_to(value, 6)
    }

    #[test]
    fn idle_guard_warns_on_the_first_request_after_the_one_hour_cache_expired() {
        let h = IdleHarness::new(json!({}), temp_dir("idle"));
        h.finish(&h.ask(), 0, 200_000, 0);
        h.wait(40);
        h.finish(&h.ask(), 200_000, 0, 0); // a cache read keeps the cache alive and its lifetime at one hour
        h.wait(60);
        assert_eq!(h.ask().action, Action::Allow);

        h.wait(1);
        let late = h.ask();
        assert_eq!(late.action, Action::Warn);
        assert_eq!(late.reasons.len(), 1);
        assert_eq!(late.reasons[0].code, "cache_expired");
        assert_eq!(
            late.reasons[0].message,
            "this session was idle for 61 min and its 60-min prompt cache has expired; continuing writes about 200000 tokens again, about $1.56 extra"
        );
        assert_eq!(usd(late.idle.extra_usd), 1.56); // 200k tokens at $8 instead of $0.20 per 1M

        h.finish(&late, 0, 0, 200_000);
        let idle = h.engine.snapshot().idle.unwrap();
        assert_eq!(
            (idle.warned, idle.paused, usd(idle.extra_usd)),
            (1, 0, 1.56)
        );
        assert_eq!(h.ask().action, Action::Allow);
    }

    #[test]
    fn idle_guard_stays_quiet_for_another_agent_model_small_context_or_no_session_id() {
        let h = IdleHarness::new(json!({}), temp_dir("idle"));
        h.finish(&h.ask(), 0, 200_000, 0);
        h.wait(180);
        let opus = "claude-opus-5-5";
        for (tokens, from, model) in [
            (210_000, caller("s1", Some("a1")), opus),
            (210_000, caller("s2", None), opus),
            (210_000, Caller::default(), opus),
            (210_000, caller("s1", None), "claude-haiku-5-5"),
            (20_000, caller("s1", None), opus), // compacted: the old context is not sent again
        ] {
            assert_eq!(h.ask_as(tokens, from, model).action, Action::Allow);
        }
        assert_eq!(h.ask().action, Action::Warn);
    }

    #[test]
    fn idle_guard_five_minute_cache_expires_after_five_minutes() {
        let h = IdleHarness::new(json!({"minExtraUsd": 0.5}), temp_dir("idle"));
        h.finish(&h.ask(), 0, 0, 200_000);
        h.wait(6);
        assert_eq!(usd(h.ask().idle.extra_usd), 0.96); // $5 instead of $0.20 per 1M
    }

    #[test]
    fn idle_guard_pause_stops_one_request_and_lets_the_next_one_through() {
        let h = IdleHarness::new(json!({"pauseOnExpired": true}), temp_dir("idle"));
        h.finish(&h.ask(), 0, 200_000, 0);
        for round in 1..=2 {
            h.wait(120);
            let paused = h.ask();
            assert_eq!(paused.action, Action::Block);
            h.engine.record(
                &paused,
                RecordOptions {
                    outcome: RecordOutcome::Blocked,
                    ..Default::default()
                },
            );
            assert_eq!(h.ask().action, Action::Warn);
            h.finish(&h.ask(), 0, 200_000, 0); // the cache is back, so the next expiry asks again
            assert_eq!(h.engine.snapshot().idle.unwrap().paused, round);
        }
    }

    #[test]
    fn idle_guard_ledger_links_a_late_return_to_its_packet_and_the_session_started_from_it() {
        let dir = temp_dir("idle");
        let first = IdleHarness::new(json!({"autoHandoff": true}), dir.clone());
        first.finish(&first.ask(), 0, 200_000, 0);
        first.wait(120);
        let mut paused = first.ask();
        assert_eq!(paused.action, Action::Block); // autoHandoff pauses by itself
        let id = "ho_20261230_abc123";
        first.engine.attach_handoff(&mut paused, id);
        let blocked = RecordOptions {
            outcome: RecordOutcome::Blocked,
            ..Default::default()
        };
        first.engine.record(&paused, blocked);

        // After a restart of the proxy the same return keeps its packet.
        let h = IdleHarness::new(json!({"autoHandoff": true}), dir);
        h.wait(121);
        assert_eq!(h.ask().idle.handoff_id.as_deref(), Some(id));

        let start = |from: Caller, messages: Value| {
            let body = body(messages, json!({"model": "claude-opus-5-5"}));
            h.engine.preflight_from(&body, from)
        };
        let text = format!("# Ctxra handoff packet · {id}");
        let packet = json!([{"role": "user", "content": text}]);
        let quoted = json!([{"role": "user", "content": "list packets"}, packet[0]]);
        for (from, messages) in [
            (caller("s1", None), &packet), // the session the packet came from
            (caller("s2", None), &quoted),
            (caller("s2", Some("a1")), &packet),
        ] {
            assert_eq!(start(from, messages.clone()).from_handoff_id, None);
        }
        let started = start(caller("s2", None), packet.clone());
        assert_eq!(started.from_handoff_id.as_deref(), Some(id));
        h.finish(&started, 0, 30_000, 0);
        let again = start(caller("s2", None), packet); // once is enough to link the session
        assert_eq!(again.from_handoff_id, None);

        let ledger = std::fs::read_to_string(&h.engine.ledger_path).unwrap();
        let rows: Vec<Value> = ledger
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let late = rows.iter().find(|row| row["handoffId"] == id).unwrap();
        assert_eq!(
            json!([
                late["sessionId"],
                late["outcome"],
                late["idleMs"],
                late["idleTokens"],
                late["idleExtraUsd"]
            ]),
            json!(["s1", "blocked", 120 * MINUTE, 200_000, 1.56])
        );
        let started: Vec<Value> = rows
            .iter()
            .filter(|row| row["fromHandoffId"] == id)
            .map(|row| json!([row["sessionId"], row["cacheCreationTokens"]]))
            .collect();
        assert_eq!(started, [json!(["s2", 30_000])]);
    }

    #[test]
    fn idle_guard_lists_sessions_before_and_after_they_expire_also_after_a_restart() {
        let dir = temp_dir("idle");
        let first = IdleHarness::new(json!({}), dir.clone());
        first.finish(&first.ask(), 0, 200_000, 0);
        let h = IdleHarness::new(json!({}), dir);
        let at = |minutes: i64| -> Vec<(i64, u64, f64)> {
            h.clock.store(FIXED + minutes * MINUTE, Ordering::SeqCst);
            let sessions = h.engine.snapshot().idle.unwrap().sessions;
            sessions
                .iter()
                .map(|s| (s.expires_in_minutes, s.tokens, usd(s.extra_usd)))
                .collect()
        };
        assert_eq!(at(49), []);
        assert_eq!(at(50), [(10, 200_000, 1.56)]);
        assert_eq!(at(300), [(0, 200_000, 1.56)]);
        assert_eq!(at(25 * 60), []);
    }

    #[test]
    fn idle_guard_can_be_disabled() {
        let h = IdleHarness::new(json!({"enabled": false}), temp_dir("idle"));
        h.finish(&h.ask(), 0, 200_000, 0);
        h.wait(180);
        assert_eq!(h.ask().action, Action::Allow);
        assert!(h.engine.snapshot().idle.unwrap().sessions.is_empty());
    }

    #[test]
    fn loop_guard_can_be_disabled() {
        let engine = engine_for(json!({"loopGuard": {"enabled": false}}), None, None);
        let same = body(
            json!([{"role": "user", "content": "again and again and again"}]),
            json!({}),
        );
        for _ in 0..8 {
            let result = engine.preflight(&same);
            assert_eq!(result.action, Action::Allow);
            assert_eq!(result.loop_check.action, Action::Allow);
        }
    }

    #[test]
    fn loop_guard_entries_older_than_ttl_leave_the_window() {
        let now = Arc::new(AtomicI64::new(FIXED));
        let engine = engine_for(
            json!({"loopGuard": {"ttlMs": 60_000}}),
            Some(now.clone()),
            None,
        );
        let same = body(
            json!([{"role": "user", "content": "the same request text over and over"}]),
            json!({}),
        );
        engine.preflight(&same);
        engine.preflight(&same);
        now.fetch_add(120_000, Ordering::SeqCst);
        let after = engine.preflight(&same);
        assert_eq!(after.loop_check.request_repeats, 1);
        assert_eq!(after.action, Action::Allow);
    }

    /* --------------------------------- budgets -------------------------------- */

    #[test]
    fn budget_warns_at_warn_ratio_and_blocks_when_token_cap_exceeded() {
        let engine = engine_for(
            json!({"budgets": {"dailyTokens": 300, "monthlyTokens": 10_000_000, "warnRatio": 0.8}}),
            None,
            None,
        );
        let small = body(
            json!([{"role": "user", "content": "short"}]),
            json!({"system": "small system prompt"}),
        );
        let big = body(
            json!([{"role": "user", "content": "x".repeat(4000)}]),
            json!({}),
        );

        let d = engine.preflight(&small);
        engine.record(
            &d,
            RecordOptions {
                outcome: RecordOutcome::Completed,
                usage: Some(json!({"input_tokens": 200, "output_tokens": 60})),
                ..Default::default()
            },
        );

        let warn = engine.preflight(&body(
            json!([{"role": "user", "content": "y".repeat(120)}]),
            json!({"system": "s"}),
        ));
        assert_eq!(warn.action, Action::Warn);
        assert!(warn
            .reasons
            .iter()
            .any(|r| r.code == "daily_tokens_cap" && r.action == Action::Warn));

        let blocked = engine.preflight(&big);
        assert_eq!(blocked.action, Action::Block);
        assert!(blocked
            .reasons
            .iter()
            .any(|r| r.code == "daily_tokens_cap" && r.action == Action::Block));
    }

    #[test]
    fn usd_caps_block_on_projected_prompt_cost() {
        let engine = engine_for(
            json!({"budgets": {"dailyUsd": 0.001, "dailyTokens": 10_000_000, "warnRatio": 0.9}}),
            None,
            None,
        );
        let result = engine.preflight(&json!({
            "model": "claude-opus-4-5",
            "messages": [{"role": "user", "content": "z".repeat(8000)}]
        }));
        assert_eq!(result.action, Action::Block);
        assert!(result
            .reasons
            .iter()
            .any(|r| r.code == "daily_usd_cap" && r.action == Action::Block));
    }

    #[test]
    fn budget_status_resets_at_the_local_day_boundary() {
        let now = Arc::new(AtomicI64::new(
            parse_iso_ms("2026-12-30T14:00:00.000Z").unwrap(),
        ));
        let engine = engine_for(
            json!({"budgets": {"dailyUsd": 10, "dailyTokens": 1000}}),
            Some(now.clone()),
            None,
        );
        let d = engine.preflight(&body(json!([{"role": "user", "content": "hi"}]), json!({})));
        engine.record(
            &d,
            RecordOptions {
                outcome: RecordOutcome::Completed,
                usage: Some(json!({"input_tokens": 500, "output_tokens": 100})),
                ..Default::default()
            },
        );

        let before = engine.budget_status();
        assert_eq!(before.usage.day_tokens, 600.0);
        assert!(before.ratios.daily_tokens > 0.5);
        assert_eq!(before.usage.day_key, day_key_of(now.load(Ordering::SeqCst)));

        now.fetch_add(24 * 3600_000, Ordering::SeqCst);
        let after = engine.budget_status();
        assert_eq!(after.usage.day_tokens, 0.0);
        assert_eq!(after.usage.day_key, day_key_of(now.load(Ordering::SeqCst)));
        assert_ne!(after.usage.day_key, before.usage.day_key);
        assert_eq!(
            after.usage.month_key,
            month_key_of(now.load(Ordering::SeqCst))
        );
    }

    /* -------------------------------- recording ------------------------------- */

    #[test]
    fn record_accumulates_tokens_cost_cache_ratio_and_per_model_usage() {
        let engine = engine_for(json!({}), None, None);
        let request = body(
            json!([{"role": "user", "content": "please implement the feature"}]),
            json!({}),
        );
        let decision = engine.preflight(&request);
        let record = engine.record(&decision, RecordOptions {
            outcome: RecordOutcome::Completed,
            http_status: Some(200),
            usage: Some(json!({"input_tokens": 1000, "output_tokens": 500, "cache_read_input_tokens": 3000, "cache_creation_input_tokens": 0})),
            ..Default::default()
        });

        assert_eq!(record.outcome, RecordOutcome::Completed);
        assert_eq!(record.tokens, 4500.0);
        assert!(record.cache_reported);
        assert_eq!(record.cache_hit_ratio, Some(0.75));
        assert!(record.cost_usd > 0.0);

        let snap = engine.snapshot();
        assert_eq!(snap.request_stats.total, 1);
        assert_eq!(snap.request_stats.completed, 1);
        assert_eq!(snap.tokens.total, 4500.0);
        assert_eq!(snap.tokens.cache_read, 3000.0);
        assert!(snap.cache.reported);
        assert_eq!(snap.cache.hit_ratio, Some(0.75));
        assert_eq!(snap.by_model["claude-sonnet-4-5"].requests, 1);
        assert!(snap.by_model["claude-sonnet-4-5"].cost_usd > 0.0);
    }

    #[test]
    fn record_counts_duplicate_prefixes_and_estimated_cache_ratio() {
        let engine = engine_for(json!({}), None, None);
        let system = "Shared system prompt for the whole repository. ".repeat(5);
        let usage = json!({"input_tokens": 500, "output_tokens": 100});

        let first = engine.preflight(&body(
            json!([{"role": "user", "content": "first task"}]),
            json!({"system": system}),
        ));
        let first_record = engine.record(
            &first,
            RecordOptions {
                outcome: RecordOutcome::Completed,
                usage: Some(usage.clone()),
                ..Default::default()
            },
        );
        assert!(!first_record.duplicate_prefix);
        assert!(first_record.prefix_tokens > 0.0);

        let second = engine.preflight(&body(
            json!([{"role": "user", "content": "second task entirely"}]),
            json!({"system": system}),
        ));
        let second_record = engine.record(
            &second,
            RecordOptions {
                outcome: RecordOutcome::Completed,
                usage: Some(usage),
                ..Default::default()
            },
        );
        assert!(second_record.duplicate_prefix);

        let snap = engine.snapshot();
        assert_eq!(snap.duplicate_context.repeated_requests, 1);
        assert!(snap.duplicate_context.duplicate_tokens > 0.0);
        assert!(
            snap.duplicate_context.duplicate_ratio > 0.0
                && snap.duplicate_context.duplicate_ratio < 1.0
        );
        assert!(snap.cache.estimated_hit_ratio > 0.0);
    }

    #[test]
    fn record_counts_blocked_and_error_outcomes_without_spending() {
        let engine = engine_for(
            json!({"budgets": {"dailyTokens": 1, "monthlyTokens": 1}}),
            None,
            None,
        );
        let blocked = engine.preflight(&body(
            json!([{"role": "user", "content": "this will be blocked"}]),
            json!({}),
        ));
        assert_eq!(blocked.action, Action::Block);
        let blocked_record = engine.record(
            &blocked,
            RecordOptions {
                outcome: RecordOutcome::Blocked,
                http_status: Some(429),
                ..Default::default()
            },
        );
        assert_eq!(blocked_record.tokens, 0.0);
        assert_eq!(blocked_record.cost_usd, 0.0);

        let other = engine_for(json!({}), None, None);
        let error_decision = other.preflight(&body(
            json!([{"role": "user", "content": "boom"}]),
            json!({}),
        ));
        let error_record = other.record(
            &error_decision,
            RecordOptions {
                outcome: RecordOutcome::Error,
                http_status: Some(500),
                ..Default::default()
            },
        );
        assert_eq!(error_record.tokens, 0.0);

        let snap = other.snapshot();
        assert_eq!(snap.request_stats.errors, 1);
        assert_eq!(snap.request_stats.completed, 0);
    }

    #[test]
    fn ledger_persists_to_usage_jsonl_and_reloads_into_a_fresh_engine() {
        let dir = temp_dir("ledger");
        let first = engine_for(json!({}), None, Some(dir.clone()));
        let decision = first.preflight(&body(
            json!([{"role": "user", "content": "persist me"}]),
            json!({}),
        ));
        first.record(
            &decision,
            RecordOptions {
                outcome: RecordOutcome::Completed,
                usage: Some(json!({"input_tokens": 200, "output_tokens": 100})),
                ..Default::default()
            },
        );

        let ledger = dir.join(".ctxra").join("usage.jsonl");
        assert!(ledger.exists());
        let raw = std::fs::read_to_string(&ledger).unwrap();
        let lines: Vec<&str> = raw.trim().split('\n').collect();
        assert_eq!(lines.len(), 1);
        let parsed: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(parsed["outcome"], "completed");
        assert_eq!(parsed["tokens"], 300);
        assert!(!serde_json::to_string(&parsed)
            .unwrap()
            .contains("persist me"));

        let second = engine_for(json!({}), None, Some(dir));
        let snap = second.snapshot();
        assert_eq!(snap.request_stats.total, 1);
        assert_eq!(snap.tokens.total, 300.0);
    }

    #[test]
    fn ledger_corrupt_lines_are_skipped() {
        let dir = temp_dir("corrupt");
        std::fs::create_dir_all(dir.join(".ctxra")).unwrap();
        let ledger = dir.join(".ctxra").join("usage.jsonl");
        std::fs::write(
            &ledger,
            [
                r#"{"ts":"2026-12-30T00:00:00.000Z","tokens":100,"inputTokens":100,"outcome":"completed","costUsd":0.01}"#,
                "{ torn line",
                "",
                r#"{"nope":true}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let engine = engine_for(json!({}), None, Some(dir));
        let snap = engine.snapshot();
        assert_eq!(snap.request_stats.total, 1);
        assert_eq!(snap.tokens.total, 100.0);
    }

    #[test]
    fn snapshot_exposes_pricing_provenance_and_budget_action() {
        let snap = engine_for(json!({}), None, None).snapshot();
        assert_eq!(snap.service, "ctxra");
        assert!(snap.pricing.note.to_lowercase().contains("estimate"));
        assert!(snap.pricing.models.contains(&"default".to_string()));
        assert_eq!(snap.budget.action, Action::Allow);
        assert_eq!(snap.cache.hit_ratio, None);
        assert!(!snap.cache.reported);
    }
}
