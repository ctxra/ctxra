//! End-to-end proxy tests: a fake upstream HTTP server behind the real `axum`
//! proxy, covering metering, guard blocks, streaming, Prometheus and passthrough.

use axum::body::{to_bytes, Body};
use axum::extract::State;
use axum::http::{HeaderMap, Request};
use axum::response::Response;
use axum::Router;
use ctxra_engine::config::{default_config, merge_config, CtxraConfig};
use ctxra_engine::finops::{FinOpsEngine, FinOpsEngineOptions};
use ctxra_engine::proxy::{start_proxy_server, ProxyLogEvent, ProxyOptions, RunningProxy};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
struct Hit {
    method: String,
    path: String,
    body: String,
    headers: HashMap<String, String>,
}

#[derive(Clone)]
struct UpstreamState {
    hits: Arc<Mutex<Vec<Hit>>>,
    stream: bool,
    usage: Value,
}

async fn upstream_handler(State(state): State<UpstreamState>, req: Request<Body>) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let headers: HashMap<String, String> = req
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|s| (k.as_str().to_lowercase(), s.to_string()))
        })
        .collect();
    let (_parts, body) = req.into_parts();
    let raw = to_bytes(body, 64 * 1024 * 1024).await.unwrap_or_default();
    let body_text = String::from_utf8_lossy(&raw).to_string();

    state.hits.lock().unwrap().push(Hit {
        method: method.clone(),
        path: path.clone(),
        body: body_text,
        headers,
    });

    if method == "GET" && path == "/v1/models" {
        let payload = json!({"data": [{"id": "claude-sonnet-4-5"}]}).to_string();
        return Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(Body::from(payload))
            .unwrap();
    }

    // A test can script the stream itself: metadata.sse lists the raw chunks, and
    // metadata.hang keeps the connection open after them. With hang alone it never answers.
    let script = serde_json::from_slice::<Value>(&raw).unwrap_or(Value::Null)["metadata"].clone();
    if let Some(chunks) = script["sse"].as_array() {
        let chunks: Vec<Result<String, std::io::Error>> = chunks
            .iter()
            .map(|c| Ok(c.as_str().unwrap().to_string()))
            .collect();
        let sent = futures_util::stream::iter(chunks);
        let body = if script["hang"] == true {
            Body::from_stream(sent.chain(futures_util::stream::pending()))
        } else {
            Body::from_stream(sent)
        };
        return Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(body)
            .unwrap();
    }

    if script["hang"] == true {
        return std::future::pending().await;
    }

    if state.stream {
        let message_start = json!({
            "type": "message_start",
            "message": {"id": "msg_1", "usage": {"input_tokens": 100, "cache_read_input_tokens": 900, "cache_creation_input_tokens": 0}}
        });
        let delta = json!({"type": "content_block_delta", "delta": {"text": "hello"}});
        let message_delta = json!({"type": "message_delta", "usage": {"output_tokens": 50}});
        let body = format!(
            "event: message_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
            message_start, delta, message_delta
        );
        return Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .header("cache-control", "no-cache")
            .body(Body::from(body))
            .unwrap();
    }

    let payload = json!({
        "id": "msg_1",
        "type": "message",
        "content": [{"type": "text", "text": "ok"}],
        "usage": state.usage,
    })
    .to_string();
    Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(Body::from(payload))
        .unwrap()
}

struct FakeUpstream {
    url: String,
    hits: Arc<Mutex<Vec<Hit>>>,
    handle: tokio::task::JoinHandle<()>,
}

