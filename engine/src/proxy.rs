//! `axum` reverse proxy: metered/guarded model API endpoints, health and
//! metrics endpoints, and transparent passthrough for everything else.

use crate::claude_audit::claude_config_dir;
use crate::config::SecretGuardMode;
use crate::config::{CtxraConfig, CTXRA_VERSION};
use crate::finops::{
    clean_id, normalize_usage, Action, Caller, DecisionReason, FinOpsEngine, FinOpsEngineOptions,
    FinOpsSnapshot, NormalizedUsage, PreflightResult, RecordOptions, RecordOutcome,
};
use crate::handoff_store::HandoffStore;
use crate::idle_handoff::{draft_idle_handoff, new_session_command, typed_request_of};
use crate::request_guard::RequestSecretGuard;
use crate::tokens::{canonical_json, estimate_tokens, js_f64_string, short_hash, TokenCounter};
use crate::util::{iso_string, now_ms};
use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{json, Map, Value};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

/// POST endpoints whose JSON bodies/responses are metered and guarded.
pub const METERED_PATHS: [&str; 3] = ["/v1/messages", "/v1/chat/completions", "/v1/responses"];

const HOP_BY_HOP_HEADERS: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;
const MAX_RESPONSE_CAPTURE_BYTES: usize = 32 * 1024 * 1024;
/// One stream event larger than this is passed through but not read.
const MAX_SSE_LINE_BYTES: usize = 4 * 1024 * 1024;

/* -------------------------------------------------------------------------- */
/*                                   logging                                  */
/* -------------------------------------------------------------------------- */

#[derive(Clone, Debug)]
pub struct ProxyRequestLog {
    pub method: String,
    pub path: String,
    pub status: u16,
    pub action: Action,
    pub model: Option<String>,
    pub tokens: Option<f64>,
    pub cost_usd: Option<f64>,
    pub cache_hit_ratio: Option<f64>,
    pub repeats: Option<u64>,
    /// Estimated extra cost because the session's prompt cache had expired.
    pub idle_extra_usd: f64,
    /// Opens a new session instead of continuing one whose cache has expired.
    pub new_session_command: Option<String>,
    pub duration_ms: f64,
    pub blocked_by: Option<Vec<String>>,
}

#[derive(Clone, Debug)]
pub struct ProxyErrorLog {
    pub path: String,
    pub message: String,
}

