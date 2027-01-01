//! Checks `update_usage` on your own Claude Code logs. Reads them, writes only to a temporary
//! folder, calls no API, and prints no amounts, paths or ids.
//!
//! cargo run --release --example bench_usage -- ~/.claude 2026-12-31T00:00:00
//!
//! The time should be 30 days after the start of its month, so that the audit covers the same
//! days. Every measured update is a new process that reads one added response and saves the state.

use ctxra_engine::claude_audit::audit_claude_logs;
use ctxra_engine::claude_usage::{update_usage, UpdateOptions, UsageTotals};
use ctxra_engine::default_config;
use ctxra_engine::util::{iso_string, parse_iso_ms};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const RUNS: usize = 100;

fn update(claude: &Path, dir: &Path, now: i64, limit: Option<Duration>) -> Option<UsageTotals> {
    let options = UpdateOptions {
        session_log: Some(&dir.join("own.jsonl")),
        deadline: limit.map(|limit| Instant::now() + limit),
        now,
    };
    update_usage(&default_config(), claude, &dir.join("usage.json"), &options)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let claude = PathBuf::from(args.first().expect("the Claude Code folder"));
    let now = args.get(1).and_then(|text| parse_iso_ms(text));
    let now = now.expect("a time such as 2026-12-31T00:00:00");
    if let Some(dir) = args.get(2) {
        let limit = Some(Duration::from_millis(500));
        let done = update(&claude, Path::new(dir), now, limit).is_some_and(|t| t.complete);
        std::process::exit(!done as i32);
    }

    let dir = std::env::temp_dir().join(format!("ctxra-bench-usage-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let started = Instant::now();
    let totals = update(&claude, &dir, now, None).expect("a free state");
    println!("first update    {:.1} s", started.elapsed().as_secs_f64());
    let audit = audit_claude_logs(&default_config(), &claude, now);
    println!("responses       {}", audit.responses);
    println!(
        "against audit   cost {:+.9}%, tokens {:+}",
        (totals.month.usd / audit.cost_usd - 1.0) * 100.0,
        totals.month.tokens as i64 - audit.capped_tokens as i64
    );
    let size = std::fs::metadata(dir.join("usage.json")).unwrap().len();
    println!("state file      {:.1} MB", size as f64 / 1e6);

    let mut own = std::fs::File::create(dir.join("own.jsonl")).unwrap();
    let mut times = Vec::new();
    let mut incomplete = 0;
    for run in 0..RUNS {
        let at = iso_string(now - 1);
        writeln!(own, r#"{{"type":"assistant","timestamp":"{at}","message":{{"id":"bench-{run}","model":"claude-opus-5-6","usage":{{"input_tokens":1,"output_tokens":1}}}}}}"#).unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args([&args[0], &args[1]]).arg(&dir);
        let started = Instant::now();
        incomplete += !child.status().unwrap().success() as usize;
        times.push(started.elapsed().as_secs_f64() * 1e3);
    }
    times.sort_by(f64::total_cmp);
    println!(
        "later updates   p50 {:.0} ms, p95 {:.0} ms, slowest {:.0} ms ({RUNS} processes, {incomplete} incomplete)",
        times[RUNS / 2], times[RUNS * 95 / 100], times[RUNS - 1]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
