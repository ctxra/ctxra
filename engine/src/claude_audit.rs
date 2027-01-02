//! Finds Claude Code on this computer and adds up its recent session logs. Calls no API;
//! only totals leave this module, never a prompt, path or session id.

use crate::config::{resolve_price, CtxraConfig};
use crate::finops::{compute_cost_usd_for, normalize_usage, NormalizedUsage};
use crate::util::{day_key_of, parse_iso_ms};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

pub const AUDIT_DAYS: i64 = 30;
const DAY_MS: i64 = 86_400_000;
/// The longest prompt-cache lifetime.
const CACHE_TTL_MS: i64 = 60 * 60_000;
/// Smaller gaps are ordinary cache-block rounding.
const MIN_REWRITE_TOKENS: u64 = 2_000;

type Env = HashMap<String, String>;

fn env_value<'a>(env: &'a Env, name: &str) -> Option<&'a str> {
    env.get(name).map(String::as_str).filter(|v| !v.is_empty())
}

/// Where Claude Code keeps its settings and session logs.
pub fn claude_config_dir(env: &Env) -> PathBuf {
    match env_value(env, "CLAUDE_CONFIG_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(env_value(env, "HOME").unwrap_or_default()).join(".claude"),
    }
}

/// What Claude Code on this computer sends its requests to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BaseUrlState {
    Default,
    Proxy,
    Other,
    Unreadable,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeInstall {
    pub found: bool,
    pub version: Option<String>,
    pub base_url: BaseUrlState,
}