/// Credentials found in a request, reported once per session.
#[derive(Clone, Debug)]
pub struct ProxySecretLog {
    pub path: String,
    pub action: &'static str,
    pub rules: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum ProxyLogEvent {
    Request(ProxyRequestLog),
    Error(ProxyErrorLog),
    Secret(ProxySecretLog),
}

pub type ProxyLogger = Arc<dyn Fn(ProxyLogEvent) + Send + Sync>;

fn round_ms(value: f64) -> String {
    format!("{}", value.round() as i64)
}

pub fn format_log_event(event: &ProxyLogEvent) -> String {
    let ts = iso_string(now_ms());
    match event {
        ProxyLogEvent::Secret(e) => format!(
            "[{}] secret guard {} ({}): {}",
            ts,
            e.path,
            e.action,
            e.rules.join(",")
        ),
        ProxyLogEvent::Error(e) => format!("[{}] upstream error {}: {}", ts, e.path, e.message),
        ProxyLogEvent::Request(r) => {
            let mut parts: Vec<String> = vec![format!(
                "[{}] {} {} → {} ({})",
                ts,
                r.method,
                r.path,
                r.status,
                r.action.as_str()
            )];
            if let Some(model) = &r.model {
                if !model.is_empty() {
                    parts.push(format!("model={}", model));
                }
            }
            if let Some(tokens) = r.tokens {
                parts.push(format!("tokens={}", js_f64_string(tokens)));
            }
            if let Some(cost) = r.cost_usd {
                parts.push(format!("cost=${:.6}", cost));
            }
            if let Some(ratio) = r.cache_hit_ratio {
                parts.push(format!("cache={:.0}%", ratio * 100.0));
            }
            if r.idle_extra_usd > 0.0 {
                parts.push(format!("cache-expired=+${:.2}", r.idle_extra_usd));
            }
            if let Some(repeats) = r.repeats {
                if repeats > 1 {
                    parts.push(format!("repeats={}", repeats));
                }
            }
            parts.push(format!("{}ms", round_ms(r.duration_ms)));
            if let Some(blocked) = &r.blocked_by {
                if !blocked.is_empty() {
                    parts.push(format!("blocked={}", blocked.join(",")));
                }
            }
            if let Some(command) = &r.new_session_command {
                parts.push(format!("· new session instead: {command}"));
            }
            parts.join(" ")
        }
    }
}

/* -------------------------------------------------------------------------- */
/*                                   options                                  */
/* -------------------------------------------------------------------------- */

#[derive(Clone)]
pub struct ProxyOptions {
    pub config: CtxraConfig,
    pub engine: Option<Arc<FinOpsEngine>>,
    pub data_dir: Option<std::path::PathBuf>,
    pub cwd: Option<std::path::PathBuf>,
    pub logger: Option<ProxyLogger>,
    pub now: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
    pub host: Option<String>,
    pub port: Option<u16>,
    /// Where Claude Code keeps its session logs, for `idleGuard.autoHandoff`.
    pub claude_dir: Option<std::path::PathBuf>,
}

impl ProxyOptions {
    pub fn new(config: CtxraConfig) -> Self {
        ProxyOptions {
            config,
            engine: None,
            data_dir: None,
            cwd: None,
            logger: None,
            now: None,
            host: None,
            port: None,
            claude_dir: None,
        }
    }
}

#[derive(Clone)]
struct ProxyState {
    config: CtxraConfig,
    engine: Arc<FinOpsEngine>,
    secrets: Arc<RequestSecretGuard>,
    logger: ProxyLogger,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    started_at: i64,
    upstream_base: String,
    upstream_display: String,
    claude_dir: std::path::PathBuf,
    client: reqwest::Client,
}

/* -------------------------------------------------------------------------- */
/*                                   helpers                                  */
/* -------------------------------------------------------------------------- */

fn parse_upstream(upstream_url: &str) -> (String, String) {
    let base = upstream_url.trim_end_matches('/').to_string();
    let display = match url::Url::parse(upstream_url) {
        Ok(parsed) => {
            let scheme = parsed.scheme();
            let host = parsed.host_str().unwrap_or("");
            let host_with_port = match parsed.port() {
                Some(port) => format!("{}:{}", host, port),
                None => host.to_string(),
            };
            let path = parsed.path().trim_end_matches('/');
            format!("{}://{}{}", scheme, host_with_port, path)
        }
        Err(_) => base.clone(),
    };
    (base, display)
}

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn json_response(
    status: StatusCode,
    body: &Value,
    extra: &[(&str, String)],
    pretty: bool,
) -> Response {
    let text = if pretty {
        serde_json::to_string_pretty(body).unwrap_or_else(|_| "{}".to_string())
    } else {
        serde_json::to_string(body).unwrap_or_else(|_| "{}".to_string())
    };
    let bytes = format!("{}\n", text).into_bytes();
    let mut headers = HeaderMap::new();
    headers.insert(
        "content-type",
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert("content-length", header_value(&bytes.len().to_string()));
    for (name, value) in extra {
        if let Ok(hn) = HeaderName::from_bytes(name.as_bytes()) {
            headers.insert(hn, header_value(value));
        }
    }
    response_with(status.as_u16(), headers, Body::from(bytes))
}

fn text_response(status: StatusCode, content_type: &str, body: String) -> Response {
    let bytes = body.into_bytes();
    let mut headers = HeaderMap::new();
    headers.insert("content-type", header_value(content_type));
    headers.insert("content-length", header_value(&bytes.len().to_string()));
    response_with(status.as_u16(), headers, Body::from(bytes))
}

fn response_with(status: u16, headers: HeaderMap, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    *response.headers_mut() = headers;
    response
}

fn error_body(kind: &str, message: &str, extra: Option<Map<String, Value>>) -> Value {
    let mut err = Map::new();
    err.insert("type".to_string(), Value::String(kind.to_string()));
    err.insert("message".to_string(), Value::String(message.to_string()));
    if let Some(extra) = extra {
        for (k, v) in extra {
            err.insert(k, v);
        }
    }
    let mut root = Map::new();
    root.insert("type".to_string(), Value::String("error".to_string()));
    root.insert("error".to_string(), Value::Object(err));
    Value::Object(root)
}

fn forwardable_request_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if lower == "host"
            || lower == "content-length"
            || lower == "accept-encoding"
            || HOP_BY_HOP_HEADERS.contains(&lower.as_str())
        {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    // Ask for an uncompressed body so usage can be read for metering.
    out.insert("accept-encoding", HeaderValue::from_static("identity"));
    out
}

fn copy_response_headers(headers: &reqwest::header::HeaderMap, drop: &[&str]) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if HOP_BY_HOP_HEADERS.contains(&lower.as_str()) || drop.contains(&lower.as_str()) {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

fn insert_headers(headers: &mut HeaderMap, extra: &[(String, String)]) {
    for (name, value) in extra {
        if let Ok(hn) = HeaderName::from_bytes(name.as_bytes()) {
            headers.insert(hn, header_value(value));
        }
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn uptime_seconds(state: &ProxyState) -> f64 {
    (((state.now)() - state.started_at) as f64 / 1000.0 * 10.0).round() / 10.0
}

/* -------------------------------------------------------------------------- */
/*                              SSE usage capture                             */
/* -------------------------------------------------------------------------- */

const USAGE_KEYS: [&str; 9] = [
    "input_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "cache_creation",
    "prompt_tokens",
    "completion_tokens",
    "prompt_tokens_details",
    "input_tokens_details",
];

/// Reads usage out of an SSE stream line by line, so streams of any length are
/// metered. Understands Anthropic `message_start` / `message_delta`, OpenAI chat
/// final chunks, and OpenAI Responses `response.completed` events, and counts the
/// streamed text for when the provider's final numbers never arrive.
#[derive(Default)]
pub struct SseUsageMeter {
    merged: Map<String, Value>,
    output: TokenCounter,
    line: Vec<u8>,
    skipping: bool,
    found: bool,
    /// The provider sent its last event, so nothing is missing even if the client hangs up now.
    ended: bool,
}

impl SseUsageMeter {
    pub fn push(&mut self, chunk: &[u8]) {
        let mut rest = chunk;
        while let Some(end) = rest.iter().position(|byte| *byte == b'\n') {
            if !self.skipping {
                self.line.extend_from_slice(&rest[..end]);
                self.consume_line();
            }
            self.line.clear();
            self.skipping = false;
            rest = &rest[end + 1..];
        }
        if !self.skipping {
            self.line.extend_from_slice(rest);
        }
        if self.line.len() > MAX_SSE_LINE_BYTES {
            self.line = Vec::new();
            self.skipping = true;
        }
    }

    fn flush(&mut self) {
        self.consume_line();
        self.line.clear();
    }

    pub fn ended(&mut self) -> bool {
        self.flush();
        self.ended
    }

    /// Usage the provider reported so far.
    pub fn reported(&mut self) -> Option<NormalizedUsage> {
        self.flush();
        self.found
            .then(|| normalize_usage(Some(&Value::Object(self.merged.clone()))))
    }

    /// What to charge: the reported numbers, completed with estimates where the
    /// stream left gaps. The flag tells whether anything was estimated.
    pub fn settle(&mut self, prompt_tokens: u64, interrupted: bool) -> (NormalizedUsage, bool) {
        let reported = self.reported();
        let output_tokens = self.output.tokens();
        match reported {
            None => (
                NormalizedUsage {
                    input_tokens: prompt_tokens,
                    output_tokens,
                    ..NormalizedUsage::zero()
                },
                true,
            ),
            // The final output count comes last, so a cut stream only has the placeholder from its start.
            Some(usage) if interrupted && output_tokens > usage.output_tokens => (
                NormalizedUsage {
                    output_tokens,
                    ..usage
                },
                true,
            ),
            Some(usage) => (usage, false),
        }
    }

    fn consume_line(&mut self) {
        let line = String::from_utf8_lossy(&self.line);
        let data = match line.trim().strip_prefix("data:") {
            Some(rest) => rest.trim(),
            None => return,
        };
        if data == "[DONE]" {
            self.ended = true;
        }
        let payload = match serde_json::from_str::<Value>(data) {
            Ok(payload) if payload.is_object() => payload,
            _ => return,
        };
        if let Some("message_stop" | "response.completed") = payload["type"].as_str() {
            self.ended = true;
        }
        add_output_text(&payload, &mut self.output);
        for candidate in [
            payload.get("usage"),
            payload.pointer("/message/usage"),
            payload.pointer("/response/usage"),
        ] {
            let usage = match candidate.and_then(|v| v.as_object()) {
                Some(usage) => usage,
                None => continue,
            };
            self.found = true;
            for key in USAGE_KEYS {
                if let Some(v) = usage.get(key) {
                    self.merged.insert(key.to_string(), v.clone());
                }
            }
        }
    }
}

/// Count the text the model produced in one stream event, for the shapes Ctxra meters.
fn add_output_text(payload: &Value, output: &mut TokenCounter) {
    let mut add = |value: Option<&Value>| {
        if let Some(text) = value.and_then(|v| v.as_str()) {
            output.add(text);
        }
    };
    let delta = payload.get("delta");
    add(delta); // OpenAI Responses `*.delta`
    for key in ["text", "thinking", "partial_json"] {
        add(delta.and_then(|d| d.get(key)));
    }
    let choices = payload.get("choices").and_then(|v| v.as_array());
    for delta in choices.into_iter().flatten().filter_map(|c| c.get("delta")) {
        add(delta.get("content"));
        add(delta.get("reasoning_content"));
        let calls = delta.get("tool_calls").and_then(|v| v.as_array());
        for call in calls.into_iter().flatten() {
            add(call.pointer("/function/name"));
            add(call.pointer("/function/arguments"));
        }
    }
}

/// Usage reported in a complete SSE text.
pub fn extract_sse_usage(text: &str) -> Option<NormalizedUsage> {
    let mut meter = SseUsageMeter::default();
    meter.push(text.as_bytes());
    meter.reported()
}

/* -------------------------------------------------------------------------- */
/*                                Prometheus                                  */
/* -------------------------------------------------------------------------- */

fn prom_labels(labels: Option<&[(&str, &str)]>) -> String {
    match labels {
        Some(pairs) if !pairs.is_empty() => {
            let inner: Vec<String> = pairs
                .iter()
                .map(|(k, v)| format!("{}=\"{}\"", k, v.replace('\\', "\\\\").replace('"', "\\\"")))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        _ => String::new(),
    }
}

fn prom_number(value: f64) -> String {
    if value.is_finite() {
        js_f64_string(value)
    } else {
        "0".to_string()
    }
}

/// Prometheus text exposition (version 0.0.4) for a FinOps snapshot.
pub fn render_prometheus(snap: &FinOpsSnapshot) -> String {
    let mut lines: Vec<String> = Vec::new();

    fn family(
        lines: &mut Vec<String>,
        name: &str,
        help: &str,
        kind: &str,
        samples: &[(Option<&[(&str, &str)]>, f64)],
    ) {
        lines.push(format!("# HELP {} {}", name, help));
        lines.push(format!("# TYPE {} {}", name, kind));
        for (labels, value) in samples {
            lines.push(format!(
                "{}{} {}",
                name,
                prom_labels(*labels),
                prom_number(*value)
            ));
        }
    }

    family(
        &mut lines,
        "ctxra_requests_total",
        "Total requests seen by the proxy (metered and blocked).",
        "counter",
        &[(None, snap.request_stats.total as f64)],
    );
    family(
        &mut lines,
        "ctxra_requests_completed_total",
        "Requests forwarded upstream that completed.",
        "counter",
        &[(None, snap.request_stats.completed as f64)],
    );
    family(
        &mut lines,
        "ctxra_requests_blocked_total",
        "Requests blocked by Ctxra before reaching upstream.",
        "counter",
        &[(None, snap.request_stats.blocked as f64)],
    );
    family(
        &mut lines,
        "ctxra_requests_errors_total",
        "Requests that failed while talking to upstream.",
        "counter",
        &[(None, snap.request_stats.errors as f64)],
    );
    family(
        &mut lines,
        "ctxra_requests_warned_total",
        "Requests forwarded with at least one warning.",
        "counter",
        &[(None, snap.request_stats.warned as f64)],
    );
    family(
        &mut lines,
        "ctxra_tokens_total",
        "Estimated/observed tokens by kind.",
        "counter",
        &[
            (Some(&[("kind", "input")]), snap.tokens.input),
            (Some(&[("kind", "output")]), snap.tokens.output),
            (Some(&[("kind", "cache_read")]), snap.tokens.cache_read),
            (
                Some(&[("kind", "cache_creation")]),
                snap.tokens.cache_creation,
            ),
        ],
    );
    family(
        &mut lines,
        "ctxra_cost_usd_total",
        "Estimated spend in USD using the configured price table.",
        "counter",
        &[(None, snap.cost_usd)],
    );
    if let Some(hit_ratio) = snap.cache.hit_ratio {
        family(
            &mut lines,
            "ctxra_prompt_cache_hit_ratio",
            "Provider-reported prompt-cache hit ratio (cache_read / prompt tokens).",
            "gauge",
            &[(None, hit_ratio)],
        );
    }
    family(
        &mut lines,
        "ctxra_prompt_cache_hit_ratio_estimated",
        "Estimated cache hit ratio from repeated prefixes.",
        "gauge",
        &[(None, snap.cache.estimated_hit_ratio)],
    );
    family(
        &mut lines,
        "ctxra_duplicate_context_tokens_total",
        "Prefix tokens resent after being seen in the last 30 minutes.",
        "counter",
        &[(None, snap.duplicate_context.duplicate_tokens)],
    );
    family(
        &mut lines,
        "ctxra_duplicate_context_ratio",
        "Duplicate prefix tokens / all prefix tokens.",
        "gauge",
        &[(None, snap.duplicate_context.duplicate_ratio)],
    );
    family(
        &mut lines,
        "ctxra_loops_detected_total",
        "Loop-guard hits (warn + block).",
        "counter",
        &[(None, snap.loops.detected as f64)],
    );
    family(
        &mut lines,
        "ctxra_loops_warned_total",
        "Loop-guard warnings.",
        "counter",
        &[(None, snap.loops.warned as f64)],
    );
    family(
        &mut lines,
        "ctxra_loops_blocked_total",
        "Loop-guard blocks.",
        "counter",
        &[(None, snap.loops.blocked as f64)],
    );
    let idle = snap.idle.clone().unwrap_or_default();
    family(
        &mut lines,
        "ctxra_cache_expired_warned_total",
        "Requests that continued a session after its prompt cache expired.",
        "counter",
        &[(None, idle.warned as f64)],
    );
    family(
        &mut lines,
        "ctxra_cache_expired_paused_total",
        "Requests paused once because the prompt cache had expired.",
        "counter",
        &[(None, idle.paused as f64)],
    );
    family(
        &mut lines,
        "ctxra_cache_expired_extra_usd_total",
        "Estimated extra USD for writing expired context to the cache again.",
        "counter",
        &[(None, idle.extra_usd)],
    );
    family(
        &mut lines,
        "ctxra_budget_ratio",
        "Current usage as a fraction of each cap (1 = cap reached).",
        "gauge",
        &[
            (
                Some(&[("window", "daily_tokens")]),
                snap.budget.ratios.daily_tokens,
            ),
            (
                Some(&[("window", "monthly_tokens")]),
                snap.budget.ratios.monthly_tokens,
            ),
            (
                Some(&[("window", "daily_usd")]),
                snap.budget.ratios.daily_usd,
            ),
            (
                Some(&[("window", "monthly_usd")]),
                snap.budget.ratios.monthly_usd,
            ),
        ],
    );
    family(
        &mut lines,
        "ctxra_budget_action",
        "Current budget verdict as a one-hot gauge.",
        "gauge",
        &[
            (
                Some(&[("action", "allow")]),
                if snap.budget.action == Action::Allow {
                    1.0
                } else {
                    0.0
                },
            ),
            (
                Some(&[("action", "warn")]),
                if snap.budget.action == Action::Warn {
                    1.0
                } else {
                    0.0
                },
            ),
            (
                Some(&[("action", "block")]),
                if snap.budget.action == Action::Block {
                    1.0
                } else {
                    0.0
                },
            ),
        ],
    );
    family(
        &mut lines,
        "ctxra_build_info",
        "Ctxra build information.",
        "gauge",
        &[(Some(&[("version", snap.version.as_str())]), 1.0)],
    );

    format!("{}\n", lines.join("\n"))
}

/* -------------------------------------------------------------------------- */
/*                                  handlers                                  */
/* -------------------------------------------------------------------------- */

async fn dispatch(State(state): State<ProxyState>, req: Request<Body>) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();

    if method == Method::GET && path == "/health" {
        return handle_health(&state);
    }
    if method == Method::GET && path == "/metrics" {
        return handle_metrics(&state, &query);
    }
    if method == Method::GET && path == "/" {
        return handle_root();
    }
    if state.secrets.mode == SecretGuardMode::Off {
        return forward(state, req, path, query).await;
    }

    let (parts, body) = req.into_parts();
    let Ok(raw) = to_bytes(body, MAX_REQUEST_BODY_BYTES).await else {
        return body_too_large();
    };
    let body = serde_json::from_slice(&raw)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()));
    let session_id = caller_of(&parts.headers).session_id;
    let secrets = state
        .secrets
        .check(&body, session_id.as_deref(), (state.now)());
    let req = Request::from_parts(parts, Body::from(raw));
    let Some(secrets) = secrets else {
        return forward(state, req, path, query).await;
    };
    if secrets.is_new {
        (state.logger)(ProxyLogEvent::Secret(ProxySecretLog {
            path: path.clone(),
            action: secrets.action(),
            rules: secrets.rules.clone(),
        }));
    }
    let mut response = if secrets.block {
        let message = state.secrets.block_message(&secrets.rules);
        // Agents do not retry a 403 with this header, so the message reaches the user at once.
        json_response(
            StatusCode::FORBIDDEN,
            &error_body("ctxra_secret_blocked", &message, None),
            &[
                ("x-ctxra-action", "block".to_string()),
                ("x-ctxra-reasons", "secret_detected".to_string()),
                ("x-should-retry", "false".to_string()),
            ],
            false,
        )
    } else {
        forward(state, req, path, query).await
    };
    response.headers_mut().insert(
        "x-ctxra-secret-guard",
        header_value(&format!(
            "{}; count={}; rules={}",
            secrets.action(),
            secrets.count,
            secrets.rules.join(",")
        )),
    );
    response
}

async fn forward(state: ProxyState, req: Request<Body>, path: String, query: String) -> Response {
    if req.method() == Method::POST && METERED_PATHS.contains(&path.as_str()) {
        return handle_metered(state, req, path, query).await;
    }
    handle_passthrough(state, req, path, query).await
}

fn body_too_large() -> Response {
    json_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        &error_body(
            "ctxra_bad_request",
            &format!("request body exceeds {} bytes", MAX_REQUEST_BODY_BYTES),
            None,
        ),
        &[],
        false,
    )
}

fn render_secret_counts(secrets: &RequestSecretGuard) -> String {
    let name = "ctxra_secret_requests_total";
    let (warned, blocked) = secrets.counts();
    format!("# HELP {name} Requests in which a credential was found.\n# TYPE {name} counter\n{name}{{action=\"warn\"}} {warned}\n{name}{{action=\"block\"}} {blocked}\n")
}

fn handle_health(state: &ProxyState) -> Response {
    let snap = state.engine.snapshot();
    let now = (state.now)();
    let body = json!({
        "status": "ok",
        "service": "ctxra",
        "role": "proxy",
        "version": CTXRA_VERSION,
        "uptimeSeconds": uptime_seconds(state),
        "now": iso_string(now),
        "upstream": state.upstream_display,
        "dataDir": state.engine.data_dir.display().to_string(),
        "ledger": state.engine.ledger_path.display().to_string(),
        "budget": {
            "action": snap.budget.action,
            "dayKey": snap.budget.usage.day_key,
            "monthKey": snap.budget.usage.month_key,
            "ratios": snap.budget.ratios,
        },
        "pricing": snap.pricing.note,
    });
    json_response(StatusCode::OK, &body, &[], true)
}

fn handle_root() -> Response {
    let body = json!({
        "service": "ctxra",
        "version": CTXRA_VERSION,
        "description": "Local token FinOps, loop guard, and handoff control plane for coding agents",
        "endpoints": [
            "GET /health",
            "GET /metrics",
            "GET /metrics?format=prometheus",
            "POST /v1/messages",
            "POST /v1/chat/completions",
            "POST /v1/responses"
        ],
    });
    json_response(StatusCode::OK, &body, &[], true)
}

fn handle_metrics(state: &ProxyState, query: &str) -> Response {
    let format = query_param(query, "format").unwrap_or_else(|| "json".to_string());
    let snap = state.engine.snapshot();
    if format == "prometheus" || format == "prom" {
        let text = render_prometheus(&snap) + &render_secret_counts(&state.secrets);
        return text_response(
            StatusCode::OK,
            "text/plain; version=0.0.4; charset=utf-8",
            text,
        );
    }
    let mut value = serde_json::to_value(&snap).unwrap_or_else(|_| Value::Object(Map::new()));
    if let Some(obj) = value.as_object_mut() {
        let (warned, blocked) = state.secrets.counts();
        obj.insert(
            "secretGuard".to_string(),
            json!({ "mode": state.secrets.mode, "warned": warned, "blocked": blocked }),
        );
        obj.insert(
            "proxy".to_string(),
            json!({
                "uptimeSeconds": uptime_seconds(state),
                "upstream": state.upstream_display,
                "ledger": state.engine.ledger_path.display().to_string(),
            }),
        );
    }
    json_response(StatusCode::OK, &value, &[], true)
}

fn log_error(state: &ProxyState, path: &str, message: &str) {
    (state.logger)(ProxyLogEvent::Error(ProxyErrorLog {
        path: path.to_string(),
        message: message.to_string(),
    }));
}

fn log_request(state: &ProxyState, event: ProxyRequestLog) {
    (state.logger)(ProxyLogEvent::Request(event));
}

fn action_headers(decision: &PreflightResult) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = vec![
        (
            "x-ctxra-action".to_string(),
            decision.action.as_str().to_string(),
        ),
        (
            "x-ctxra-request-hash".to_string(),
            short_hash(&decision.features.request_hash, 12),
        ),
        (
            "x-ctxra-est-input-tokens".to_string(),
            decision.features.prompt_tokens.to_string(),
        ),
    ];
    if !decision.reasons.is_empty() {
        headers.push((
            "x-ctxra-reasons".to_string(),
            decision
                .reasons
                .iter()
                .map(|r| r.code.as_str())
                .collect::<Vec<_>>()
                .join(","),
        ));
    }
    let idle = &decision.idle;
    if idle.extra_usd > 0.0 {
        headers.push((
            "x-ctxra-cache-ttl-warn".to_string(),
            format!(
                "expired; idle-minutes={}; ttl-minutes={}; tokens={}; extra-usd={:.2}",
                idle.idle_ms / 60_000,
                idle.ttl_ms / 60_000,
                idle.tokens,
                idle.extra_usd
            ),
        ));
    }
    headers
}

/// Has a packet ready for a paused session. The pause works without one, so a failure is only logged.
async fn auto_handoff(
    state: &ProxyState,
    decision: &mut PreflightResult,
    body: &Value,
    path: &str,
) {
    let Some(session_id) = decision.caller.session_id.clone() else {
        return;
    };
    if decision.idle.handoff_id.is_some() {
        return; // drafted before a restart of the proxy
    }
    let request = match decision.caller.agent_id {
        None => typed_request_of(body),
        Some(_) => String::new(),
    };
    let store = HandoffStore::new(state.engine.data_dir.join("handoffs.jsonl"));
    let (claude_dir, now) = (state.claude_dir.clone(), (state.now)());
    // A long session has a large log.
    let drafted = tokio::task::spawn_blocking(move || {
        draft_idle_handoff(&session_id, &request, &claude_dir, &store, now)
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()));
    match drafted {
        Ok(Some(packet)) => state.engine.attach_handoff(decision, &packet.id),
        Ok(None) => {}
        Err(error) => log_error(state, path, &format!("no handoff packet: {error}")),
    }
}

fn new_session_command_of(state: &ProxyState, decision: &PreflightResult) -> Option<String> {
    let session_id = decision.caller.session_id.as_deref()?;
    let saved = decision.idle.handoff_id.as_deref();
    (decision.idle.extra_usd > 0.0).then(|| {
        new_session_command(
            session_id,
            saved.map(|id| (id, state.engine.data_dir.as_path())),
        )
    })
}

/// Claude Code sends the first two headers; Codex sends `session-id`.
fn caller_of(headers: &HeaderMap) -> Caller {
    let id = |name: &str| clean_id(headers.get(name).and_then(|v| v.to_str().ok()));
    Caller {
        session_id: id("x-claude-code-session-id").or_else(|| id("session-id")),
        agent_id: id("x-claude-code-agent-id"),
    }
}

async fn handle_metered(
    state: ProxyState,
    req: Request<Body>,
    path: String,
    query: String,
) -> Response {
    let started = (state.now)();
    let (parts, body) = req.into_parts();

    let raw = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return body_too_large(),
    };

