//! Keeps this month's Claude Code spend up to date by reading only what was added to the session
//! logs. Made for hooks: it never waits for another process, can stop at a deadline, and goes on
//! from there the next time. Calls no API; the state file holds hashes and numbers only.

use crate::claude_audit::{collect_logs, parse_row};
use crate::claude_connect::replace_file;
use crate::config::{resolve_price, CtxraConfig};
use crate::finops::compute_cost_usd_for;
use crate::tokens::sha256_hex;
use crate::util::local_start_ms;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;
use std::time::Instant;

const VERSION: u32 = 1;

/// What one response used. Kept per response, because the log repeats a response on several lines
/// and a resumed session copies it to another file.
#[derive(Clone, Serialize, Deserialize)]
struct Response(
    /* at */ i64,
    /* usd */ f64,
    /* tokens */ u64,
    /* output */ u64,
);

#[derive(Default, Serialize, Deserialize)]
struct State {
    version: u32,
    /// Hash of a log's path, and how many of its bytes were read.
    files: HashMap<u64, u64>,
    /// Hash of a response id. Only this month's.
    responses: HashMap<u64, Response>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Spend {
    pub usd: f64,
    /// Tokens as the caps count them: without cache reads.
    pub tokens: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageTotals {
    pub day: Spend,
    pub month: Spend,
    /// False when the deadline came first. The totals are then too low, never too high.
    pub complete: bool,
}

pub struct UpdateOptions<'a> {
    /// The log of the session that asks. It and its subagents are read first.
    pub session_log: Option<&'a Path>,
    pub deadline: Option<Instant>,
    pub now: i64,
}

fn hash(text: &str) -> u64 {
    u64::from_str_radix(&sha256_hex(text)[..16], 16).expect("hex digits")
}

/// Brings `state_file` up to date and returns today's and this month's spend. `None` when another
/// process is doing that right now, or when there is no place to keep the state.
pub fn update_usage(
    config: &CtxraConfig,
    config_dir: &Path,
    state_file: &Path,
    options: &UpdateOptions,
) -> Option<UsageTotals> {
    fs::create_dir_all(state_file.parent()?).ok()?;
    let lock = File::create(state_file.with_extension("lock")).ok()?;
    lock.try_lock().ok()?; // released when it is dropped, also after a crash

    let month = local_start_ms(options.now, true);
    // A missing, torn or unknown state only means reading the logs again.
    let mut state = fs::read(state_file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<State>(&bytes).ok())
        .filter(|state| state.version == VERSION)
        .unwrap_or_default();
    state.version = VERSION;
    let before = state.responses.len();
    state.responses.retain(|_, response| response.0 >= month);
    let mut changed = state.responses.len() != before;

    let in_time = || options.deadline.map_or(true, |at| Instant::now() < at);
    let mut logs = Vec::new();
    if let Some(log) = options.session_log {
        let size = fs::metadata(log).map_or(0, |meta| meta.len());
        logs.push((log.to_path_buf(), size));
        collect_logs(&log.with_extension(""), month, &mut logs);
    }
    let own = logs.len();
    for round in 0..2 {
        if round == 1 && in_time() {
            collect_logs(&config_dir.join("projects"), month, &mut logs);
        }
        let from = if round == 0 { 0 } else { own };
        for (log, size) in &logs[from..] {
            if !in_time() {
                break;
            }
            let key = hash(&log.to_string_lossy());
            let read = state.files.get(&key).copied().unwrap_or(0);
            if read == *size {
                continue;
            }
            // A log that shrank was written anew.
            let start = if read > *size { 0 } else { read };
            let end = read_log(config, log, start, month, &mut state.responses, &in_time);
            let end = end.unwrap_or(start);
            changed |= end != read;
            state.files.insert(key, end);
        }
    }
    let complete = in_time();
    if changed {
        if let Ok(bytes) = serde_json::to_vec(&state) {
            // On a full disk the same lines are read again next time.
            let _ = replace_file(state_file, &bytes);
        }
    }

    let today = local_start_ms(options.now, false);
    let mut totals = UsageTotals {
        complete,
        ..Default::default()
    };
    for Response(at, usd, tokens, _) in state.responses.values() {
        if *at > options.now {
            continue;
        }
        totals.month.usd += usd;
        totals.month.tokens += tokens;
        if *at >= today {
            totals.day.usd += usd;
            totals.day.tokens += tokens;
        }
    }
    Some(totals)
}

/// Reads whole lines from `start` and returns where the next one begins. A last line without its
/// end is still being written, so it is left for the next time.
fn read_log(
    config: &CtxraConfig,
    log: &Path,
    start: u64,
    since: i64,
    responses: &mut HashMap<u64, Response>,
    in_time: &dyn Fn() -> bool,
) -> io::Result<u64> {
    let mut file = File::open(log)?;
    file.seek(SeekFrom::Start(start))?;
    let mut lines = BufReader::with_capacity(1 << 18, file);
    let assistant = memchr::memmem::Finder::new("\"assistant\"");
    let mut end = start;
    let mut line = Vec::new();
    while in_time() {
        line.clear();
        // An unreadable part keeps what was read before it.
        let length = lines.read_until(b'\n', &mut line).unwrap_or(0);
        if line.last() != Some(&b'\n') {
            break;
        }
        end += length as u64;
        if assistant.find(&line).is_none() {
            continue;
        }
        let Some((id, response)) = parse_row(&line).and_then(|row| row.response()) else {
            continue;
        };
        if response.at < since {
            continue;
        }
        let u = &response.usage;
        let known = responses.entry(hash(&id));
        let at = match &known {
            // Later copies of a response carry the final output count.
            std::collections::hash_map::Entry::Occupied(seen) => {
                if u.output_tokens <= seen.get().3 {
                    continue;
                }
                seen.get().0
            }
            std::collections::hash_map::Entry::Vacant(_) => response.at,
        };
        let price = resolve_price(config, &response.model).price;
        known.insert_entry(Response(
            at,
            compute_cost_usd_for(&price, u),
            u.input_tokens + u.cache_creation_tokens + u.output_tokens,
            u.output_tokens,
        ));
    }
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_audit::audit_claude_logs;
    use crate::config::default_config;
    use crate::util::iso_string;
    use serde_json::json;
    use std::io::Write;
    use std::path::PathBuf;

    const NOW: i64 = 1_798_592_400_000; // 2026-12-30T01:00:00Z

    struct Home(PathBuf);

    impl Home {
        fn new(tag: &str) -> Self {
            let name = format!("ctxra-usage-{tag}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("projects/-work")).unwrap();
            Home(dir)
        }
        fn log(&self, name: &str) -> PathBuf {
            self.0.join("projects/-work").join(name)
        }
        fn add(&self, name: &str, text: &str) {
            let log = self.log(name);
            fs::create_dir_all(log.parent().unwrap()).unwrap();
            let file = fs::OpenOptions::new().create(true).append(true).open(log);
            file.unwrap().write_all(text.as_bytes()).unwrap();
        }
        fn state(&self) -> PathBuf {
            self.0.join("state/usage.json")
        }
        fn update_with(&self, log: Option<&Path>, deadline: Option<Instant>) -> UsageTotals {
            let options = UpdateOptions {
                session_log: log,
                deadline,
                now: NOW,
            };
            update_usage(&default_config(), &self.0, &self.state(), &options).unwrap()
        }
        fn update(&self) -> UsageTotals {
            self.update_with(None, None)
        }
        /// A start from nothing must give the same as all the updates before it, and as the audit.
        fn check(&self) -> UsageTotals {
            let totals = self.update();
            let _ = fs::remove_file(self.state());
            let anew = self.update();
            let audit = audit_claude_logs(&default_config(), &self.0, NOW);
            for other in [anew.month.usd, audit.cost_usd] {
                assert!((totals.month.usd - other).abs() < 1e-9, "{other}");
            }
            assert_eq!(totals.month.tokens, anew.month.tokens);
            assert_eq!(totals.month.tokens, audit.capped_tokens);
            totals
        }
    }

    fn row(id: &str, at: i64, output: u64) -> String {
        let usage = json!({"input_tokens": 100, "output_tokens": output, "cache_read_input_tokens": 5000, "cache_creation_input_tokens": 10});
        let message = json!({"id": id, "model": "claude-opus-5-6", "usage": usage});
        let row = json!({"type": "assistant", "timestamp": iso_string(at), "sessionId": "s", "message": message});
        format!("{row}\n")
    }

    #[test]
    fn a_response_on_several_lines_counts_once_also_between_updates() {
        let home = Home::new("repeat");
        home.add("a.jsonl", &row("m1", NOW - 5, 1));
        assert_eq!(home.update().month.tokens, 111);
        home.add("a.jsonl", &row("m1", NOW - 4, 50));
        home.add("a.jsonl", &row("m1", NOW - 3, 50));
        assert_eq!(home.update().month.tokens, 160);
        home.add(
            "resumed.jsonl",
            &(row("m1", NOW - 5, 50) + &row("m2", NOW - 1, 7)),
        );
        assert_eq!(home.update().month.tokens, 160 + 117);
        home.check();
    }

    #[test]
    fn a_line_that_is_still_being_written_is_read_later() {
        let home = Home::new("torn");
        let (first, second) = (row("m1", NOW - 2, 1), row("m2", NOW - 1, 1));
        let (half, rest) = second.split_at(60);
        home.add("a.jsonl", &format!("{first}{half}"));
        assert_eq!(home.update().month.tokens, 111);
        home.add("a.jsonl", rest.trim_end());
        assert_eq!(home.update().month.tokens, 111);
        home.add("a.jsonl", "\n");
        assert_eq!(home.update().month.tokens, 222);
        home.check();
    }

    #[test]
    fn subagents_other_sessions_and_a_rewritten_log_are_counted() {
        let home = Home::new("files");
        home.add("a.jsonl", &(row("m1", NOW - 3, 1) + &row("m2", NOW - 3, 1)));
        home.add("a/subagents/agent-1.jsonl", &row("m3", NOW - 2, 1));
        home.add("b.jsonl", &row("m4", NOW - 1, 1));
        let own = home.log("a.jsonl");
        let totals = home.update_with(Some(&own), None);
        assert_eq!((totals.month.tokens, totals.complete), (444, true));
        fs::write(&own, row("m5", NOW - 1, 1)).unwrap();
        assert_eq!(home.update().month.tokens, 555); // what was spent stays spent
    }

    #[test]
    fn a_deadline_stops_the_reading_and_the_next_update_goes_on() {
        let home = Home::new("deadline");
        home.add("a.jsonl", &row("m1", NOW - 1, 1));
        let totals = home.update_with(None, Some(Instant::now()));
        assert_eq!((totals.month.tokens, totals.complete), (0, false));
        let totals = home.check();
        assert_eq!((totals.month.tokens, totals.complete), (111, true));
    }

    #[test]
    fn days_and_months_start_at_local_midnight() {
        let home = Home::new("days");
        let (today, month) = (local_start_ms(NOW, false), local_start_ms(NOW, true));
        home.add("a.jsonl", &row("m1", month - 1, 1));
        home.add("a.jsonl", &row("m2", month, 1));
        home.add("a.jsonl", &row("m3", today - 1, 1));
        home.add("a.jsonl", &row("m4", today, 1));
        let totals = home.update();
        assert_eq!((totals.day.tokens, totals.month.tokens), (111, 333));
    }

    #[test]
    fn a_broken_state_is_rebuilt_and_a_state_that_cannot_be_saved_is_no_error() {
        let home = Home::new("state");
        home.add("a.jsonl", &row("m1", NOW - 1, 1));
        home.update();
        for broken in ["", "{\"version\":1,\"fi", "{\"version\":99}"] {
            fs::write(home.state(), broken).unwrap();
            assert_eq!(home.update().month.tokens, 111, "{broken}");
        }
        // A folder in the way makes every save fail, like a full disk.
        fs::remove_file(home.state()).unwrap();
        fs::create_dir(home.state()).unwrap();
        for _ in 0..2 {
            assert_eq!(home.update().month.tokens, 111);
        }
    }

    #[test]
    fn a_second_process_does_not_wait() {
        let home = Home::new("lock");
        home.add("a.jsonl", &row("m1", NOW - 1, 1));
        home.update();
        let lock = File::open(home.state().with_extension("lock")).unwrap();
        lock.try_lock().unwrap();
        let options = UpdateOptions {
            session_log: None,
            deadline: None,
            now: NOW,
        };
        let busy = update_usage(&default_config(), &home.0, &home.state(), &options);
        assert_eq!(busy, None);
    }

    #[test]
    fn the_state_holds_no_path_and_no_id() {
        let home = Home::new("private");
        home.add("secret-project.jsonl", &row("msg_visible", NOW - 1, 1));
        home.update();
        let state = fs::read_to_string(home.state()).unwrap();
        assert!(!state.contains("secret") && !state.contains("visible"));
    }
}