fn claude_version(file: &Path, env: &Env) -> Option<String> {
    let mut child = Command::new(file)
        .arg("--version")
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    while child.try_wait().ok()?.is_none() {
        if started.elapsed() > Duration::from_secs(3) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    let version = regex::Regex::new(r"[0-9]+\.[0-9]+\.[0-9]+").ok()?;
    version.find(&text).map(|found| found.as_str().to_string())
}

fn comparable(url: &str) -> String {
    url.replacen("//localhost", "//127.0.0.1", 1)
        .trim_end_matches('/')
        .to_string()
}

pub fn detect_claude(env: &Env, proxy_url: &str) -> ClaudeInstall {
    let file = std::env::split_paths(env_value(env, "PATH").unwrap_or_default())
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("claude"))
        .find(|file| file.exists());

    let settings = match fs::read(claude_config_dir(env).join("settings.json")) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).map_err(|_| ()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Value::Null),
        Err(_) => Err(()),
    };
    let base_url = match &settings {
        Err(()) => BaseUrlState::Unreadable,
        // The settings file wins over the shell.
        Ok(settings) => match settings["env"]["ANTHROPIC_BASE_URL"]
            .as_str()
            .or_else(|| env_value(env, "ANTHROPIC_BASE_URL"))
        {
            None | Some("") => BaseUrlState::Default,
            Some(url) if comparable(url) == comparable(proxy_url) => BaseUrlState::Proxy,
            Some(_) => BaseUrlState::Other,
        },
    };
    ClaudeInstall {
        found: file.is_some(),
        version: file.and_then(|file| claude_version(&file, env)),
        base_url,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogAudit {
    pub log_files: usize,
    pub sessions: usize,
    pub responses: usize,
    pub cost_usd: f64,
    pub cache_hit_ratio: f64,
    /// Times a session wrote its old context to the cache again after 60+ idle minutes.
    pub idle_rewrites: usize,
    /// What those rewrites cost more than reading the context from a live cache.
    pub idle_extra_usd: f64,
    pub active_days: usize,
    /// Days whose usage was above a daily cap in the config.
    pub days_over_cap: usize,
    /// Tokens as the caps count them: without cache reads.
    pub capped_tokens: u64,
    pub peak_day_usd: f64,
    pub peak_day_tokens: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Caps {
    pub daily_tokens: f64,
    pub monthly_tokens: f64,
    pub daily_usd: f64,
    pub monthly_usd: f64,
}

impl Caps {
    pub fn of(config: &CtxraConfig) -> Self {
        let caps = &config.budgets;
        Caps {
            daily_tokens: caps.daily_tokens,
            monthly_tokens: caps.monthly_tokens,
            daily_usd: caps.daily_usd,
            monthly_usd: caps.monthly_usd,
        }
    }

    /// The caps under their names in the config file.
    pub fn entries(&self) -> [(&'static str, f64); 4] {
        [
            ("dailyTokens", self.daily_tokens),
            ("monthlyTokens", self.monthly_tokens),
            ("dailyUsd", self.daily_usd),
            ("monthlyUsd", self.monthly_usd),
        ]
    }
}

/// Usage plus 25%, rounded up to two or three digits: the busiest day then sits at the default
/// warning line.
fn with_room(used: f64) -> f64 {
    let target = used * 1.25;
    let mut step = 1.0;
    while target / step >= 100.0 {
        step *= 10.0;
    }
    (target / step).ceil() * step
}

/// Caps that would have let the last 30 days through, or `None` when the current ones do. Never
/// lowers a cap.
pub fn suggest_caps(caps: &Caps, logs: &LogAudit) -> Option<Caps> {
    let fit = |cap: f64, used: f64| if used > cap { with_room(used) } else { cap };
    let suggested = Caps {
        daily_tokens: fit(caps.daily_tokens, logs.peak_day_tokens as f64),
        monthly_tokens: fit(caps.monthly_tokens, logs.capped_tokens as f64),
        daily_usd: fit(caps.daily_usd, logs.peak_day_usd),
        monthly_usd: fit(caps.monthly_usd, logs.cost_usd),
    };
    (suggested != *caps).then_some(suggested)
}

/// The parts of a log row that are needed; message text is skipped while parsing.
#[derive(Deserialize)]
pub(crate) struct Row {
    #[serde(rename = "type")]
    kind: Option<String>,
    subtype: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Value>,
}

pub(crate) struct Logged {
    pub at: i64,
    session: String,
    pub model: String,
    pub usage: NormalizedUsage,
}

/// `None` for a torn line.
pub(crate) fn parse_row(line: &[u8]) -> Option<Row> {
    serde_json::from_slice(line).ok()
}

impl Row {
    /// The model response on this line, with its id.
    pub(crate) fn response(self) -> Option<(String, Logged)> {
        let message = self
            .message
            .filter(|_| self.kind.as_deref() == Some("assistant"))?;
        let (id, model, usage) = (message.id?, message.model?, message.usage?);
        let at = parse_iso_ms(self.timestamp.as_deref()?)?;
        if model == "<synthetic>" || !usage.is_object() {
            return None;
        }
        let logged = Logged {
            at,
            session: self.session_id.unwrap_or_default(),
            model,
            usage: normalize_usage(Some(&usage)),
        };
        Some((id, logged))
    }
}

fn prompt_of(usage: &NormalizedUsage) -> u64 {
    usage.input_tokens + usage.cache_read_tokens + usage.cache_creation_tokens
}

/// Logs that changed after `since`, with their size.
pub(crate) fn collect_logs(dir: &Path, since: i64, found: &mut Vec<(PathBuf, u64)>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => collect_logs(&path, since, found),
            Ok(kind) if kind.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") => {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let at = meta
                    .modified()
                    .ok()
                    .and_then(|at| at.duration_since(UNIX_EPOCH).ok());
                if at.is_some_and(|at| at.as_millis() as i64 >= since) {
                    found.push((path, meta.len()));
                }
            }
            _ => {}
        }
    }
}

