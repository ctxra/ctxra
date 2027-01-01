//! Configuration model, defaults, merging, and price resolution.
//!
//! Precedence: defaults < `.ctxra/config.json` < `CTXRA_*` env vars < CLI flags.

use crate::util::{fmt_config_number, ser_js_f64};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use url::Url;

pub const CTXRA_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const CONFIG_VERSION: u32 = 1;

pub const PRICING_NOTE: &str =
    "Default prices are estimates in USD per 1M tokens — override them under \"prices\" in .ctxra/config.json.";

/// Rates for the whole request once its prompt (cached tokens included) is larger
/// than `over_prompt_tokens`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LongContextPrice {
    #[serde(serialize_with = "ser_js_f64")]
    pub over_prompt_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub input_per_m_tok: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub output_per_m_tok: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cache_read_per_m_tok: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cache_write_per_m_tok: f64,
}

/// USD per 1M tokens. Every number here is an estimate the user can override.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPrice {
    #[serde(serialize_with = "ser_js_f64")]
    pub input_per_m_tok: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub output_per_m_tok: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cache_read_per_m_tok: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub cache_write_per_m_tok: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<LongContextPrice>,
}

impl ModelPrice {
    fn new(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Self {
        ModelPrice {
            input_per_m_tok: input,
            output_per_m_tok: output,
            cache_read_per_m_tok: cache_read,
            cache_write_per_m_tok: cache_write,
            long_context: None,
        }
    }

    fn long(mut self, over_prompt_tokens: f64, rates: ModelPrice) -> Self {
        self.long_context = Some(LongContextPrice {
            over_prompt_tokens,
            input_per_m_tok: rates.input_per_m_tok,
            output_per_m_tok: rates.output_per_m_tok,
            cache_read_per_m_tok: rates.cache_read_per_m_tok,
            cache_write_per_m_tok: rates.cache_write_per_m_tok,
        });
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxySettings {
    pub host: String,
    pub port: u16,
    pub upstream_url: String,
    #[serde(serialize_with = "ser_js_f64")]
    pub timeout_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetCaps {
    #[serde(serialize_with = "ser_js_f64")]
    pub daily_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub monthly_tokens: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub daily_usd: f64,
    #[serde(serialize_with = "ser_js_f64")]
    pub monthly_usd: f64,
    /// Fraction of a cap at which the verdict becomes `warn` (0–1). Reaching the cap becomes `block`.
    #[serde(serialize_with = "ser_js_f64")]
    pub warn_ratio: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoopGuardSettings {
    pub enabled: bool,
    /// How many recent requests are kept in the loop window.
    pub window_size: u64,
    /// Entries older than this (ms) leave the loop window.
    #[serde(serialize_with = "ser_js_f64")]
    pub ttl_ms: f64,
    /// Repeats of the same request / tool call that trigger `warn`.
    pub repeat_threshold: u64,
    /// Repeats that trigger `block`.
    pub block_threshold: u64,
    /// Last-message texts shorter than this are not treated as a tool-call step (e.g. "continue").
    pub min_step_chars: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdleGuardSettings {
    pub enabled: bool,
    /// `ctxra metrics` lists a session as about to expire once it has been idle this long.
    #[serde(serialize_with = "ser_js_f64")]
    pub warn_after_minutes: f64,
    /// Only speak up when writing the context to the cache again costs at least this much more than reading it.
    #[serde(serialize_with = "ser_js_f64")]
    pub min_extra_usd: f64,
    /// Stop the first request after the cache expired once, so the user can hand off instead. Sending again continues.
    pub pause_on_expired: bool,
    /// Pause like `pauseOnExpired`, with a handoff packet already drafted from the local session log.
    pub auto_handoff: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SecretGuardMode {
    #[default]
    Off,
    /// Report credentials found in requests.
    Warn,
    /// Also stop requests with a clearly recognizable key.
    Block,
}

impl SecretGuardMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SecretGuardMode::Off => "off",
            SecretGuardMode::Warn => "warn",
            SecretGuardMode::Block => "block",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretGuardSettings {
    pub mode: SecretGuardMode,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CtxraConfig {
    pub version: u32,
    /// Directory (relative to the working dir, or absolute) holding usage.jsonl and handoffs.jsonl.
    pub data_dir: String,
    pub proxy: ProxySettings,
    pub budgets: BudgetCaps,
    pub loop_guard: LoopGuardSettings,
    pub idle_guard: IdleGuardSettings,
    pub secret_guard: SecretGuardSettings,
    /// Model price table keyed by model id or longest-prefix key; `default` is the fallback.
    pub prices: BTreeMap<String, ModelPrice>,
}

pub fn default_config() -> CtxraConfig {
    // Published standard rates of 2026-12-30: platform.claude.com and developers.openai.com pricing pages.
    let prices = BTreeMap::from(
        [
            ("claude-fable-5-2", ModelPrice::new(8.0, 40.0, 0.2, 10.0)),
            ("claude-fable-5-1", ModelPrice::new(10.0, 50.0, 0.25, 12.5)),
            ("claude-fable-5", ModelPrice::new(10.0, 50.0, 1.0, 12.5)),
            ("claude-opus-5-6", ModelPrice::new(4.0, 20.0, 0.2, 5.0)),
            ("claude-opus-5-5", ModelPrice::new(4.0, 20.0, 0.2, 5.0)),
            ("claude-opus-5", ModelPrice::new(5.0, 25.0, 0.5, 6.25)),
            ("claude-opus-4-8", ModelPrice::new(5.0, 25.0, 0.5, 6.25)),
            ("claude-opus-4-7", ModelPrice::new(5.0, 25.0, 0.5, 6.25)),
            ("claude-opus-4-6", ModelPrice::new(5.0, 25.0, 0.5, 6.25)),
            ("claude-opus-4-5", ModelPrice::new(5.0, 25.0, 0.5, 6.25)),
            ("claude-opus-4-1", ModelPrice::new(15.0, 75.0, 1.5, 18.75)),
            ("claude-opus-4", ModelPrice::new(15.0, 75.0, 1.5, 18.75)),
            ("claude-sonnet-5-6", ModelPrice::new(2.0, 10.0, 0.1, 2.5)),
            ("claude-sonnet-5-5", ModelPrice::new(2.0, 10.0, 0.1, 2.5)),
            ("claude-sonnet-5", ModelPrice::new(2.0, 10.0, 0.2, 2.5)),
            ("claude-sonnet-4-6", ModelPrice::new(3.0, 15.0, 0.3, 3.75)),
            ("claude-sonnet-4-5", ModelPrice::new(3.0, 15.0, 0.3, 3.75)),
            ("claude-sonnet-4", ModelPrice::new(3.0, 15.0, 0.3, 3.75)),
            (
                "claude-haiku-5-5",
                ModelPrice::new(0.1, 0.5, 0.01, 0.125)
                    .long(100000.0, ModelPrice::new(0.5, 2.5, 0.05, 0.625)),
            ),
            ("claude-haiku-4-5", ModelPrice::new(1.0, 5.0, 0.1, 1.25)),
            (
                "gpt-6.3-astra",
                ModelPrice::new(8.0, 40.0, 0.4, 10.0)
                    .long(272000.0, ModelPrice::new(16.0, 60.0, 0.8, 20.0)),
            ),
            (
                "gpt-6.2-astra",
                ModelPrice::new(8.0, 40.0, 0.4, 10.0)
                    .long(272000.0, ModelPrice::new(16.0, 60.0, 0.8, 20.0)),
            ),
            (
                "gpt-6-astra",
                ModelPrice::new(10.0, 50.0, 1.0, 12.5)
                    .long(272000.0, ModelPrice::new(20.0, 75.0, 2.0, 25.0)),
            ),
            (
                "gpt-6.2-sol",
                ModelPrice::new(2.0, 10.0, 0.1, 2.5)
                    .long(272000.0, ModelPrice::new(4.0, 15.0, 0.2, 5.0)),
            ),
            (
                "gpt-6.1-sol",
                ModelPrice::new(2.0, 10.0, 0.1, 2.5)
                    .long(272000.0, ModelPrice::new(4.0, 15.0, 0.2, 5.0)),
            ),
            (
                "gpt-6-sol",
                ModelPrice::new(2.0, 10.0, 0.2, 2.5)
                    .long(272000.0, ModelPrice::new(4.0, 15.0, 0.4, 5.0)),
            ),
            (
                "gpt-6.1-terra",
                ModelPrice::new(1.0, 5.0, 0.05, 1.25)
                    .long(272000.0, ModelPrice::new(2.0, 7.5, 0.1, 2.5)),
            ),
            (
                "gpt-6-luna",
                ModelPrice::new(0.1, 0.5, 0.01, 0.125)
                    .long(272000.0, ModelPrice::new(0.2, 0.75, 0.02, 0.25)),
            ),
            (
                "gpt-5.6-sol",
                ModelPrice::new(5.0, 30.0, 0.5, 6.25)
                    .long(272000.0, ModelPrice::new(10.0, 45.0, 1.0, 12.5)),
            ),
            (
                "gpt-5.6-terra",
                ModelPrice::new(2.0, 12.0, 0.2, 2.5)
                    .long(272000.0, ModelPrice::new(4.0, 18.0, 0.4, 5.0)),
            ),
            (
                "gpt-5.6-luna",
                ModelPrice::new(0.2, 1.2, 0.02, 0.25)
                    .long(272000.0, ModelPrice::new(0.4, 1.8, 0.04, 0.5)),
            ),
            (
                "gpt-5.5",
                ModelPrice::new(5.0, 30.0, 0.5, 5.0)
                    .long(272000.0, ModelPrice::new(10.0, 45.0, 1.0, 10.0)),
            ),
            (
                "gpt-5.4",
                ModelPrice::new(2.5, 15.0, 0.25, 2.5)
                    .long(272000.0, ModelPrice::new(5.0, 22.5, 0.5, 5.0)),
            ),
            ("gpt-5.4-mini", ModelPrice::new(0.75, 4.5, 0.075, 0.75)),
            ("gpt-5.4-nano", ModelPrice::new(0.2, 1.25, 0.02, 0.2)),
            ("gpt-5.2", ModelPrice::new(1.75, 14.0, 0.175, 1.75)),
            ("gpt-5-codex", ModelPrice::new(1.25, 10.0, 0.125, 1.25)),
            ("gpt-5-mini", ModelPrice::new(0.25, 2.0, 0.025, 0.25)),
            ("gpt-5", ModelPrice::new(1.25, 10.0, 0.125, 1.25)),
            ("gpt-4.1", ModelPrice::new(2.0, 8.0, 0.5, 2.0)),
            ("o3", ModelPrice::new(2.0, 8.0, 0.5, 2.0)),
            ("gemini-2.5-pro", ModelPrice::new(1.25, 10.0, 0.3125, 1.25)),
            ("gemini-2.5-flash", ModelPrice::new(0.3, 2.5, 0.075, 0.3)),
            ("default", ModelPrice::new(3.0, 15.0, 0.3, 3.75)),
        ]
        .map(|(model, price)| (model.to_string(), price)),
    );

    CtxraConfig {
        version: CONFIG_VERSION,
        data_dir: ".ctxra".to_string(),
        proxy: ProxySettings {
            host: "127.0.0.1".to_string(),
            port: 8787,
            upstream_url: "https://api.anthropic.com".to_string(),
            timeout_ms: 120_000.0,
        },
        budgets: BudgetCaps {
            daily_tokens: 2_000_000.0,
            monthly_tokens: 40_000_000.0,
            daily_usd: 25.0,
            monthly_usd: 400.0,
            warn_ratio: 0.8,
        },
        loop_guard: LoopGuardSettings {
            enabled: true,
            window_size: 64,
            ttl_ms: 10.0 * 60_000.0,
            repeat_threshold: 3,
            block_threshold: 5,
            min_step_chars: 24,
        },
        idle_guard: IdleGuardSettings {
            enabled: true,
            warn_after_minutes: 50.0,
            min_extra_usd: 1.0,
            pause_on_expired: false,
            auto_handoff: false,
        },
        secret_guard: SecretGuardSettings::default(),
        prices,
    }
}

pub fn default_config_path(cwd: &Path) -> PathBuf {
    cwd.join(".ctxra").join("config.json")
}

const PRICE_FIELDS: [&str; 4] = [
    "inputPerMTok",
    "outputPerMTok",
    "cacheReadPerMTok",
    "cacheWritePerMTok",
];

#[derive(Clone, Copy, Default)]
struct NumberOpts {
    min: Option<f64>,
    max: Option<f64>,
    integer: bool,
}

fn number_field(value: &Value, field: &str, opts: NumberOpts) -> Result<f64, String> {
    let n: f64 = match value {
        Value::Number(num) => num.as_f64().unwrap_or(f64::NAN),
        Value::String(s) if !s.trim().is_empty() => s.trim().parse::<f64>().unwrap_or(f64::NAN),
        _ => f64::NAN,
    };
    if !n.is_finite() {
        return Err(format!("{field} must be a finite number"));
    }
    if opts.integer && n.fract() != 0.0 {
        return Err(format!("{field} must be an integer"));
    }
    if let Some(min) = opts.min {
        if n < min {
            return Err(format!("{field} must be >= {}", fmt_config_number(min)));
        }
    }
    if let Some(max) = opts.max {
        if n > max {
            return Err(format!("{field} must be <= {}", fmt_config_number(max)));
        }
    }
    Ok(n)
}

fn string_field(value: &Value, field: &str) -> Result<String, String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Ok(s.trim().to_string()),
        _ => Err(format!("{field} must be a non-empty string")),
    }
}

fn url_field(value: &Value, field: &str) -> Result<String, String> {
    let raw = string_field(value, field)?;
    let parsed = Url::parse(&raw).map_err(|_| format!("{field} must be a valid URL"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("{field} must use http or https"));
    }
    Ok(raw.trim_end_matches('/').to_string())
}

fn as_object<'a>(
    value: &'a Value,
    field: &str,
    source: &str,
) -> Result<&'a serde_json::Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{source}: {field} must be an object"))
}

/// Merge a partial config (file contents, env-derived patch, or CLI overrides) onto a base config.
pub fn merge_config(
    base: &CtxraConfig,
    patch: &Value,
    source: &str,
) -> Result<CtxraConfig, String> {
    let mut out = base.clone();
    let obj = match patch.as_object() {
        Some(o) => o,
        None => return Ok(out),
    };

    if let Some(v) = obj.get("dataDir") {
        out.data_dir = string_field(v, &format!("{source}: dataDir"))?;
    }

    if let Some(v) = obj.get("proxy") {
        let p = as_object(v, "proxy", source)?;
        if let Some(v) = p.get("host") {
            out.proxy.host = string_field(v, &format!("{source}: proxy.host"))?;
        }
        if let Some(v) = p.get("port") {
            let n = number_field(
                v,
                &format!("{source}: proxy.port"),
                NumberOpts {
                    integer: true,
                    min: Some(0.0),
                    max: Some(65535.0),
                },
            )?;
            out.proxy.port = n as u16;
        }
        if let Some(v) = p.get("upstreamUrl") {
            out.proxy.upstream_url = url_field(v, &format!("{source}: proxy.upstreamUrl"))?;
        }
        if let Some(v) = p.get("timeoutMs") {
            out.proxy.timeout_ms = number_field(
                v,
                &format!("{source}: proxy.timeoutMs"),
                NumberOpts {
                    min: Some(1.0),
                    ..Default::default()
                },
            )?;
        }
    }

    if let Some(v) = obj.get("budgets") {
        let b = as_object(v, "budgets", source)?;
        if let Some(v) = b.get("dailyTokens") {
            out.budgets.daily_tokens = number_field(
                v,
                &format!("{source}: budgets.dailyTokens"),
                NumberOpts {
                    min: Some(1.0),
                    ..Default::default()
                },
            )?;
        }
        if let Some(v) = b.get("monthlyTokens") {
            out.budgets.monthly_tokens = number_field(
                v,
                &format!("{source}: budgets.monthlyTokens"),
                NumberOpts {
                    min: Some(1.0),
                    ..Default::default()
                },
            )?;
        }
        if let Some(v) = b.get("dailyUsd") {
            out.budgets.daily_usd = number_field(
                v,
                &format!("{source}: budgets.dailyUsd"),
                NumberOpts {
                    min: Some(0.0),
                    ..Default::default()
                },
            )?;
        }
        if let Some(v) = b.get("monthlyUsd") {
            out.budgets.monthly_usd = number_field(
                v,
                &format!("{source}: budgets.monthlyUsd"),
                NumberOpts {
                    min: Some(0.0),
                    ..Default::default()
                },
            )?;
        }
        if let Some(v) = b.get("warnRatio") {
            out.budgets.warn_ratio = number_field(
                v,
                &format!("{source}: budgets.warnRatio"),
                NumberOpts {
                    min: Some(0.0),
                    max: Some(1.0),
                    ..Default::default()
                },
            )?;
        }
    }

    if let Some(v) = obj.get("loopGuard") {
        let l = as_object(v, "loopGuard", source)?;
        if let Some(v) = l.get("enabled") {
            match v {
                Value::Bool(b) => out.loop_guard.enabled = *b,
                _ => return Err(format!("{source}: loopGuard.enabled must be a boolean")),
            }
        }
        if let Some(v) = l.get("windowSize") {
            out.loop_guard.window_size = number_field(
                v,
                &format!("{source}: loopGuard.windowSize"),
                NumberOpts {
                    integer: true,
                    min: Some(1.0),
                    ..Default::default()
                },
            )? as u64;
        }
        if let Some(v) = l.get("ttlMs") {
            out.loop_guard.ttl_ms = number_field(
                v,
                &format!("{source}: loopGuard.ttlMs"),
                NumberOpts {
                    min: Some(1.0),
                    ..Default::default()
                },
            )?;
        }
        if let Some(v) = l.get("repeatThreshold") {
            out.loop_guard.repeat_threshold = number_field(
                v,
                &format!("{source}: loopGuard.repeatThreshold"),
                NumberOpts {
                    integer: true,
                    min: Some(1.0),
                    ..Default::default()
                },
            )? as u64;
        }
        if let Some(v) = l.get("blockThreshold") {
            out.loop_guard.block_threshold = number_field(
                v,
                &format!("{source}: loopGuard.blockThreshold"),
                NumberOpts {
                    integer: true,
                    min: Some(1.0),
                    ..Default::default()
                },
            )? as u64;
        }
        if let Some(v) = l.get("minStepChars") {
            out.loop_guard.min_step_chars = number_field(
                v,
                &format!("{source}: loopGuard.minStepChars"),
                NumberOpts {
                    integer: true,
                    min: Some(0.0),
                    ..Default::default()
                },
            )? as u64;
        }
    }

    if let Some(v) = obj.get("secretGuard") {
        if let Some(mode) = as_object(v, "secretGuard", source)?.get("mode") {
            out.secret_guard.mode = serde_json::from_value(mode.clone()).map_err(|_| {
                format!("{source}: secretGuard.mode must be \"off\", \"warn\" or \"block\"")
            })?;
        }
    }

    if let Some(v) = obj.get("idleGuard") {
        let g = as_object(v, "idleGuard", source)?;
        let guard = &mut out.idle_guard;
        for (field, target) in [
            ("enabled", &mut guard.enabled),
            ("pauseOnExpired", &mut guard.pause_on_expired),
            ("autoHandoff", &mut guard.auto_handoff),
        ] {
            match g.get(field) {
                None => {}
                Some(Value::Bool(b)) => *target = *b,
                Some(_) => return Err(format!("{source}: idleGuard.{field} must be a boolean")),
            }
        }
        for (field, target) in [
            ("warnAfterMinutes", &mut guard.warn_after_minutes),
            ("minExtraUsd", &mut guard.min_extra_usd),
        ] {
            if let Some(v) = g.get(field) {
                *target = number_field(
                    v,
                    &format!("{source}: idleGuard.{field}"),
                    NumberOpts {
                        min: Some(0.0),
                        ..Default::default()
                    },
                )?;
            }
        }
    }

    if let Some(v) = obj.get("prices") {
        let p = as_object(v, "prices", source)?;
        for (key, value) in p.iter() {
            let row = value
                .as_object()
                .ok_or_else(|| format!("{source}: prices.{key} must be an object"))?;
            let fallback = out
                .prices
                .get(key)
                .or_else(|| out.prices.get("default"))
                .cloned()
                .ok_or_else(|| format!("{source}: prices.default is missing"))?;
            let mut merged = fallback;
            for field in PRICE_FIELDS {
                if let Some(v) = row.get(field) {
                    let n = number_field(
                        v,
                        &format!("{source}: prices.{key}.{field}"),
                        NumberOpts {
                            min: Some(0.0),
                            ..Default::default()
                        },
                    )?;
                    match field {
                        "inputPerMTok" => merged.input_per_m_tok = n,
                        "outputPerMTok" => merged.output_per_m_tok = n,
                        "cacheReadPerMTok" => merged.cache_read_per_m_tok = n,
                        "cacheWritePerMTok" => merged.cache_write_per_m_tok = n,
                        _ => {}
                    }
                }
            }
            match row.get("longContext") {
                None => {}
                Some(Value::Null) => merged.long_context = None, // one flat price for this model
                Some(value) => {
                    let name = format!("{source}: prices.{key}.longContext");
                    let tier = value
                        .as_object()
                        .ok_or_else(|| format!("{name} must be an object or null"))?;
                    let mut long = merged.long_context.clone().unwrap_or(LongContextPrice {
                        over_prompt_tokens: f64::NAN,
                        input_per_m_tok: merged.input_per_m_tok,
                        output_per_m_tok: merged.output_per_m_tok,
                        cache_read_per_m_tok: merged.cache_read_per_m_tok,
                        cache_write_per_m_tok: merged.cache_write_per_m_tok,
                    });
                    for (field, slot) in [
                        ("overPromptTokens", &mut long.over_prompt_tokens),
                        ("inputPerMTok", &mut long.input_per_m_tok),
                        ("outputPerMTok", &mut long.output_per_m_tok),
                        ("cacheReadPerMTok", &mut long.cache_read_per_m_tok),
                        ("cacheWritePerMTok", &mut long.cache_write_per_m_tok),
                    ] {
                        if let Some(v) = tier.get(field) {
                            let opts = NumberOpts {
                                min: Some(0.0),
                                ..Default::default()
                            };
                            *slot = number_field(v, &format!("{name}.{field}"), opts)?;
                        }
                    }
                    if long.over_prompt_tokens.is_nan() {
                        return Err(format!("{name}.overPromptTokens must be a finite number"));
                    }
                    merged.long_context = Some(long);
                }
            }
            out.prices.insert(key.clone(), merged);
        }
    }

    Ok(out)
}

fn env_patch(env: &HashMap<String, String>) -> Value {
    let mut patch = serde_json::Map::new();
    let get = |key: &str| -> Option<String> { env.get(key).filter(|v| !v.is_empty()).cloned() };

    if let Some(v) = get("CTXRA_DATA_DIR") {
        patch.insert("dataDir".to_string(), Value::String(v));
    }

    let mut proxy = serde_json::Map::new();
    if let Some(v) = get("CTXRA_HOST") {
        proxy.insert("host".to_string(), Value::String(v));
    }
    if let Some(v) = get("CTXRA_PORT") {
        proxy.insert("port".to_string(), Value::String(v));
    }
    if let Some(v) = get("CTXRA_UPSTREAM_URL") {
        proxy.insert("upstreamUrl".to_string(), Value::String(v));
    }
    if let Some(v) = get("CTXRA_TIMEOUT_MS") {
        proxy.insert("timeoutMs".to_string(), Value::String(v));
    }
    if !proxy.is_empty() {
        patch.insert("proxy".to_string(), Value::Object(proxy));
    }

    let mut budgets = serde_json::Map::new();
    if let Some(v) = get("CTXRA_DAILY_TOKENS") {
        budgets.insert("dailyTokens".to_string(), Value::String(v));
    }
    if let Some(v) = get("CTXRA_MONTHLY_TOKENS") {
        budgets.insert("monthlyTokens".to_string(), Value::String(v));
    }
    if let Some(v) = get("CTXRA_DAILY_USD") {
        budgets.insert("dailyUsd".to_string(), Value::String(v));
    }
    if let Some(v) = get("CTXRA_MONTHLY_USD") {
        budgets.insert("monthlyUsd".to_string(), Value::String(v));
    }
    if let Some(v) = get("CTXRA_WARN_RATIO") {
        budgets.insert("warnRatio".to_string(), Value::String(v));
    }
    if !budgets.is_empty() {
        patch.insert("budgets".to_string(), Value::Object(budgets));
    }

    Value::Object(patch)
}

#[derive(Clone, Debug, Default)]
pub struct LoadConfigOptions<'a> {
    pub cwd: PathBuf,
    pub config_path: Option<&'a str>,
    /// `None` reads the process environment; tests pass an explicit map.
    pub env: Option<&'a HashMap<String, String>>,
    pub overrides: Option<&'a Value>,
}

#[derive(Clone, Debug)]
pub struct LoadedConfig {
    pub config: CtxraConfig,
    pub config_path: PathBuf,
    pub file_exists: bool,
    /// Names in the config file that Ctxra does not know, such as `budgets.dailyUSD`. They have no effect.
    pub unknown_settings: Vec<String>,
}

fn resolve_from(cwd: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn unknown_settings(file: &Value) -> Vec<String> {
    fn visit(value: &Value, known: &Value, row: &Value, prefix: &str, unknown: &mut Vec<String>) {
        for (key, child) in value.as_object().into_iter().flatten() {
            let name = format!("{prefix}{key}");
            let inner = match prefix {
                "prices." => Some(row),
                _ => known.get(key),
            };
            match inner {
                None => unknown.push(name),
                Some(inner) if inner.is_object() => {
                    visit(child, inner, row, &format!("{name}."), unknown)
                }
                Some(_) => {}
            }
        }
    }
    let mut row = serde_json::Map::new();
    for field in PRICE_FIELDS {
        row.insert(field.to_string(), Value::Null);
    }
    let mut long = row.clone();
    long.insert("overPromptTokens".to_string(), Value::Null);
    row.insert("longContext".to_string(), Value::Object(long));

    let known = serde_json::to_value(default_config()).unwrap_or_default();
    let mut unknown = Vec::new();
    visit(file, &known, &Value::Object(row), "", &mut unknown);
    unknown
}

/// Load config with the precedence: defaults < `.ctxra/config.json` < `CTXRA_*` env vars < explicit overrides.
pub fn load_config(options: &LoadConfigOptions) -> Result<LoadedConfig, String> {
    let cwd = options.cwd.clone();
    let config_path = match options.config_path {
        Some(p) => resolve_from(&cwd, p),
        None => default_config_path(&cwd),
    };

    let mut config = default_config();
    let mut file_exists = false;
    let mut unknown = Vec::new();

    if config_path.exists() {
        file_exists = true;
        let raw = std::fs::read_to_string(&config_path)
            .map_err(|e| format!("Cannot read {}: {e}", config_path.display()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("Invalid JSON in {}: {e}", config_path.display()))?;
        if !parsed.is_object() {
            return Err(format!(
                "Config at {} must be a JSON object",
                config_path.display()
            ));
        }
        config = merge_config(&config, &parsed, &config_path.display().to_string())?;
        unknown = unknown_settings(&parsed);
    }

    let process_env: HashMap<String, String>;
    let env: &HashMap<String, String> = match options.env {
        Some(e) => e,
        None => {
            process_env = std::env::vars().collect();
            &process_env
        }
    };
    config = merge_config(&config, &env_patch(env), "environment")?;
    if let Some(overrides) = options.overrides {
        config = merge_config(&config, overrides, "CLI flags")?;
    }

    // A block threshold below the warn threshold would make `warn` unreachable.
    config.loop_guard.block_threshold = config
        .loop_guard
        .block_threshold
        .max(config.loop_guard.repeat_threshold);

    Ok(LoadedConfig {
        config,
        config_path,
        file_exists,
        unknown_settings: unknown,
    })
}

#[derive(Clone, Debug)]
pub struct ResolvedPrice {
    pub model: String,
    /// The key in the price table that matched, or `default`.
    pub matched: String,
    pub price: ModelPrice,
    /// true when the model fell back to `prices.default`.
    pub estimated: bool,
}

/// Resolve a model id against the price table: exact match, then the longest
/// prefix match (so dated snapshots like `claude-sonnet-4-5-20250929` resolve),
/// then `default`.
pub fn resolve_price(config: &CtxraConfig, model: &str) -> ResolvedPrice {
    if let Some(exact) = config.prices.get(model) {
        return ResolvedPrice {
            model: model.to_string(),
            matched: model.to_string(),
            price: exact.clone(),
            estimated: false,
        };
    }

    let lower = model.to_lowercase();
    let mut best: Option<&String> = None;
    for key in config.prices.keys() {
        if key == "default" {
            continue;
        }
        if lower.starts_with(&key.to_lowercase()) {
            if best.map_or(true, |b| key.len() > b.len()) {
                best = Some(key);
            }
        }
    }
    if let Some(key) = best {
        if let Some(price) = config.prices.get(key) {
            return ResolvedPrice {
                model: model.to_string(),
                matched: key.clone(),
                price: price.clone(),
                estimated: false,
            };
        }
    }
    let fallback = config
        .prices
        .get("default")
        .cloned()
        .unwrap_or_else(|| default_config().prices["default"].clone());
    ResolvedPrice {
        model: model.to_string(),
        matched: "default".to_string(),
        price: fallback,
        estimated: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let tag = format!(
            "{}-{}",
            tag,
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(format!(
            "ctxra-config-{}-{}-{}",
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

    fn empty_env() -> HashMap<String, String> {
        HashMap::new()
    }

    #[test]
    fn default_config_has_sane_local_defaults_and_a_default_price_row() {
        let config = default_config();
        assert_eq!(config.proxy.host, "127.0.0.1");
        assert_eq!(config.proxy.port, 8787);
        assert_eq!(config.proxy.upstream_url, "https://api.anthropic.com");
        assert!(config.budgets.daily_tokens > 0.0);
        assert!(config.budgets.monthly_tokens > config.budgets.daily_tokens);
        assert!(config.budgets.monthly_usd > config.budgets.daily_usd);
        assert!(config.loop_guard.enabled);
        assert!(config.loop_guard.block_threshold > config.loop_guard.repeat_threshold);
        assert!(config.prices.contains_key("default"));
        assert!(config.prices.contains_key("claude-sonnet-4-5"));
    }

    #[test]
    fn load_config_missing_file_falls_back_to_defaults() {
        let dir = temp_dir("missing");
        let env = empty_env();
        let loaded = load_config(&LoadConfigOptions {
            cwd: dir.clone(),
            config_path: None,
            env: Some(&env),
            overrides: None,
        })
        .unwrap();
        assert!(!loaded.file_exists);
        assert_eq!(loaded.config_path, default_config_path(&dir));
        assert_eq!(loaded.config.proxy.port, 8787);
    }

    #[test]
    fn load_config_file_overrides_defaults_and_env_overrides_file() {
        let dir = temp_dir("precedence");
        std::fs::create_dir_all(dir.join(".ctxra")).unwrap();
        std::fs::write(
            dir.join(".ctxra").join("config.json"),
            serde_json::to_string(&json!({
                "proxy": {"port": 9100, "upstreamUrl": "https://api.openai.com/"},
                "budgets": {"dailyUsd": 1.5, "warnRatio": 0.5}
            }))
            .unwrap(),
        )
        .unwrap();

        let env = empty_env();
        let from_file = load_config(&LoadConfigOptions {
            cwd: dir.clone(),
            config_path: None,
            env: Some(&env),
            overrides: None,
        })
        .unwrap();
        assert!(from_file.file_exists);
        assert_eq!(from_file.config.proxy.port, 9100);
        assert_eq!(
            from_file.config.proxy.upstream_url,
            "https://api.openai.com"
        );
        assert_eq!(from_file.config.budgets.daily_usd, 1.5);
        assert_eq!(from_file.config.proxy.host, "127.0.0.1");

        let mut env2 = HashMap::new();
        env2.insert("CTXRA_PORT".to_string(), "9200".to_string());
        env2.insert("CTXRA_DAILY_USD".to_string(), "2.25".to_string());
        let from_env = load_config(&LoadConfigOptions {
            cwd: dir.clone(),
            config_path: None,
            env: Some(&env2),
            overrides: None,
        })
        .unwrap();
        assert_eq!(from_env.config.proxy.port, 9200);
        assert_eq!(from_env.config.budgets.daily_usd, 2.25);
        assert_eq!(from_env.config.budgets.warn_ratio, 0.5);
    }

    #[test]
    fn load_config_cli_overrides_win_over_env_and_file() {
        let dir = temp_dir("overrides");
        let mut env = HashMap::new();
        env.insert("CTXRA_DAILY_USD".to_string(), "9".to_string());
        let overrides = json!({"budgets": {"dailyUsd": 3}, "proxy": {"port": 0}});
        let loaded = load_config(&LoadConfigOptions {
            cwd: dir,
            config_path: None,
            env: Some(&env),
            overrides: Some(&overrides),
        })
        .unwrap();
        assert_eq!(loaded.config.budgets.daily_usd, 3.0);
        assert_eq!(loaded.config.proxy.port, 0);
    }

    #[test]
    fn load_config_lists_names_it_does_not_know() {
        let dir = temp_dir("unknown");
        let path = dir.join("config.json");
        let load = |config: &Value| {
            std::fs::write(&path, config.to_string()).unwrap();
            load_config(&LoadConfigOptions {
                cwd: dir.clone(),
                config_path: Some("config.json"),
                env: Some(&empty_env()),
                overrides: None,
            })
            .unwrap()
            .unknown_settings
        };
        let own = serde_json::to_value(default_config()).unwrap();
        assert!(load(&own).is_empty(), "what `ctxra init` writes is known");
        let config = json!({
            "budgets": {"dailyUSD": 1, "dailyUsd": 1},
            "loopguard": {"enabled": false},
            "prices": {"my-model": {"input": 1, "longContext": {"over": 1, "overPromptTokens": 5}}},
        });
        assert_eq!(
            load(&config),
            [
                "budgets.dailyUSD",
                "loopguard",
                "prices.my-model.input",
                "prices.my-model.longContext.over"
            ]
        );
    }

    #[test]
    fn load_config_rejects_invalid_values_with_the_field_name() {
        let dir = temp_dir("invalid");
        std::fs::create_dir_all(dir.join(".ctxra")).unwrap();
        let cfg = dir.join(".ctxra").join("config.json");
        let env = empty_env();

        std::fs::write(&cfg, r#"{"proxy": {"port": "eighty"}}"#).unwrap();
        let err = load_config(&LoadConfigOptions {
            cwd: dir.clone(),
            config_path: None,
            env: Some(&env),
            overrides: None,
        })
        .unwrap_err();
        assert!(err.contains("proxy.port"), "{err}");

        std::fs::write(&cfg, r#"{"proxy": {"upstreamUrl": "ftp://x"}}"#).unwrap();
        let err = load_config(&LoadConfigOptions {
            cwd: dir.clone(),
            config_path: None,
            env: Some(&env),
            overrides: None,
        })
        .unwrap_err();
        assert!(err.contains("http or https"), "{err}");

        std::fs::write(&cfg, "{ not json").unwrap();
        let err = load_config(&LoadConfigOptions {
            cwd: dir,
            config_path: None,
            env: Some(&env),
            overrides: None,
        })
        .unwrap_err();
        assert!(err.contains("Invalid JSON"), "{err}");
    }

    #[test]
    fn secret_guard_mode_is_off_by_default_and_only_takes_known_modes() {
        let merge = |mode: &str| {
            let patch = serde_json::json!({"secretGuard": {"mode": mode}});
            merge_config(&default_config(), &patch, "test")
        };
        assert_eq!(default_config().secret_guard.mode, SecretGuardMode::Off);
        assert_eq!(
            merge("warn").unwrap().secret_guard.mode,
            SecretGuardMode::Warn
        );
        assert_eq!(
            merge("on").unwrap_err(),
            "test: secretGuard.mode must be \"off\", \"warn\" or \"block\""
        );
    }

    #[test]
    fn idle_guard_fields_are_merged_and_checked() {
        let merge = |guard: Value| {
            merge_config(
                &default_config(),
                &serde_json::json!({"idleGuard": guard}),
                "test",
            )
        };
        let guard = merge(serde_json::json!({"pauseOnExpired": true, "minExtraUsd": 2}))
            .unwrap()
            .idle_guard;
        assert!(guard.enabled && guard.pause_on_expired && !guard.auto_handoff);
        assert_eq!((guard.warn_after_minutes, guard.min_extra_usd), (50.0, 2.0));
        assert_eq!(
            merge(serde_json::json!({"pauseOnExpired": "yes"})).unwrap_err(),
            "test: idleGuard.pauseOnExpired must be a boolean"
        );
        assert!(merge(serde_json::json!({"minExtraUsd": -1})).is_err());
    }

    #[test]
    fn block_threshold_is_never_below_repeat_threshold() {
        let dir = temp_dir("clamp");
        let env = empty_env();
        let overrides = json!({"loopGuard": {"repeatThreshold": 6, "blockThreshold": 2}});
        let loaded = load_config(&LoadConfigOptions {
            cwd: dir,
            config_path: None,
            env: Some(&env),
            overrides: Some(&overrides),
        })
        .unwrap();
        assert_eq!(loaded.config.loop_guard.block_threshold, 6);
    }

    #[test]
    fn partial_price_rows_inherit_from_the_existing_row() {
        let base = default_config();
        let merged = merge_config(
            &base,
            &json!({"prices": {"my-model": {"inputPerMTok": 1}}}),
            "config",
        )
        .unwrap();
        assert_eq!(merged.prices["my-model"].input_per_m_tok, 1.0);
        assert_eq!(
            merged.prices["my-model"].output_per_m_tok,
            base.prices["default"].output_per_m_tok
        );
    }

    #[test]
    fn long_context_can_be_overridden_removed_or_added() {
        let merged = merge_config(
            &default_config(),
            &json!({"prices": {
                "claude-haiku-5-5": {"longContext": {"inputPerMTok": 0.4}},
                "gpt-5.5": {"longContext": null},
                "my-model": {"inputPerMTok": 1, "longContext": {"overPromptTokens": 1000, "outputPerMTok": 99}},
            }}),
            "test",
        )
        .unwrap();
        let long = |model: &str| resolve_price(&merged, model).price.long_context.clone();
        let haiku = long("claude-haiku-5-5").unwrap();
        assert_eq!(haiku.input_per_m_tok, 0.4);
        assert_eq!(haiku.over_prompt_tokens, 100_000.0);
        assert!(long("gpt-5.5").is_none());
        let mine = long("my-model").unwrap();
        assert_eq!((mine.input_per_m_tok, mine.output_per_m_tok), (1.0, 99.0));

        let error = merge_config(
            &default_config(),
            &json!({"prices": {"my-model": {"longContext": {"inputPerMTok": 1}}}}),
            "test",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("longContext.overPromptTokens"),
            "{error}"
        );
    }

    #[test]
    fn current_models_have_their_own_price_row() {
        let config = default_config();
        for model in [
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "claude-haiku-5-5",
            "gpt-6.3-astra",
        ] {
            assert!(!resolve_price(&config, model).estimated, "{model}");
        }
    }

    #[test]
    fn resolve_price_exact_longest_prefix_and_default() {
        let config = default_config();

        let exact = resolve_price(&config, "claude-sonnet-4-5");
        assert_eq!(exact.matched, "claude-sonnet-4-5");
        assert!(!exact.estimated);

        let dated = resolve_price(&config, "claude-sonnet-4-5-20250929");
        assert_eq!(dated.matched, "claude-sonnet-4-5");
        assert!(!dated.estimated);
        assert_eq!(
            resolve_price(&config, "claude-opus-4-5-20260101").matched,
            "claude-opus-4-5"
        );

        let unknown = resolve_price(&config, "some-local-model");
        assert_eq!(unknown.matched, "default");
        assert!(unknown.estimated);
        assert!(unknown.price.input_per_m_tok > 0.0);
    }

    #[test]
    fn default_config_serializes_with_js_style_numbers() {
        let text = serde_json::to_string_pretty(&default_config()).unwrap();
        assert!(text.contains("\"dailyUsd\": 25"), "{text}");
        assert!(text.contains("\"port\": 8787"));
        assert!(!text.contains("25.0"), "{text}");
    }
}