    let parsed: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                &error_body(
                    "invalid_request_error",
                    "Ctxra proxy expects a JSON request body",
                    None,
                ),
                &[],
                false,
            )
        }
    };

    let mut decision = state
        .engine
        .preflight_from(&parsed, caller_of(&parts.headers));
    tracing::debug!(
        path = %path,
        action = decision.action.as_str(),
        model = %decision.features.model,
        prompt_tokens = decision.features.prompt_tokens,
        "metered request preflight"
    );

    if decision.action == Action::Block {
        let blocking: Vec<DecisionReason> = decision
            .reasons
            .iter()
            .filter(|reason| reason.action == Action::Block)
            .cloned()
            .collect();
        let blocked_by: Vec<String> = blocking.iter().map(|reason| reason.code.clone()).collect();
        // Agents retry a 429 on their own, which would skip past the pause before the user sees it.
        let paused = blocked_by.iter().all(|code| code == "cache_expired");
        let status = if paused {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::TOO_MANY_REQUESTS
        };
        if paused && state.config.idle_guard.auto_handoff {
            auto_handoff(&state, &mut decision, &parsed, &path).await;
        }
        state.engine.record(
            &decision,
            RecordOptions {
                outcome: RecordOutcome::Blocked,
                http_status: Some(status.as_u16()),
                ..Default::default()
            },
        );
        log_request(
            &state,
            ProxyRequestLog {
                method: parts.method.to_string(),
                path: path.clone(),
                status: status.as_u16(),
                action: Action::Block,
                model: Some(decision.features.model.clone()),
                tokens: Some(0.0),
                cost_usd: Some(0.0),
                cache_hit_ratio: None,
                repeats: Some(decision.loop_check.repeats),
                idle_extra_usd: decision.idle.extra_usd,
                new_session_command: new_session_command_of(&state, &decision),
                duration_ms: ((state.now)() - started) as f64,
                blocked_by: Some(blocked_by.clone()),
            },
        );

        let mut extra = Map::new();
        extra.insert(
            "reasons".to_string(),
            serde_json::to_value(&decision.reasons).unwrap_or(Value::Null),
        );
        if paused {
            let message = format!(
                "Ctxra paused this request once: {}. Send it again to continue, or start a new session from {}, made on this computer without a model. In the project folder: {} — Asking this session to write the packet costs the same as continuing.",
                blocking[0].message,
                match decision.idle.handoff_id {
                    Some(_) => "the handoff packet that is ready",
                    None => "a handoff packet",
                },
                new_session_command_of(&state, &decision).unwrap_or_default()
            );
            let body = error_body("ctxra_paused", &message, Some(extra));
            let mut headers = action_headers(&decision);
            headers.push(("x-should-retry".to_string(), "false".to_string()));
            let headers: Vec<(&str, String)> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.clone()))
                .collect();
            return json_response(status, &body, &headers, false);
        }

        let is_loop = blocked_by.iter().any(|code| code.starts_with("loop_"));
        let advice = if is_loop {
            "Tell the agent to try something else, or change loopGuard in .ctxra/config.json and restart the proxy."
        } else {
            "Raise the cap in .ctxra/config.json and restart the proxy, or wait for the cap to reset."
        };
        let message = format!(
            "Ctxra blocked this request: {}. {advice}",
            blocking
                .iter()
                .map(|reason| reason.message.clone())
                .collect::<Vec<_>>()
                .join("; ")
        );
        let body = error_body("ctxra_blocked", &message, Some(extra));
        let headers: Vec<(&str, String)> = vec![
            ("x-ctxra-action", "block".to_string()),
            (
                "x-ctxra-reasons",
                decision
                    .reasons
                    .iter()
                    .map(|r| r.code.as_str())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
            (
                "x-ctxra-request-hash",
                short_hash(&decision.features.request_hash, 12),
            ),
            ("retry-after", if is_loop { "10" } else { "60" }.to_string()),
            // Without this Claude Code waits and retries for minutes, and never shows the message.
            ("x-should-retry", "false".to_string()),
        ];
        return json_response(status, &body, &headers, false);
    }

    forward_metered(state, parts, raw, path, query, decision, started).await
}

