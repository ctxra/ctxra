//! Micro-benchmark: the ctxra proxy in front of a local echo upstream.
//!
//! Run with: `cargo run --release --example bench_proxy`
//!
//! It measures the proxy's own overhead (JSON parse, preflight, loop guard,
//! budget check, record, ledger append, HTTP forward) against an in-process
//! upstream on loopback, so the numbers are a ceiling on proxy cost for a
//! request the provider would answer far more slowly.

use axum::body::Body;
use axum::response::Response;
use axum::Router;
use ctxra_engine::config::{default_config, CtxraConfig};
use ctxra_engine::proxy::{start_proxy_server, ProxyOptions};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

const UPSTREAM_BODY: &str = r#"{"id":"msg_bench","type":"message","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":1200,"output_tokens":300,"cache_read_input_tokens":4000,"cache_creation_input_tokens":0}}"#;

async fn echo_upstream() -> Response {
    Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .body(Body::from(UPSTREAM_BODY))
        .unwrap()
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[tokio::main]
async fn main() {
    let upstream_app = Router::new().fallback(echo_upstream);
    let upstream_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let upstream_port = upstream_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(upstream_listener, upstream_app).await;
    });

    let data_dir = std::env::temp_dir().join(format!("ctxra-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).unwrap();

    let mut config: CtxraConfig = default_config();
    config.proxy.host = "127.0.0.1".to_string();
    config.proxy.port = 0;
    config.proxy.upstream_url = format!("http://127.0.0.1:{}", upstream_port);
    config.proxy.timeout_ms = 5000.0;
    // Benchmarks run thousands of requests: lift the caps out of the way.
    config.budgets.daily_tokens = 1e12;
    config.budgets.monthly_tokens = 1e12;
    config.budgets.daily_usd = 1e9;
    config.budgets.monthly_usd = 1e9;

    let proxy = start_proxy_server(ProxyOptions {
        config,
        engine: None,
        data_dir: None,
        cwd: Some(data_dir.clone()),
        logger: None,
        now: None,
        host: None,
        port: None,
        claude_dir: None,
    })
    .await
    .unwrap();
    let url = proxy.url.clone();

    let client = Arc::new(reqwest::Client::new());
    let body_template = |i: usize| {
        serde_json::to_string(&json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 512,
            "messages": [
                {"role": "user", "content": "Please refactor the proxy handler and run the tests"},
                {"role": "assistant", "content": "Working on it."},
                {"role": "user", "content": format!("step {i}: read the handler and summarize the change")}
            ]
        }))
        .unwrap()
    };

    // warm-up
    for i in 0..20 {
        let _ = client
            .post(format!("{}/v1/messages", url))
            .header("content-type", "application/json")
            .body(body_template(i))
            .send()
            .await
            .unwrap();
    }

    // sequential latency
    let n_seq = 300usize;
    let mut latencies: Vec<Duration> = Vec::with_capacity(n_seq);
    let seq_start = Instant::now();
    for i in 0..n_seq {
        let t0 = Instant::now();
        let resp = client
            .post(format!("{}/v1/messages", url))
            .header("content-type", "application/json")
            .body(body_template(i))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let _ = resp.bytes().await.unwrap();
        latencies.push(t0.elapsed());
    }
    let seq_total = seq_start.elapsed();
    latencies.sort();
    println!("sequential requests: {}", n_seq);
    println!(
        "  total: {:.2?}  mean: {:.2?}  throughput: {:.0} req/s",
        seq_total,
        seq_total / n_seq as u32,
        n_seq as f64 / seq_total.as_secs_f64()
    );
    println!(
        "  p50: {:.2?}  p95: {:.2?}  p99: {:.2?}  max: {:.2?}",
        percentile(&latencies, 0.50),
        percentile(&latencies, 0.95),
        percentile(&latencies, 0.99),
        latencies.last().copied().unwrap_or_default()
    );

    // concurrent throughput
    let concurrency = 64usize;
    let per_task = 40usize;
    let conc_start = Instant::now();
    let mut handles = Vec::new();
    for t in 0..concurrency {
        let client = client.clone();
        let url = url.clone();
        handles.push(tokio::spawn(async move {
            let mut ok = 0usize;
            for i in 0..per_task {
                let resp = client
                    .post(format!("{}/v1/messages", url))
                    .header("content-type", "application/json")
                    .body(body_template(t * per_task + i))
                    .send()
                    .await
                    .unwrap();
                if resp.status().as_u16() == 200 {
                    ok += 1;
                }
                let _ = resp.bytes().await.unwrap();
            }
            ok
        }));
    }
    let mut conc_ok = 0usize;
    for h in handles {
        conc_ok += h.await.unwrap();
    }
    let conc_total = conc_start.elapsed();
    let total_reqs = concurrency * per_task;
    println!(
        "concurrent requests: {} (concurrency {})",
        total_reqs, concurrency
    );
    println!(
        "  completed: {}  total: {:.2?}  throughput: {:.0} req/s",
        conc_ok,
        conc_total,
        total_reqs as f64 / conc_total.as_secs_f64()
    );

    let snap: Value = client
        .get(format!("{}/metrics", url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    println!("metered total: {}", snap["requestStats"]["total"]);
    proxy.close().await;
    let _ = std::fs::remove_dir_all(&data_dir);
}