/// Adds up the Claude Code session logs of the last 30 days.
///
/// The window ends at `now` to the millisecond, so a later run can show a little less: every
/// response that has become older than 30 days leaves the total. The same logs and the same `now`
/// always give the same total, and a response that is in the logs many times is counted once.
pub fn audit_claude_logs(config: &CtxraConfig, config_dir: &Path, now: i64) -> LogAudit {
    let since = now - AUDIT_DAYS * DAY_MS;
    let mut files = Vec::new();
    collect_logs(&config_dir.join("projects"), since, &mut files);
    files.sort_by(|(a, _), (b, _)| a.as_os_str().cmp(b.as_os_str()));

    let assistant = memchr::memmem::Finder::new("\"assistant\"");
    let compact = memchr::memmem::Finder::new("\"compact_boundary\"");
    let mut responses: Vec<Logged> = Vec::new(); // the log repeats a response per content block
    let mut index: HashMap<String, usize> = HashMap::new();
    // Per log: (response, copied from another log), or None where the context was compacted.
    let mut timelines: Vec<Vec<Option<(usize, bool)>>> = Vec::new();

    for (file, _) in &files {
        let mut timeline = Vec::new();
        let mut in_this_log: HashSet<usize> = HashSet::new();
        let log = fs::read(file).unwrap_or_default();
        for line in log.split(|byte| *byte == b'\n') {
            if assistant.find(line).is_none() && compact.find(line).is_none() {
                continue;
            }
            let Some(row) = parse_row(line) else {
                continue;
            };
            if row.kind.as_deref() == Some("system")
                && row.subtype.as_deref() == Some("compact_boundary")
            {
                timeline.push(None);
            }
            let Some((id, response)) = row.response() else {
                continue;
            };
            let known = index.get(&id).copied();
            let at_index = known.unwrap_or(responses.len());
            if in_this_log.insert(at_index) {
                // A resumed session copies its history.
                timeline.push(Some((at_index, known.is_some())));
            }
            match known {
                None => {
                    index.insert(id, at_index);
                    responses.push(response);
                }
                // Later copies of a response carry the final output count.
                Some(i) if response.usage.output_tokens > responses[i].usage.output_tokens => {
                    responses[i].model = response.model;
                    responses[i].usage = response.usage;
                }
                Some(_) => {}
            }
        }
        timelines.push(timeline);
    }

    let mut audit = LogAudit {
        log_files: files.len(),
        ..Default::default()
    };
    let recent = |response: &Logged| (since..=now).contains(&response.at);
    let mut sessions: HashSet<&str> = HashSet::new();
    let mut days: HashMap<String, (f64, u64)> = HashMap::new(); // USD and tokens
    let (mut read, mut prompt) = (0, 0);
    for response in responses.iter().filter(|r| recent(r)) {
        sessions.insert(&response.session);
        audit.responses += 1;
        let u = &response.usage;
        let usd = compute_cost_usd_for(&resolve_price(config, &response.model).price, u);
        let tokens = u.input_tokens + u.cache_creation_tokens + u.output_tokens;
        audit.cost_usd += usd;
        audit.capped_tokens += tokens;
        let day = days.entry(day_key_of(response.at)).or_default();
        day.0 += usd;
        day.1 += tokens;
        read += u.cache_read_tokens;
        prompt += prompt_of(u);
    }
    audit.sessions = sessions.len();
    audit.active_days = days.len();
    audit.peak_day_usd = days.values().map(|day| day.0).fold(0.0, f64::max);
    audit.peak_day_tokens = days.values().map(|day| day.1).max().unwrap_or(0);
    let caps = &config.budgets;
    let over = |day: &&(f64, u64)| day.0 > caps.daily_usd || day.1 as f64 > caps.daily_tokens;
    audit.days_over_cap = days.values().filter(over).count();
    audit.cache_hit_ratio = read as f64 / prompt.max(1) as f64;

    for timeline in &timelines {
        let mut previous: Option<&Logged> = None;
        for event in timeline {
            let current = event.map(|(i, _)| &responses[i]);
            if let (Some(before), Some(now), Some((_, false))) = (previous, current, event) {
                let u = &now.usage;
                let gap = prompt_of(&before.usage).saturating_sub(u.cache_read_tokens);
                let tokens = u.cache_creation_tokens.min(gap);
                if recent(now) && now.at - before.at > CACHE_TTL_MS && tokens >= MIN_REWRITE_TOKENS
                {
                    let price = resolve_price(config, &now.model).price;
                    let share = u.cache_creation_1h_tokens as f64 / u.cache_creation_tokens as f64;
                    let written = NormalizedUsage {
                        cache_creation_tokens: tokens,
                        cache_creation_1h_tokens: (tokens as f64 * share).round() as u64,
                        ..NormalizedUsage::zero()
                    };
                    let from_cache = NormalizedUsage {
                        cache_read_tokens: tokens,
                        ..NormalizedUsage::zero()
                    };
                    audit.idle_rewrites += 1;
                    audit.idle_extra_usd += compute_cost_usd_for(&price, &written)
                        - compute_cost_usd_for(&price, &from_cache);
                }
            }
            previous = current;
        }
    }
    audit
}