/// Waits for the provider. When the client hangs up first, this future is dropped, and the request
/// is still written to the ledger.
async fn or_hang_up<T>(
    state: &ProxyState,
    decision: &PreflightResult,
    path: &str,
    wait: impl std::future::Future<Output = T>,
) -> T {
    struct HangUp<F: FnMut()>(Option<F>);
    impl<F: FnMut()> Drop for HangUp<F> {
        fn drop(&mut self) {
            if let Some(mut record) = self.0.take() {
                record();
            }
        }
    }
    let mut hang_up = HangUp(Some(|| {
        log_error(state, path, "client disconnected");
        state.engine.record(
            decision,
            RecordOptions {
                outcome: RecordOutcome::Error,
                http_status: Some(502),
                ..Default::default()
            },
        );
    }));
    let done = wait.await;
    hang_up.0 = None;
    done
}

async fn upstream_failure(
    state: &ProxyState,
    decision: &PreflightResult,
    path: &str,
    method: &Method,
    started: i64,
    message: String,
    extra_headers: &[(String, String)],
) -> Response {
    log_error(state, path, &message);
    state.engine.record(
        decision,
        RecordOptions {
            usage: None,
            outcome: RecordOutcome::Error,
            http_status: Some(502),
            ..Default::default()
        },
    );
    let body = error_body(
        "ctxra_upstream_error",
        &format!(
            "Ctxra could not reach upstream {}: {}",
            state.upstream_display, message
        ),
        None,
    );
    let headers: Vec<(&str, String)> = extra_headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.clone()))
        .collect();
    let _ = (method, started);
    json_response(StatusCode::BAD_GATEWAY, &body, &headers, false)
}