async fn fake_upstream(stream: bool, usage: Option<Value>) -> FakeUpstream {
    let hits: Arc<Mutex<Vec<Hit>>> = Arc::new(Mutex::new(Vec::new()));
    let state = UpstreamState {
        hits: hits.clone(),
        stream,
        usage: usage.unwrap_or_else(|| {
            json!({"input_tokens": 1200, "output_tokens": 300, "cache_read_input_tokens": 4000, "cache_creation_input_tokens": 0})
        }),
    };
    let app = Router::new().fallback(upstream_handler).with_state(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    FakeUpstream {
        url: format!("http://127.0.0.1:{}", port),
        hits,
        handle,
    }
}

struct Harness {
    proxy: RunningProxy,
    upstream: FakeUpstream,
    events: Arc<Mutex<Vec<ProxyLogEvent>>>,
    data_dir: PathBuf,
}

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let tag = format!(
        "{}-{}",
        tag,
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let dir = std::env::temp_dir().join(format!(
        "ctxra-proxy-{}-{}-{}",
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

async fn start_harness(overrides: Value, stream: bool, usage: Option<Value>) -> Harness {
    let upstream = fake_upstream(stream, usage).await;
    let data_dir = temp_dir("harness");
    let mut config = config_with(overrides);
    config.proxy.host = "127.0.0.1".to_string();
    config.proxy.port = 0;
    config.proxy.upstream_url = upstream.url.clone();
    config.proxy.timeout_ms = 5000.0;

    let events: Arc<Mutex<Vec<ProxyLogEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_clone = events.clone();
    let logger: ctxra_engine::proxy::ProxyLogger = Arc::new(move |event: ProxyLogEvent| {
        events_clone.lock().unwrap().push(event);
    });

    let proxy = start_proxy_server(ProxyOptions {
        config,
        engine: None,
        data_dir: None,
        cwd: Some(data_dir.clone()),
        logger: Some(logger),
        now: None,
        host: None,
        port: None,
        claude_dir: None,
    })
    .await
    .unwrap();

    Harness {
        proxy,
        upstream,
        events,
        data_dir,
    }
}

fn message_body(text: &str) -> Value {
    json!({
        "model": "claude-sonnet-4-5",
        "max_tokens": 512,
        "messages": [{"role": "user", "content": text}]
    })
}

async fn post(url: &str, path: &str, body: &Value) -> reqwest::Response {
    let client = reqwest::Client::new();
    client
        .post(format!("{}{}", url, path))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("authorization", "Bearer test-token")
        .body(serde_json::to_string(body).unwrap())
        .send()
        .await
        .unwrap()
}

async fn metrics_json(url: &str) -> Value {
    let client = reqwest::Client::new();
    let resp = client.get(format!("{}/metrics", url)).send().await.unwrap();
    resp.json::<Value>().await.unwrap()
}

/* --------------------------------- health --------------------------------- */

#[tokio::test]
async fn health_reports_status_upstream_budget_and_pricing_note() {
    let h = start_harness(
        json!({"budgets": {"dailyUsd": 12, "monthlyUsd": 100}}),
        false,
        None,
    )
    .await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/health", h.proxy.url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();

    assert_eq!(body["status"], "ok");
    assert_eq!(body["service"], "ctxra");
    assert_eq!(body["version"], "0.1.6");
    assert!(body["uptimeSeconds"].as_f64().unwrap() >= 0.0);
    assert_eq!(body["upstream"], h.upstream.url);
    assert_eq!(body["budget"]["action"], "allow");
    let ratios = &body["budget"]["ratios"];
    assert_eq!(ratios["dailyTokens"], 0);
    assert_eq!(ratios["monthlyTokens"], 0);
    assert_eq!(ratios["dailyUsd"], 0);
    assert_eq!(ratios["monthlyUsd"], 0);
    assert!(body["pricing"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("estimate"));

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn root_shows_small_service_description() {
    let h = start_harness(json!({}), false, None).await;
    let client = reqwest::Client::new();
    let body: Value = client
        .get(format!("{}/", h.proxy.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["service"], "ctxra");
    assert!(body["endpoints"].as_array().unwrap().len() >= 5);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

/* ------------------------------ metered proxy ----------------------------- */

#[tokio::test]
async fn post_messages_forwards_meters_usage_and_sets_ctxra_headers() {
    let h = start_harness(json!({}), false, None).await;
    let resp = post(
        &h.proxy.url,
        "/v1/messages",
        &message_body("Please refactor the proxy handler and run the tests"),
    )
    .await;

    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-ctxra-action").unwrap(), "allow");
    assert!(resp.headers().get("x-ctxra-request-hash").is_some());
    let cost: f64 = resp
        .headers()
        .get("x-ctxra-cost-usd")
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(cost > 0.0);
    assert_eq!(
        resp.headers().get("x-ctxra-cache-hit-ratio").unwrap(),
        "0.769"
    );
    assert_eq!(
        resp.headers().get("x-ctxra-budget-action").unwrap(),
        "allow"
    );

    let payload: Value = resp.json().await.unwrap();
    assert_eq!(payload["id"], "msg_1");

    // upstream saw the same body and the client's auth headers
    {
        let hits = h.upstream.hits.lock().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "/v1/messages");
        assert_eq!(
            hits[0].headers.get("x-api-key").map(String::as_str),
            Some("test-key")
        );
        assert_eq!(
            hits[0].headers.get("accept-encoding").map(String::as_str),
            Some("identity")
        );
        let sent: Value = serde_json::from_str(&hits[0].body).unwrap();
        assert_eq!(sent["model"], "claude-sonnet-4-5");
    }

    let request_events = h
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, ProxyLogEvent::Request(_)))
        .count();
    assert_eq!(request_events, 1);

    let metrics = metrics_json(&h.proxy.url).await;
    assert_eq!(metrics["requestStats"]["total"], 1);
    assert_eq!(metrics["requestStats"]["completed"], 1);
    assert_eq!(metrics["tokens"]["input"], 1200);
    assert_eq!(metrics["tokens"]["output"], 300);
    assert_eq!(metrics["tokens"]["cacheRead"], 4000);
    assert_eq!(metrics["tokens"]["total"], 5500);
    assert_eq!(metrics["cache"]["reported"], true);
    assert!(metrics["costUsd"].as_f64().unwrap() > 0.0);
    assert_eq!(metrics["byModel"]["claude-sonnet-4-5"]["requests"], 1);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn post_messages_persists_the_ledger_for_later_runs() {
    let h = start_harness(json!({}), false, None).await;
    post(
        &h.proxy.url,
        "/v1/messages",
        &message_body("Please refactor the proxy handler and run the tests"),
    )
    .await;

    let ledger = h.data_dir.join(".ctxra").join("usage.jsonl");
    assert!(ledger.exists());
    let raw = std::fs::read_to_string(&ledger).unwrap();
    assert_eq!(raw.trim().split('\n').count(), 1);

    let offline = FinOpsEngine::with_options(FinOpsEngineOptions {
        config: default_config(),
        cwd: Some(h.data_dir.clone()),
        data_dir: None,
        ledger_file: None,
        now: None,
        persist: Some(false),
        on_error: None,
    });
    assert_eq!(offline.snapshot().request_stats.total, 1);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn post_messages_streams_sse_through_and_meters_usage_frames() {
    let h = start_harness(json!({}), true, None).await;
    let resp = post(
        &h.proxy.url,
        "/v1/messages",
        &message_body("stream this please"),
    )
    .await;

    assert_eq!(resp.status(), 200);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/event-stream"));
    let text = resp.text().await.unwrap();
    assert!(text.contains("event: message_start"));
    assert!(text.contains("event: message_stop"));

    let metrics = metrics_json(&h.proxy.url).await;
    assert_eq!(metrics["requestStats"]["completed"], 1);
    assert_eq!(metrics["tokens"]["input"], 100);
    assert_eq!(metrics["tokens"]["output"], 50);
    assert_eq!(metrics["tokens"]["cacheRead"], 900);
    assert_eq!(metrics["cache"]["hitRatio"], 0.9);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

fn scripted_stream(chunks: Vec<String>, hang: bool) -> Value {
    let mut body = message_body("stream this please");
    body["stream"] = json!(true);
    body["metadata"] = json!({"sse": chunks, "hang": hang});
    body
}

fn sse(payload: Value) -> String {
    format!("data: {}\n\n", payload)
}

#[tokio::test]
async fn session_and_agent_headers_split_the_spend_and_reach_upstream() {
    let h = start_harness(json!({}), false, None).await;
    let client = reqwest::Client::new();
    let session = "x-claude-code-session-id";
    for headers in [
        vec![(session, "claude-1")],
        vec![(session, "claude-1"), ("x-claude-code-agent-id", "agent-1")],
        vec![("session-id", "codex-1")],
        vec![("session-id", "not an id")],
    ] {
        let mut request = client
            .post(format!("{}/v1/messages", h.proxy.url))
            .header("content-type", "application/json")
            .body(message_body("hello there").to_string());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request.send().await.unwrap().text().await.unwrap();
    }

    let by_session = metrics_json(&h.proxy.url).await["bySession"].clone();
    let keys: Vec<&String> = by_session.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["claude-1", "codex-1", "unattributed"]);
    assert_eq!(by_session["claude-1"]["requests"], 2);
    assert_eq!(by_session["claude-1"]["agents"]["main"]["requests"], 1);
    assert_eq!(by_session["claude-1"]["agents"]["agent-1"]["requests"], 1);
    assert_eq!(
        h.upstream.hits.lock().unwrap()[0].headers[session],
        "claude-1"
    );

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn stream_without_usage_is_charged_from_an_estimate() {
    let h = start_harness(json!({}), true, None).await;
    let delta = sse(json!({"choices": [{"delta": {"content": "a".repeat(400)}}]}));
    let body = scripted_stream(vec![delta, "data: [DONE]\n\n".into()], false);
    let resp = post(&h.proxy.url, "/v1/chat/completions", &body).await;
    resp.text().await.unwrap();

    let metrics = metrics_json(&h.proxy.url).await;
    assert_eq!(metrics["requestStats"]["completed"], 1);
    assert_eq!(metrics["tokens"]["output"], 100);
    assert!(metrics["tokens"]["input"].as_f64().unwrap() > 0.0);
    assert!(metrics["costUsd"].as_f64().unwrap() > 0.0);
    let ledger = std::fs::read_to_string(h.data_dir.join(".ctxra/usage.jsonl")).unwrap();
    assert!(ledger.contains("\"usageEstimated\":true"), "{ledger}");

    h.proxy.close().await;
    h.upstream.handle.abort();
}

async fn metrics_after_disconnect(h: &Harness, chunks: Vec<String>) -> Value {
    let expected: usize = chunks.iter().map(|c| c.len()).sum();
    let mut resp = post(&h.proxy.url, "/v1/messages", &scripted_stream(chunks, true)).await;
    let mut got = 0;
    while got < expected {
        got += resp.chunk().await.unwrap().unwrap().len();
    }
    drop(resp);
    for _ in 0..200 {
        let metrics = metrics_json(&h.proxy.url).await;
        if metrics["requestStats"]["total"] == 1 {
            return metrics;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the interrupted request was never recorded");
}

#[tokio::test]
async fn stream_cut_by_the_client_is_still_charged() {
    let h = start_harness(json!({}), true, None).await;
    let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 100_000, "output_tokens": 1}}});
    let delta = json!({"type": "content_block_delta", "delta": {"text": "a".repeat(400)}});
    let metrics = metrics_after_disconnect(&h, vec![sse(start), sse(delta)]).await;
    assert_eq!(metrics["requestStats"]["errors"], 1);
    assert_eq!(metrics["tokens"]["input"], 100_000);
    assert_eq!(metrics["tokens"]["output"], 100);
    assert_eq!(metrics["costUsd"], 0.3015);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn a_request_cancelled_before_the_first_answer_is_recorded_without_cost() {
    let h = start_harness(json!({}), false, None).await;
    let mut body = message_body("hello");
    body["metadata"] = json!({"hang": true});
    let url = h.proxy.url.clone();
    let request = tokio::spawn(async move { post(&url, "/v1/messages", &body).await });
    let pause = std::time::Duration::from_millis(10);
    while h.upstream.hits.lock().unwrap().is_empty() {
        tokio::time::sleep(pause).await;
    }
    request.abort();
    let mut metrics = Value::Null;
    for _ in 0..200 {
        metrics = metrics_json(&h.proxy.url).await;
        if metrics["requestStats"]["total"] == 1 {
            break;
        }
        tokio::time::sleep(pause).await;
    }
    assert_eq!(metrics["requestStats"]["errors"], 1);
    assert_eq!(metrics["costUsd"].as_f64(), Some(0.0));

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn hanging_up_after_the_last_event_is_not_an_interruption() {
    let h = start_harness(json!({}), true, None).await;
    let chunks = vec![
        sse(
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 100, "output_tokens": 1}}}),
        ),
        sse(json!({"type": "content_block_delta", "delta": {"text": "a".repeat(400)}})),
        sse(json!({"type": "message_delta", "usage": {"output_tokens": 50}})),
        sse(json!({"type": "message_stop"})),
    ];
    let metrics = metrics_after_disconnect(&h, chunks).await;
    assert_eq!(metrics["requestStats"]["completed"], 1);
    assert_eq!(metrics["tokens"]["output"], 50);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn streams_over_4_mb_are_metered_to_the_end() {
    let h = start_harness(json!({}), true, None).await;
    let mut chunks = vec![sse(
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 100, "output_tokens": 1}}}),
    )];
    for _ in 0..5 {
        chunks.push(sse(json!({"type": "ping", "pad": "a".repeat(1 << 20)})));
    }
    chunks.push(sse(
        json!({"type": "message_delta", "usage": {"output_tokens": 20_000}}),
    ));
    let resp = post(
        &h.proxy.url,
        "/v1/messages",
        &scripted_stream(chunks, false),
    )
    .await;
    resp.text().await.unwrap();
    assert_eq!(metrics_json(&h.proxy.url).await["tokens"]["output"], 20_000);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn post_chat_completions_openai_shaped_requests_are_metered() {
    let h = start_harness(
        json!({}),
        false,
        Some(json!({"prompt_tokens": 1000, "completion_tokens": 200, "prompt_tokens_details": {"cached_tokens": 800}})),
    )
    .await;
    let resp = post(
        &h.proxy.url,
        "/v1/chat/completions",
        &json!({
            "model": "gpt-5-codex",
            "messages": [{"role": "user", "content": "port the handler to OpenAI shape"}]
        }),
    )
    .await;
    assert_eq!(resp.status(), 200);
    assert_eq!(
        h.upstream.hits.lock().unwrap()[0].path,
        "/v1/chat/completions"
    );

    let metrics = metrics_json(&h.proxy.url).await;
    assert_eq!(metrics["tokens"]["input"], 200);
    assert_eq!(metrics["tokens"]["cacheRead"], 800);
    assert_eq!(metrics["tokens"]["output"], 200);
    assert_eq!(metrics["byModel"]["gpt-5-codex"]["requests"], 1);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn post_responses_uses_responses_api_usage_fields() {
    let h = start_harness(
        json!({}),
        false,
        Some(json!({"input_tokens": 500, "output_tokens": 50, "input_tokens_details": {"cached_tokens": 100}})),
    )
    .await;
    let resp = post(
        &h.proxy.url,
        "/v1/responses",
        &json!({"model": "gpt-5", "input": "hello there, please summarize the diff", "stream": false}),
    )
    .await;
    assert_eq!(resp.status(), 200);
    let metrics = metrics_json(&h.proxy.url).await;
    assert_eq!(metrics["tokens"]["input"], 400);
    assert_eq!(metrics["tokens"]["output"], 50);
    assert_eq!(metrics["tokens"]["cacheRead"], 100);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

/* ------------------------------- block paths ------------------------------ */

#[tokio::test]
async fn budget_cap_blocks_before_upstream_with_429_and_records_the_block() {
    let h = start_harness(
        json!({"budgets": {"dailyTokens": 5, "monthlyTokens": 5}}),
        false,
        None,
    )
    .await;
    let resp = post(
        &h.proxy.url,
        "/v1/messages",
        &message_body("Please refactor the proxy handler and run the tests"),
    )
    .await;

    assert_eq!(resp.status(), 429);
    assert_eq!(resp.headers().get("x-ctxra-action").unwrap(), "block");
    assert!(resp
        .headers()
        .get("x-ctxra-reasons")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("daily_tokens_cap"));
    assert_eq!(resp.headers().get("retry-after").unwrap(), "60");
    assert_eq!(resp.headers().get("x-should-retry").unwrap(), "false");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "ctxra_blocked");
    assert!(body["error"]["reasons"].is_array());
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("restart the proxy, or wait for the cap to reset"),
        "{message}"
    );
    assert_eq!(h.upstream.hits.lock().unwrap().len(), 0);

    let metrics = metrics_json(&h.proxy.url).await;
    assert_eq!(metrics["requestStats"]["blocked"], 1);
    assert_eq!(metrics["requestStats"]["completed"], 0);
    assert_eq!(metrics["tokens"]["total"], 0);

    let blocked_event = h
        .events
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, ProxyLogEvent::Request(r) if r.status == 429));
    assert!(blocked_event);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn loop_guard_blocks_the_same_request_at_the_cap_without_hitting_upstream() {
    let h = start_harness(
        json!({
            "loopGuard": {"repeatThreshold": 2, "blockThreshold": 3},
            "budgets": {"dailyTokens": 10_000_000, "monthlyTokens": 10_000_000, "dailyUsd": 100, "monthlyUsd": 1000}
        }),
        false,
        None,
    )
    .await;
    let body = message_body("loop me forever and ever");

    let first = post(&h.proxy.url, "/v1/messages", &body).await;
    assert_eq!(first.status(), 200);
    let second = post(&h.proxy.url, "/v1/messages", &body).await;
    assert_eq!(second.status(), 200);
    assert_eq!(second.headers().get("x-ctxra-action").unwrap(), "warn");

    let third = post(&h.proxy.url, "/v1/messages", &body).await;
    assert_eq!(third.status(), 429);
    assert!(third
        .headers()
        .get("x-ctxra-reasons")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("loop_request_repeat"));
    assert_eq!(third.headers().get("retry-after").unwrap(), "10");
    assert_eq!(third.headers().get("x-should-retry").unwrap(), "false");
    let text = third.text().await.unwrap();
    assert!(
        text.contains("Tell the agent to try something else"),
        "{text}"
    );
    assert_eq!(h.upstream.hits.lock().unwrap().len(), 2);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

/* -------------------------------- passthrough ----------------------------- */

/// A proxy that starts with a ledger whose session last wrote 200,000 tokens to the 1-hour cache two hours ago.
async fn start_with_expired_session(idle_guard: Value) -> (RunningProxy, FakeUpstream) {
    let (proxy, upstream, _) = start_with_expired_session_and_log(idle_guard, None).await;
    (proxy, upstream)
}

/// The same with a Claude Code log of that session. Also returns the folder with `.ctxra` in it.
async fn start_with_expired_session_and_log(
    idle_guard: Value,
    log: Option<&str>,
) -> (RunningProxy, FakeUpstream, PathBuf) {
    let upstream = fake_upstream(false, None).await;
    let dir = temp_dir("idle");
    let claude_dir = dir.join("claude");
    std::fs::create_dir_all(claude_dir.join("projects/p")).unwrap();
    if let Some(log) = log {
        std::fs::write(claude_dir.join("projects/p/s1.jsonl"), log).unwrap();
    }
    let two_hours_ago = chrono::Utc::now() - chrono::Duration::hours(2);
    let record = json!({
        "ts": two_hours_ago.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "model": "claude-opus-5-5",
        "sessionId": "s1",
        "outcome": "completed",
        "cacheCreationTokens": 200_000,
        "cacheCreation1hTokens": 200_000,
    });
    std::fs::create_dir_all(dir.join(".ctxra")).unwrap();
    std::fs::write(dir.join(".ctxra/usage.jsonl"), format!("{record}\n")).unwrap();
    let mut config = config_with(json!({
        "budgets": {"dailyTokens": 1e9, "monthlyTokens": 1e9},
        "idleGuard": idle_guard,
    }));
    config.proxy.port = 0;
    config.proxy.upstream_url = upstream.url.clone();
    let proxy = start_proxy_server(ProxyOptions {
        config,
        engine: None,
        data_dir: None,
        cwd: Some(dir.clone()),
        logger: None,
        now: None,
        host: None,
        port: None,
        claude_dir: Some(claude_dir),
    })
    .await
    .unwrap();
    (proxy, upstream, dir)
}

async fn send_as_s1(proxy: &RunningProxy, text: &str) -> reqwest::Response {
    let mut body = message_body(&format!("{text} {}", "word".repeat(210_000)));
    body["model"] = json!("claude-opus-5-5");
    reqwest::Client::new()
        .post(format!("{}/v1/messages", proxy.url))
        .header("content-type", "application/json")
        .header("x-claude-code-session-id", "s1")
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn idle_guard_warns_in_a_header_and_forwards_the_request_unchanged_by_default() {
    let (proxy, upstream) = start_with_expired_session(json!({})).await;
    let warned = send_as_s1(&proxy, "hello again").await;
    assert_eq!(warned.status(), 200);
    assert_eq!(
        warned.headers()["x-ctxra-cache-ttl-warn"],
        "expired; idle-minutes=120; ttl-minutes=60; tokens=200000; extra-usd=1.56"
    );
    let sent: Value = serde_json::from_str(&upstream.hits.lock().unwrap()[0].body).unwrap();
    assert_eq!(
        sent["messages"][0]["content"],
        format!("hello again {}", "word".repeat(210_000))
    );
    let next = send_as_s1(&proxy, "next").await;
    assert!(!next.headers().contains_key("x-ctxra-cache-ttl-warn"));
    proxy.close().await;
    upstream.handle.abort();
}

#[tokio::test]
async fn idle_guard_pauses_once_with_a_status_agents_do_not_retry() {
    let (proxy, upstream) = start_with_expired_session(json!({"pauseOnExpired": true})).await;
    let paused = send_as_s1(&proxy, "hello again").await;
    assert_eq!(paused.status(), 403);
    assert_eq!(paused.headers()["x-should-retry"], "false");
    assert_eq!(paused.headers()["x-ctxra-reasons"], "cache_expired");
    let body: Value = paused.json().await.unwrap();
    assert_eq!(body["error"]["type"], "ctxra_paused");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("about $1.56 extra. Send it again to continue"),
        "{message}"
    );
    assert_eq!(upstream.hits.lock().unwrap().len(), 0);

    assert_eq!(send_as_s1(&proxy, "yes, continue").await.status(), 200);
    assert_eq!(upstream.hits.lock().unwrap().len(), 1);
    let idle = metrics_json(&proxy.url).await["idle"].clone();
    assert_eq!((&idle["paused"], &idle["warned"]), (&json!(1), &json!(1)));
    proxy.close().await;
    upstream.handle.abort();
}

fn session_log() -> String {
    let goal = format!("fix the login, key {}", fake_key());
    let reply = json!([{"type": "text", "text": "Login works, tests are left."}]);
    format!(
        "{}\n{}",
        json!({"type": "user", "cwd": "/work/shop", "message": {"role": "user", "content": goal}}),
        json!({"type": "assistant", "message": {"role": "assistant", "model": "claude-opus-5-5", "content": reply}})
    )
}

fn packets(dir: &std::path::Path) -> Vec<ctxra_engine::HandoffPacket> {
    ctxra_engine::HandoffStore::new(dir.join(".ctxra/handoffs.jsonl")).all()
}

async fn paused_message(response: reqwest::Response) -> String {
    assert_eq!(response.status(), 403);
    let body: Value = response.json().await.unwrap();
    body["error"]["message"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn auto_handoff_has_a_packet_ready_and_continuing_keeps_the_session_as_it_was() {
    let (proxy, upstream, dir) =
        start_with_expired_session_and_log(json!({"autoHandoff": true}), Some(&session_log()))
            .await;
    let message = paused_message(send_as_s1(&proxy, "hello again").await).await;
    let drafted = packets(&dir);
    assert_eq!(drafted.len(), 1);
    let command = format!(
        "claude \"$(ctxra handoff show {} --data-dir '{}')\"",
        drafted[0].id,
        dir.join(".ctxra").display()
    );
    assert!(message.contains(&command), "{message}");
    assert_eq!(upstream.hits.lock().unwrap().len(), 0); // no model was called for the packet
    let text = serde_json::to_string(&drafted[0]).unwrap();
    for part in [
        "fix the login",
        "last request: hello again ",
        "tests are left",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(!text.contains("A1b2C3d4"), "{text}");

    // Cancelled: the user sends again. The request passes unchanged and no second packet is drafted.
    assert_eq!(send_as_s1(&proxy, "yes, continue").await.status(), 200);
    let sent: Value = serde_json::from_str(&upstream.hits.lock().unwrap()[0].body).unwrap();
    assert_eq!(
        sent["messages"][0]["content"],
        format!("yes, continue {}", "word".repeat(210_000))
    );
    assert_eq!(packets(&dir).len(), 1);
    let ledger = std::fs::read_to_string(dir.join(".ctxra/usage.jsonl")).unwrap();
    let rows: Vec<Value> = ledger
        .lines()
        .skip(1)
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .map(|row| json!([row["outcome"], row["handoffId"]]))
        .collect();
    let id = &drafted[0].id;
    assert_eq!(rows, [json!(["blocked", id]), json!(["completed", id])]);
    proxy.close().await;
    upstream.handle.abort();
}

#[tokio::test]
async fn auto_handoff_still_pauses_when_no_packet_can_be_made() {
    for (log, folder_in_the_way) in [
        (None, false),
        (Some("not json".to_string()), false),
        (Some(session_log()), true),
    ] {
        let (proxy, upstream, dir) =
            start_with_expired_session_and_log(json!({"autoHandoff": true}), log.as_deref()).await;
        if folder_in_the_way {
            std::fs::create_dir(dir.join(".ctxra/handoffs.jsonl")).unwrap();
        }
        let message = paused_message(send_as_s1(&proxy, "hello again").await).await;
        assert!(
            message.contains("claude \"$(ctxra handoff auto --session s1)\""),
            "{message}"
        );
        assert!(packets(&dir).is_empty());
        assert_eq!(send_as_s1(&proxy, "continue").await.status(), 200);
        proxy.close().await;
        upstream.handle.abort();
    }
}

#[tokio::test]
async fn auto_handoff_is_off_by_default_and_off_with_the_guard() {
    for (idle_guard, status) in [
        (json!({}), 200),
        (json!({"pauseOnExpired": true}), 403),
        (json!({"enabled": false, "autoHandoff": true}), 200),
    ] {
        let (proxy, upstream, dir) =
            start_with_expired_session_and_log(idle_guard, Some(&session_log())).await;
        assert_eq!(send_as_s1(&proxy, "hello again").await.status(), status);
        assert!(packets(&dir).is_empty());
        proxy.close().await;
        upstream.handle.abort();
    }
}

fn fake_key() -> String {
    ["sk", "ant", "api03", &"A1b2C3d4".repeat(4)].join("-")
}

#[tokio::test]
async fn secret_guard_modes_on_every_path_that_carries_a_conversation() {
    let key = fake_key();
    let text = format!("deploy with {key}");
    let chat = json!({"model": "gpt-6", "messages": [{"role": "user", "content": text}]});
    let bodies = [
        ("/v1/messages", message_body(&text)),
        ("/v1/chat/completions", chat),
        ("/v1/responses", json!({"model": "gpt-6", "input": text})),
        // Not metered, but it carries the whole conversation.
        ("/v1/messages/count_tokens", message_body(&text)),
    ];
    for mode in ["off", "warn", "block"] {
        let h = start_harness(json!({"secretGuard": {"mode": mode}}), false, None).await;
        let blocked = mode == "block";
        for (path, body) in &bodies {
            let before = h.upstream.hits.lock().unwrap().len();
            let response = post(&h.proxy.url, path, body).await;
            let sent = h.upstream.hits.lock().unwrap().len() - before;
            assert_eq!(sent, if blocked { 0 } else { 1 }, "{mode} {path}");
            assert_eq!(response.status() == 403, blocked, "{mode} {path}");
            let header = response.headers().get("x-ctxra-secret-guard").cloned();
            if mode == "off" {
                assert!(header.is_none());
            } else {
                assert_eq!(
                    header.unwrap(),
                    format!("{mode}; count=1; rules=anthropic_key").as_str()
                );
            }
            if !blocked {
                let hits = h.upstream.hits.lock().unwrap();
                assert!(
                    hits.last().unwrap().body.contains(&key),
                    "forwarded unchanged"
                );
                continue;
            }
            assert_eq!(response.headers()["x-should-retry"], "false");
            let text = response.text().await.unwrap();
            for part in ["ctxra_secret_blocked", "Anthropic API key", "/rewind"] {
                assert!(text.contains(part), "{text}");
            }
            assert!(!text.contains(&key));
        }
        assert_eq!(
            metrics_json(&h.proxy.url).await["secretGuard"],
            json!({
                "mode": mode,
                "warned": if mode == "warn" { 4 } else { 0 },
                "blocked": if blocked { 4 } else { 0 },
            })
        );
        assert_eq!(
            h.data_dir.join(".ctxra/security-audit.jsonl").exists(),
            mode != "off"
        );
    }
}

#[tokio::test]
async fn secret_guard_audit_log_names_the_rule_once_per_session_and_never_holds_the_secret() {
    let h = start_harness(json!({"secretGuard": {"mode": "block"}}), false, None).await;
    let dir = &h.data_dir.join(".ctxra");
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("secret-guard.salt"), "a".repeat(64)).unwrap();
    let text = format!("PORT=1\nDB_PASSWORD=hunter2hunter2\nkey {}", fake_key());
    for session in ["s1", "s1", "s2"] {
        let response = reqwest::Client::new()
            .post(format!("{}/v1/messages", h.proxy.url))
            .header("content-type", "application/json")
            .header("x-claude-code-session-id", session)
            .body(message_body(&text).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
    }
    let log = std::fs::read_to_string(dir.join("security-audit.jsonl")).unwrap();
    assert!(!log.contains("hunter2") && !log.contains("sk-ant"), "{log}");
    let rows: Vec<Value> = log
        .lines()
        .map(|line| {
            let mut row: Value = serde_json::from_str(line).unwrap();
            assert!(row
                .as_object_mut()
                .unwrap()
                .remove("ts")
                .unwrap()
                .is_string());
            row
        })
        .collect();
    let row = |rule: &str, hash: &str, session: &str| json!({"action": "block", "rule": rule, "hash": hash, "sessionId": session});
    assert_eq!(
        rows,
        [
            row("env_assignment", "731577ca", "s1"),
            row("anthropic_key", "1e774eb6", "s1"),
            row("env_assignment", "731577ca", "s2"),
            row("anthropic_key", "1e774eb6", "s2"),
        ]
    );
}

#[tokio::test]
async fn secret_guard_block_mode_only_warns_about_loose_rules_and_ignores_masked_values() {
    let h = start_harness(json!({"secretGuard": {"mode": "block"}}), false, None).await;
    let warned = post(
        &h.proxy.url,
        "/v1/messages",
        &message_body("API_TOKEN=change-me"),
    )
    .await;
    assert_eq!(
        warned.headers()["x-ctxra-secret-guard"],
        "warn; count=1; rules=env_assignment"
    );
    let text = "API_TOKEN=[CTXRA_SECRET_1]\nDB_PASSWORD=\"[CTXRA_SECRET_2]\"";
    let masked = post(&h.proxy.url, "/v1/messages", &message_body(text)).await;
    assert!(!masked.headers().contains_key("x-ctxra-secret-guard"));
    assert_eq!(h.upstream.hits.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn get_passthrough_forwards_non_metered_paths_transparently() {
    let h = start_harness(json!({}), false, None).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/v1/models", h.proxy.url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers().get("x-ctxra").unwrap(), "passthrough");
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["data"][0]["id"], "claude-sonnet-4-5");
    {
        let hits = h.upstream.hits.lock().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].method, "GET");
    }
    // passthrough is not metered
    let metrics = metrics_json(&h.proxy.url).await;
    assert_eq!(metrics["requestStats"]["total"], 0);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn bad_json_returns_400_without_calling_upstream() {
    let h = start_harness(json!({}), false, None).await;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/v1/messages", h.proxy.url))
        .header("content-type", "application/json")
        .body("{ not json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(h.upstream.hits.lock().unwrap().len(), 0);

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn upstream_failure_returns_502_and_records_an_error() {
    let data_dir = temp_dir("proxy-down");
    let mut config = default_config();
    config.proxy.host = "127.0.0.1".to_string();
    config.proxy.port = 0;
    config.proxy.upstream_url = "http://127.0.0.1:1".to_string();
    config.proxy.timeout_ms = 2000.0;
    let proxy = start_proxy_server(ProxyOptions {
        config,
        engine: None,
        data_dir: None,
        cwd: Some(data_dir),
        logger: None,
        now: None,
        host: None,
        port: None,
        claude_dir: None,
    })
    .await
    .unwrap();

    let resp = post(
        &proxy.url,
        "/v1/messages",
        &message_body("Please refactor the proxy handler and run the tests"),
    )
    .await;
    assert_eq!(resp.status(), 502);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "ctxra_upstream_error");

    let metrics = metrics_json(&proxy.url).await;
    assert_eq!(metrics["requestStats"]["errors"], 1);

    proxy.close().await;
}

/* --------------------------------- formats -------------------------------- */

#[tokio::test]
async fn metrics_prometheus_exposes_counters_and_budget_gauges() {
    let h = start_harness(json!({}), false, None).await;
    post(
        &h.proxy.url,
        "/v1/messages",
        &message_body("Please refactor the proxy handler and run the tests"),
    )
    .await;

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/metrics?format=prometheus", h.proxy.url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("text/plain"));
    let text = resp.text().await.unwrap();
    assert!(
        text.contains("# TYPE ctxra_requests_total counter"),
        "{text}"
    );
    assert!(text.contains("ctxra_requests_total 1"), "{text}");
    assert!(
        text.contains("ctxra_tokens_total{kind=\"input\"} 1200"),
        "{text}"
    );
    assert!(
        text.contains("ctxra_budget_action{action=\"allow\"} 1"),
        "{text}"
    );
    assert!(text.contains("ctxra_prompt_cache_hit_ratio 0.7"), "{text}");

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[tokio::test]
async fn port_conflict_fails_with_eaddrinuse() {
    let h = start_harness(json!({}), false, None).await;
    let mut config = config_with(json!({}));
    config.proxy.host = h.proxy.host.clone();
    config.proxy.port = h.proxy.port;
    config.proxy.upstream_url = "http://127.0.0.1:1".to_string();
    config.proxy.timeout_ms = 1000.0;

    let result = start_proxy_server(ProxyOptions {
        config,
        engine: None,
        data_dir: None,
        cwd: None,
        logger: None,
        now: None,
        host: None,
        port: None,
        claude_dir: None,
    })
    .await;
    let err = match result {
        Ok(_) => panic!("expected a port conflict"),
        Err(e) => e,
    };
    assert!(err.contains("EADDRINUSE"), "{err}");

    h.proxy.close().await;
    h.upstream.handle.abort();
}

#[allow(dead_code)]
fn _headers_type_check(_headers: &HeaderMap) {}