async fn forward_metered(
    state: ProxyState,
    parts: Parts,
    raw: Bytes,
    path: String,
    query: String,
    decision: PreflightResult,
    started: i64,
) -> Response {
    let method = parts.method.clone();
    let target = format!(
        "{}{}{}",
        state.upstream_base,
        path,
        if query.is_empty() {
            String::new()
        } else {
            format!("?{}", query)
        }
    );
    let headers = forwardable_request_headers(&parts.headers);
    let action_hdrs = action_headers(&decision);

    let timeout_ms = state.config.proxy.timeout_ms;
    let timeout = Duration::from_millis(timeout_ms.max(1.0) as u64);

    let request = state
        .client
        .request(method.clone(), &target)
        .headers(headers)
        .body(raw);

    let send = tokio::time::timeout(timeout, request.send());
    let sent = or_hang_up(&state, &decision, &path, send).await;
    let resp = match sent {
        Err(_) => {
            let msg = format!("upstream timeout after {}ms", js_f64_string(timeout_ms));
            return upstream_failure(
                &state,
                &decision,
                &path,
                &method,
                started,
                msg,
                &action_hdrs,
            )
            .await;
        }
        Ok(Err(error)) => {
            return upstream_failure(
                &state,
                &decision,
                &path,
                &method,
                started,
                error.to_string(),
                &action_hdrs,
            )
            .await;
        }
        Ok(Ok(r)) => r,
    };

    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let is_sse = content_type.contains("text/event-stream");
    let upstream_headers = resp.headers().clone();

    if is_sse {
        let mut out_headers = copy_response_headers(&upstream_headers, &["content-length"]);
        insert_headers(&mut out_headers, &action_hdrs);
        let inner = resp.bytes_stream();
        let stream = SseStream {
            inner: Box::pin(inner),
            meter: SseUsageMeter::default(),
            state: state.clone(),
            decision,
            method: method.to_string(),
            path,
            status,
            started,
            finalized: false,
        };
        return response_with(status, out_headers, Body::from_stream(stream));
    }

    let read = tokio::time::timeout(timeout, resp.bytes());
    let body_result = or_hang_up(&state, &decision, &path, read).await;
    let buf: Bytes = match body_result {
        Err(_) => {
            let msg = format!("upstream timeout after {}ms", js_f64_string(timeout_ms));
            log_error(&state, &path, &msg);
            state.engine.record(
                &decision,
                RecordOptions {
                    usage: None,
                    outcome: RecordOutcome::Error,
                    http_status: Some(status),
                    ..Default::default()
                },
            );
            let body = error_body(
                "ctxra_upstream_error",
                &format!("Upstream stream failed: {}", msg),
                None,
            );
            let headers: Vec<(&str, String)> = action_hdrs
                .iter()
                .map(|(k, v)| (k.as_str(), v.clone()))
                .collect();
            return json_response(StatusCode::BAD_GATEWAY, &body, &headers, false);
        }
        Ok(Err(error)) => {
            let msg = error.to_string();
            log_error(&state, &path, &msg);
            state.engine.record(
                &decision,
                RecordOptions {
                    usage: None,
                    outcome: RecordOutcome::Error,
                    http_status: Some(status),
                    ..Default::default()
                },
            );
            let body = error_body(
                "ctxra_upstream_error",
                &format!("Upstream stream failed: {}", msg),
                None,
            );
            let headers: Vec<(&str, String)> = action_hdrs
                .iter()
                .map(|(k, v)| (k.as_str(), v.clone()))
                .collect();
            return json_response(StatusCode::BAD_GATEWAY, &body, &headers, false);
        }
        Ok(Ok(b)) => b,
    };

    let mut usage: Option<Value> = None;
    let mut output_tokens_est = 0;
    if buf.len() <= MAX_RESPONSE_CAPTURE_BYTES && content_type.contains("json") {
        if let Ok(parsed) = serde_json::from_slice::<Value>(&buf) {
            if let Some(obj) = parsed.as_object() {
                usage = obj.get("usage").filter(|u| u.is_object()).cloned();
                let output = ["content", "choices", "output"]
                    .iter()
                    .find_map(|key| obj.get(*key).filter(|v| !v.is_null()));
                if let (None, Some(output)) = (&usage, output) {
                    output_tokens_est = estimate_tokens(&canonical_json(output));
                }
            }
        }
    }
    let outcome = if status >= 400 {
        RecordOutcome::Error
    } else {
        RecordOutcome::Completed
    };
    let rec = state.engine.record(
        &decision,
        RecordOptions {
            usage,
            output_tokens_est,
            outcome,
            http_status: Some(status),
            ..Default::default()
        },
    );
    log_request(
        &state,
        ProxyRequestLog {
            method: method.to_string(),
            path: path.clone(),
            status,
            action: decision.action,
            model: Some(decision.features.model.clone()),
            tokens: Some(rec.tokens),
            cost_usd: Some(rec.cost_usd),
            cache_hit_ratio: rec.cache_hit_ratio,
            repeats: Some(decision.loop_check.repeats),
            idle_extra_usd: decision.idle.extra_usd,
            new_session_command: new_session_command_of(&state, &decision),
            duration_ms: ((state.now)() - started) as f64,
            blocked_by: None,
        },
    );

    let mut out_headers = copy_response_headers(&upstream_headers, &["content-length"]);
    insert_headers(&mut out_headers, &action_hdrs);
    out_headers.insert("content-length", header_value(&buf.len().to_string()));
    out_headers.insert(
        "x-ctxra-cost-usd",
        header_value(&format!("{:.6}", rec.cost_usd)),
    );
    if let Some(ratio) = rec.cache_hit_ratio {
        out_headers.insert(
            "x-ctxra-cache-hit-ratio",
            header_value(&format!("{:.3}", ratio)),
        );
    }
    out_headers.insert(
        "x-ctxra-budget-action",
        header_value(state.engine.budget_status().action.as_str()),
    );

    response_with(status, out_headers, Body::from(buf))
}

struct SseStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    meter: SseUsageMeter,
    state: ProxyState,
    decision: PreflightResult,
    method: String,
    path: String,
    status: u16,
    started: i64,
    finalized: bool,
}

impl SseStream {
    fn finalize(&mut self, outcome_override: Option<RecordOutcome>) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        let interrupted = outcome_override.is_some();
        let outcome = outcome_override.unwrap_or(if self.status >= 400 {
            RecordOutcome::Error
        } else {
            RecordOutcome::Completed
        });
        // The provider bills what it already produced, also when the client stops listening.
        let settled = (self.status < 400).then(|| {
            let prompt_tokens = self.decision.features.prompt_tokens;
            self.meter.settle(prompt_tokens, interrupted)
        });
        let rec = self.state.engine.record(
            &self.decision,
            RecordOptions {
                usage_estimated: settled.as_ref().map_or(false, |(_, estimated)| *estimated),
                normalized_usage: settled.map(|(usage, _)| usage),
                outcome,
                http_status: Some(self.status),
                ..Default::default()
            },
        );
        log_request(
            &self.state,
            ProxyRequestLog {
                method: self.method.clone(),
                path: self.path.clone(),
                status: self.status,
                action: self.decision.action,
                model: Some(self.decision.features.model.clone()),
                tokens: Some(rec.tokens),
                cost_usd: Some(rec.cost_usd),
                cache_hit_ratio: rec.cache_hit_ratio,
                repeats: Some(self.decision.loop_check.repeats),
                idle_extra_usd: self.decision.idle.extra_usd,
                new_session_command: new_session_command_of(&self.state, &self.decision),
                duration_ms: ((self.state.now)() - self.started) as f64,
                blocked_by: None,
            },
        );
    }
}

/// Dropped before the end: the client disconnected.
impl Drop for SseStream {
    fn drop(&mut self) {
        let interrupted = !self.finalized && !self.meter.ended();
        self.finalize(interrupted.then_some(RecordOutcome::Error));
    }
}

impl Stream for SseStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.meter.push(&chunk);
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                let message = error.to_string();
                log_error(&this.state, &this.path, &message);
                this.finalize(Some(RecordOutcome::Error));
                Poll::Ready(Some(Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    message,
                ))))
            }
            Poll::Ready(None) => {
                this.finalize(None);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

async fn handle_passthrough(
    state: ProxyState,
    req: Request<Body>,
    path: String,
    query: String,
) -> Response {
    let (parts, body) = req.into_parts();
    let raw = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return body_too_large(),
    };

    let target = format!(
        "{}{}{}",
        state.upstream_base,
        path,
        if query.is_empty() {
            String::new()
        } else {
            format!("?{}", query)
        }
    );
    let headers = forwardable_request_headers(&parts.headers);
    let timeout_ms = state.config.proxy.timeout_ms;
    let timeout = Duration::from_millis(timeout_ms.max(1.0) as u64);

    let request = state
        .client
        .request(parts.method.clone(), &target)
        .headers(headers)
        .body(raw);
    let sent = tokio::time::timeout(timeout, request.send()).await;

    match sent {
        Ok(Ok(resp)) => {
            let status = resp.status().as_u16();
            let mut out_headers = copy_response_headers(resp.headers(), &[]);
            out_headers.insert("x-ctxra", HeaderValue::from_static("passthrough"));
            let stream = resp.bytes_stream().map(|item| {
                item.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))
            });
            response_with(status, out_headers, Body::from_stream(stream))
        }
        Ok(Err(error)) => {
            let msg = error.to_string();
            log_error(&state, &path, &msg);
            let body = error_body(
                "ctxra_upstream_error",
                &format!(
                    "Ctxra could not reach upstream {}: {}",
                    state.upstream_display, msg
                ),
                None,
            );
            json_response(StatusCode::BAD_GATEWAY, &body, &[], false)
        }
        Err(_) => {
            let msg = format!("upstream timeout after {}ms", js_f64_string(timeout_ms));
            log_error(&state, &path, &msg);
            let body = error_body(
                "ctxra_upstream_error",
                &format!(
                    "Ctxra could not reach upstream {}: {}",
                    state.upstream_display, msg
                ),
                None,
            );
            json_response(StatusCode::BAD_GATEWAY, &body, &[], false)
        }
    }
}

/* -------------------------------------------------------------------------- */
/*                                construction                                */
/* -------------------------------------------------------------------------- */

pub fn build_proxy_handler(options: ProxyOptions) -> Result<(Router, Arc<FinOpsEngine>), String> {
    let logger: ProxyLogger = options.logger.clone().unwrap_or_else(|| Arc::new(|_| {}));
    let now: Arc<dyn Fn() -> i64 + Send + Sync> =
        options.now.clone().unwrap_or_else(|| Arc::new(now_ms));
    let started_at = now();

    let engine = match options.engine.clone() {
        Some(engine) => engine,
        None => {
            let logger_for_engine = logger.clone();
            let cwd = options.cwd.clone();
            let data_dir = options.data_dir.clone();
            Arc::new(FinOpsEngine::with_options(FinOpsEngineOptions {
                config: options.config.clone(),
                cwd,
                data_dir,
                ledger_file: None,
                now: Some(now.clone()),
                persist: None,
                on_error: Some(Arc::new(move |error, context| {
                    logger_for_engine(ProxyLogEvent::Error(ProxyErrorLog {
                        path: context.to_string(),
                        message: error.to_string(),
                    }));
                })),
            }))
        }
    };
    let config = engine.config.clone();
    let (upstream_base, upstream_display) = parse_upstream(&config.proxy.upstream_url);
    let timeout_ms = config.proxy.timeout_ms.max(1.0) as u64;

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(timeout_ms))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("could not build HTTP client: {}", e))?;

    let error_logger = logger.clone();
    let secrets = Arc::new(RequestSecretGuard::new(
        config.secret_guard.mode,
        &engine.data_dir,
        Box::new(move |context, message| {
            error_logger(ProxyLogEvent::Error(ProxyErrorLog {
                path: context.to_string(),
                message: message.to_string(),
            }))
        }),
    ));

    let claude_dir = options.claude_dir.clone().unwrap_or_else(|| {
        let names = ["CLAUDE_CONFIG_DIR", "HOME"];
        let env = names.map(|name| (name.to_string(), std::env::var(name).unwrap_or_default()));
        claude_config_dir(&env.into())
    });
    let state = ProxyState {
        config,
        engine: engine.clone(),
        secrets,
        logger,
        now,
        started_at,
        upstream_base,
        upstream_display,
        claude_dir,
        client,
    };

    let router = Router::new().fallback(dispatch).with_state(state);
    Ok((router, engine))
}

pub struct RunningProxy {
    pub engine: Arc<FinOpsEngine>,
    pub host: String,
    pub port: u16,
    pub url: String,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl RunningProxy {
    pub async fn close(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(mut handle) = self.handle.take() {
            if tokio::time::timeout(Duration::from_secs(2), &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
    }
}

/// Start the local proxy. Pass `port: Some(0)` to bind an ephemeral port.
pub async fn start_proxy_server(options: ProxyOptions) -> Result<RunningProxy, String> {
    let host = options
        .host
        .clone()
        .unwrap_or_else(|| options.config.proxy.host.clone());
    let port = options.port.unwrap_or(options.config.proxy.port);

    let (router, engine) = build_proxy_handler(options)?;

    let listener = tokio::net::TcpListener::bind((host.as_str(), port))
        .await
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::AddrInUse {
                format!("EADDRINUSE: {}", e)
            } else {
                e.to_string()
            }
        })?;
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let display_host = if host == "0.0.0.0" || host == "::" {
        "127.0.0.1".to_string()
    } else {
        host.clone()
    };

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(async move {
        let server = axum::serve(listener, router).with_graceful_shutdown(async move {
            let _ = rx.await;
        });
        let _ = server.await;
    });

    Ok(RunningProxy {
        engine,
        host,
        port: actual_port,
        url: format!("http://{}:{}", display_host, actual_port),
        shutdown: Some(tx),
        handle: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_config;
    use crate::finops::{FinOpsEngine, FinOpsEngineOptions};
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let tag = format!(
            "{}-{}",
            tag,
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(format!(
            "ctxra-prom-{}-{}-{}",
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

    #[test]
    fn extract_sse_usage_merges_message_start_and_delta() {
        let text = [
            "event: message_start",
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":90}}}"#,
            "",
            "event: message_delta",
            r#"data: {"type":"message_delta","usage":{"output_tokens":7}}"#,
            "",
            "data: [DONE]",
            "data: not-json",
        ]
        .join("\n");
        let usage = extract_sse_usage(&text).unwrap();
        assert_eq!(
            usage,
            NormalizedUsage {
                input_tokens: 10,
                output_tokens: 7,
                cache_read_tokens: 90,
                cache_creation_tokens: 0,
                cache_creation_1h_tokens: 0,
                cache_reported: true,
            }
        );
        assert!(extract_sse_usage("event: ping\ndata: {\"type\":\"ping\"}").is_none());
    }

    #[test]
    fn extract_sse_usage_reads_openai_and_responses_shapes() {
        let chat = [
            "data: {\"choices\":[{\"delta\":{}}]}",
            "data: {\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20,\"prompt_tokens_details\":{\"cached_tokens\":40}}}",
            "data: [DONE]",
        ]
        .join("\n");
        let usage = extract_sse_usage(&chat).unwrap();
        assert_eq!(usage.input_tokens, 60);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_read_tokens, 40);

        let responses = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":200,\"output_tokens\":30,\"input_tokens_details\":{\"cached_tokens\":50}}}}";
        let usage = extract_sse_usage(responses).unwrap();
        assert_eq!(usage.input_tokens, 150);
        assert_eq!(usage.output_tokens, 30);
        assert_eq!(usage.cache_read_tokens, 50);
    }

    #[test]
    fn render_prometheus_omits_reported_cache_gauge_until_reported() {
        let engine = FinOpsEngine::with_options(FinOpsEngineOptions {
            config: default_config(),
            cwd: Some(temp_dir("empty")),
            data_dir: None,
            ledger_file: None,
            now: None,
            persist: Some(false),
            on_error: None,
        });
        let text = render_prometheus(&engine.snapshot());
        assert!(text.contains("ctxra_requests_total 0"));
        assert!(!text.contains("ctxra_prompt_cache_hit_ratio "));
        assert!(text.contains("ctxra_prompt_cache_hit_ratio_estimated 0"));
        assert!(text.contains("# TYPE ctxra_budget_action gauge"));
    }

    #[test]
    fn format_log_event_matches_shape() {
        let event = ProxyLogEvent::Request(ProxyRequestLog {
            method: "POST".into(),
            path: "/v1/messages".into(),
            status: 200,
            action: Action::Warn,
            model: Some("claude-sonnet-4-5".into()),
            tokens: Some(5500.0),
            cost_usd: Some(0.0123),
            cache_hit_ratio: Some(0.769),
            repeats: Some(2),
            idle_extra_usd: 0.0,
            new_session_command: None,
            duration_ms: 12.4,
            blocked_by: None,
        });
        let line = format_log_event(&event);
        assert!(line.contains("POST /v1/messages → 200 (warn)"), "{line}");
        assert!(line.contains("model=claude-sonnet-4-5"), "{line}");
        assert!(line.contains("tokens=5500"), "{line}");
        assert!(line.contains("cost=$0.012300"), "{line}");
        assert!(line.contains("cache=77%"), "{line}");
        assert!(line.contains("repeats=2"), "{line}");
        assert!(line.contains("12ms"), "{line}");

        let error = ProxyLogEvent::Error(ProxyErrorLog {
            path: "/v1/messages".into(),
            message: "boom".into(),
        });
        let line = format_log_event(&error);
        assert!(line.contains("upstream error /v1/messages: boom"), "{line}");
    }
}
