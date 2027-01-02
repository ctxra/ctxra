//! `clap`-based CLI: `init`, `proxy`, `metrics`, `handoff create|auto|show|list|validate`.

use crate::claude_audit::{
    audit_claude_logs, claude_config_dir, detect_claude, suggest_caps, BaseUrlState, Caps,
    ClaudeInstall, LogAudit, AUDIT_DAYS,
};
use crate::claude_connect::{
    connect_claude, disconnect_claude, local_proxy_url, proxy_answers, release_sessions, Undo,
};
use crate::claude_log::{find_claude_log, fit_session_draft, read_claude_log};
use crate::config::SecretGuardMode;
use crate::config::{
    default_config, default_config_path, load_config, CtxraConfig, LoadConfigOptions, LoadedConfig,
    CTXRA_VERSION,
};
use crate::finops::{FinOpsEngine, FinOpsEngineOptions, FinOpsSnapshot, MAIN_AGENT};
use crate::handoff::{
    create_handoff_packet_with_options, handoff_to_json, handoff_to_markdown,
    validate_handoff_packet, HandoffCreateOptions, DEFAULT_HANDOFF_TOKEN_BUDGET,
};
use crate::handoff_store::HandoffStore;
use crate::idle_handoff::new_session_command;
use crate::paint::{Paint, Tone};
use crate::proxy::{
    format_log_event, render_prometheus, start_proxy_server, ProxyLogEvent, ProxyLogger,
    ProxyOptions,
};
use crate::secret_guard::{create_secret_guard, redact_deep};
use crate::util::{fmt_pct, fmt_tokens, fmt_usd, group_thousands, now_ms};
use clap::Parser;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct CliIo {
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub stdout: Arc<dyn Fn(&str) + Send + Sync>,
    pub stderr: Arc<dyn Fn(&str) + Send + Sync>,
    /// Whether the proxy answers at an address.
    pub proxy_answers: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    /// How long open Claude Code sessions get to read changed settings.
    pub settle: Duration,
    pub paint: Paint,
}

impl CliIo {
    pub fn from_env() -> Self {
        let env = std::env::vars().collect();
        CliIo {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            paint: Paint::for_output(std::io::stdout().is_terminal(), &env),
            env,
            now: Arc::new(now_ms),
            stdout: Arc::new(|text| {
                use std::io::Write;
                let mut out = std::io::stdout();
                let _ = out.write_all(text.as_bytes());
                let _ = out.flush();
            }),
            stderr: Arc::new(|text| {
                use std::io::Write;
                let mut err = std::io::stderr();
                let _ = err.write_all(text.as_bytes());
                let _ = err.flush();
            }),
            proxy_answers: Arc::new(proxy_answers),
            settle: Duration::from_secs(5),
        }
    }

    pub fn out(&self, text: &str) {
        (self.stdout)(text);
    }

    pub fn err(&self, text: &str) {
        (self.stderr)(text);
    }
}

pub fn help_text() -> String {
    format!(
        "Ctxra v{CTXRA_VERSION} — token FinOps, loop guard, and session handoff for coding agents

USAGE
  ctxra <command> [options]

COMMANDS
  init       Create .ctxra/config.json with default budgets, loop guard, and pricing
  proxy      Start the local FinOps reverse proxy (default 127.0.0.1:8787)
  audit      Sum up what your Claude Code sessions cost in the last 30 days
  connect    Send Claude Code through the proxy (disconnect undoes it)
  metrics    Show spend, prompt-cache rate, loop stats, and budget status
  handoff    Create and inspect ~2,000-token handoff packets between agents

GLOBAL OPTIONS
  -h, --help       Show this help
  -v, --version    Print the version

Run `ctxra <command> --help` for command-specific options.\n"
    )
}

pub fn handoff_help() -> String {
    format!(
        "Usage: ctxra handoff <create|auto|show|list|validate> [options]

Create a ~2,000-token handoff packet so the next agent (Claude Code → Cursor → Codex)
starts with the goal, decisions, failed attempts, and next steps instead of re-reading
the whole session.

  ctxra handoff create --file handoff.json [--from claude-code] [--to cursor]
      Build, validate, redact secrets, and save a packet from a JSON input file.
      Input fields: goal (required), touchedFiles, decisions, failedAttempts,
      nextSteps, openQuestions, from, to, project, tokenBudget (number or {{ limit }}).

  ctxra handoff create --goal \"Ship the proxy\" [--from codex --to claude-code]
      Quick packet with only a goal.

  ctxra handoff auto [--session latest]
      Draft a packet from a Claude Code session log on this computer, without calling a model.
      Takes latest (this folder), a session id from `ctxra metrics`, or a .jsonl file.

  ctxra handoff show [id] [--format md|json] [--out <file>]
      Print a saved packet (default: the latest).

  ctxra handoff list [--limit 20] [--json]
      List saved packets, newest first.

  ctxra handoff validate <file> [--json]
      Validate a packet JSON file without saving it.

Options
  --data-dir <dir>       Where handoffs.jsonl lives (default: config dataDir, \".ctxra\")
  --config <path>        Config file (default: .ctxra/config.json)
  --limit <tokens>       Token budget for the packet (default: {DEFAULT_HANDOFF_TOKEN_BUDGET})
  --allow-over-budget    Save even if the packet exceeds its token budget
  --no-redact            Do not mask secrets found in packet text
  -h, --help             Show this help\n"
    )
}

fn proxy_usage() -> String {
    "Usage: ctxra proxy [options]

Options:
  --port <n>            Listen port (default 8787)
  --host <addr>         Bind address (default 127.0.0.1)
  --upstream <url>      Upstream API base URL (default https://api.anthropic.com)
  --data-dir <dir>      Where usage.jsonl lives (default .ctxra)
  --config <path>       Config file (default .ctxra/config.json)
  --daily-usd <n>       Override daily USD cap
  --monthly-usd <n>     Override monthly USD cap
  --daily-tokens <n>    Override daily token cap
  --monthly-tokens <n>  Override monthly token cap
  --warn-ratio <0-1>    Warn threshold as a fraction of each cap (default 0.8)
  --auto-handoff        When a session comes back after its prompt cache expired, pause its first
                        request once and have a handoff packet ready, made without a model
  --quiet               Do not log requests
  -h, --help            Show this help\n"
        .to_string()
}

fn metrics_usage() -> String {
    "Usage: ctxra metrics [options]

Options:
  --url <url>         Running proxy URL (default: http://<proxy.host>:<proxy.port>)
  --json              Print the raw snapshot JSON
  --prometheus        Print Prometheus text exposition
  --timeout <ms>      How long to wait for the live proxy (default 1500)
  --config <path>     Config file (default .ctxra/config.json)
  --data-dir <dir>    Ledger directory for the offline fallback (default .ctxra)
  -h, --help          Show this help\n"
        .to_string()
}

fn handoff_create_usage(auto: bool) -> String {
    let head = if auto {
        "Usage: ctxra handoff auto [--session <id>] [options]

Options:
  --session <id>       Claude Code session log: latest (default), a session id, or a .jsonl file
  --goal <text>        Replace the goal taken from the log"
    } else {
        "Usage: ctxra handoff create (--file <handoff.json> | --goal <text>) [options]

Options:
  --file <path>        JSON input (goal, touchedFiles, decisions, failedAttempts, nextSteps, ...)
  --goal <text>        Quick goal without an input file"
    };
    format!(
        "{head}
  --from <agent>       Sending agent (default: claude-code, or \"from\" in the input)
  --to <agent>         Receiving agent
  --project <name>     Project label
  --limit <tokens>     Token budget (default {DEFAULT_HANDOFF_TOKEN_BUDGET})
  --format <md|json>   Output format (default md)
  --allow-over-budget  Save even when the packet exceeds its token budget
  --no-redact          Do not mask secrets in packet text
  --data-dir <dir>     Where handoffs.jsonl lives (default .ctxra)
  --config <path>      Config file (default .ctxra/config.json)
  -h, --help           Show this help\n"
    )
}

const HANDOFF_SHOW_USAGE: &str =
    "Usage: ctxra handoff show [id|latest] [--format md|json] [--out <file>] [--data-dir <dir>]\n";
const HANDOFF_LIST_USAGE: &str =
    "Usage: ctxra handoff list [--limit 20] [--json] [--data-dir <dir>]\n";
const HANDOFF_VALIDATE_USAGE: &str = "Usage: ctxra handoff validate <file> [--json]\n";

/* -------------------------------------------------------------------------- */
/*                              clap arg structs                              */
/* -------------------------------------------------------------------------- */

#[derive(Parser, Debug)]
#[command(
    name = "ctxra init",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct InitCmd {
    #[arg(long)]
    force: bool,
    #[arg(long)]
    config: Option<String>,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra proxy",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct ProxyCmd {
    #[arg(long)]
    port: Option<String>,
    #[arg(long)]
    host: Option<String>,
    #[arg(long)]
    upstream: Option<String>,
    #[arg(long = "data-dir")]
    data_dir: Option<String>,
    #[arg(long)]
    config: Option<String>,
    #[arg(long = "daily-usd")]
    daily_usd: Option<String>,
    #[arg(long = "monthly-usd")]
    monthly_usd: Option<String>,
    #[arg(long = "daily-tokens")]
    daily_tokens: Option<String>,
    #[arg(long = "monthly-tokens")]
    monthly_tokens: Option<String>,
    #[arg(long = "warn-ratio")]
    warn_ratio: Option<String>,
    #[arg(long = "auto-handoff")]
    auto_handoff: bool,
    #[arg(long)]
    quiet: bool,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra audit",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct AuditCmd {
    #[arg(long)]
    json: bool,
    #[arg(long)]
    share: bool,
    #[arg(long)]
    apply_caps: bool,
    #[arg(long)]
    config: Option<String>,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra connect",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct ConnectCmd {
    targets: Vec<String>,
    #[arg(long)]
    config: Option<String>,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra disconnect",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct DisconnectCmd {
    targets: Vec<String>,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra metrics",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct MetricsCmd {
    #[arg(long)]
    url: Option<String>,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    prometheus: bool,
    #[arg(long)]
    timeout: Option<String>,
    #[arg(long)]
    config: Option<String>,
    #[arg(long = "data-dir")]
    data_dir: Option<String>,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra handoff create",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct HandoffCreateCmd {
    #[arg(long)]
    file: Option<String>,
    #[command(flatten)]
    packet: HandoffPacketArgs,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra handoff auto",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct HandoffAutoCmd {
    #[arg(long)]
    session: Option<String>,
    #[command(flatten)]
    packet: HandoffPacketArgs,
}

#[derive(clap::Args, Debug)]
struct HandoffPacketArgs {
    #[arg(long)]
    goal: Option<String>,
    #[arg(long)]
    from: Option<String>,
    #[arg(long)]
    to: Option<String>,
    #[arg(long)]
    project: Option<String>,
    #[arg(long)]
    limit: Option<String>,
    #[arg(long)]
    format: Option<String>,
    #[arg(long = "allow-over-budget")]
    allow_over_budget: bool,
    #[arg(long = "no-redact")]
    no_redact: bool,
    #[arg(long = "data-dir")]
    data_dir: Option<String>,
    #[arg(long)]
    config: Option<String>,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra handoff show",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct HandoffShowCmd {
    #[arg(value_name = "ID")]
    id: Option<String>,
    #[arg(long)]
    format: Option<String>,
    #[arg(long)]
    out: Option<String>,
    #[arg(long = "data-dir")]
    data_dir: Option<String>,
    #[arg(long)]
    config: Option<String>,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra handoff list",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct HandoffListCmd {
    #[arg(long)]
    limit: Option<String>,
    #[arg(long)]
    json: bool,
    #[arg(long = "data-dir")]
    data_dir: Option<String>,
    #[arg(long)]
    config: Option<String>,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

#[derive(Parser, Debug)]
#[command(
    name = "ctxra handoff validate",
    disable_help_flag = true,
    disable_version_flag = true
)]
struct HandoffValidateCmd {
    #[arg(value_name = "FILE")]
    file_pos: Option<String>,
    #[arg(long = "file")]
    file_opt: Option<String>,
    #[arg(long)]
    json: bool,
    #[arg(short = 'h', long = "help")]
    help: bool,
}

fn parse_cli<T: Parser>(args: &[String], usage: &str, io: &CliIo) -> Option<T> {
    let argv = std::iter::once("ctxra".to_string()).chain(args.iter().cloned());
    match T::try_parse_from(argv) {
        Ok(cmd) => Some(cmd),
        Err(error) => {
            io.err(&format!("{}\n\n{}\n", error, usage));
            None
        }
    }
}

fn num_opt(raw: &Option<String>, key: &str, errors: &mut Vec<String>) -> Option<f64> {
    let raw = raw.as_ref()?;
    match raw.trim().parse::<f64>() {
        Ok(n) if n.is_finite() => Some(n),
        _ => {
            errors.push(format!("--{} must be a number (got \"{}\")", key, raw));
            None
        }
    }
}

fn resolve_path(cwd: &Path, target: &str) -> PathBuf {
    let p = Path::new(target);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn display_path(cwd: &Path, target: &Path) -> String {
    match target.strip_prefix(cwd) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel.display().to_string(),
        _ => target.display().to_string(),
    }
}

fn pad_end(s: &str, width: usize) -> String {
    let len = s.encode_utf16().count();
    if len >= width {
        s.to_string()
    } else {
        format!("{}{}", s, " ".repeat(width - len))
    }
}

fn slice_chars(s: &str, count: usize) -> String {
    s.chars().take(count).collect()
}

fn load_config_or_report(
    io: &CliIo,
    config_flag: Option<&str>,
    overrides: Option<&Value>,
) -> Option<LoadedConfig> {
    let options = LoadConfigOptions {
        cwd: io.cwd.clone(),
        config_path: config_flag,
        env: Some(&io.env),
        overrides,
    };
    match load_config(&options) {
        Ok(loaded) => Some(loaded),
        Err(error) => {
            io.err(&format!("Config error: {}\n", error));
            None
        }
    }
}

/* -------------------------------------------------------------------------- */
/*                                    init                                    */
/* -------------------------------------------------------------------------- */

fn cmd_init(args: &[String], io: &CliIo) -> i32 {
    let usage = "Usage: ctxra init [--force] [--config <path>]\n";
    let Some(cmd) = parse_cli::<InitCmd>(args, usage, io) else {
        return 1;
    };
    if cmd.help {
        io.out(usage);
        return 0;
    }

    let config_path = match &cmd.config {
        Some(flag) => resolve_path(&io.cwd, flag),
        None => default_config_path(&io.cwd),
    };
    if config_path.exists() && !cmd.force {
        io.err(&format!(
            "Config already exists at {} (use --force to overwrite)\n",
            display_path(&io.cwd, &config_path)
        ));
        return 1;
    }

    if let Some(parent) = config_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(&default_config()).unwrap_or_else(|_| "{}".to_string())
    );
    if let Err(error) = std::fs::write(&config_path, text) {
        io.err(&format!(
            "Could not write {}: {}\n",
            config_path.display(),
            error
        ));
        return 1;
    }

    let shown = display_path(&io.cwd, &config_path);
    io.out(
        &[
            format!("Created {}", shown),
            String::new(),
            "Next steps".to_string(),
            "  1. Start the proxy".to_string(),
            "       ctxra proxy".to_string(),
            "  2. Point your agents at it".to_string(),
            "       ctxra connect claude                              # Claude Code; undo with: ctxra disconnect claude".to_string(),
            "       export ANTHROPIC_BASE_URL=http://127.0.0.1:8787   # other Anthropic clients".to_string(),
            "       export OPENAI_BASE_URL=http://127.0.0.1:8787/v1   # with --upstream https://api.openai.com".to_string(),
            "  3. Watch spend, prompt-cache hit rate, and loop alerts".to_string(),
            "       ctxra metrics".to_string(),
            "  4. Carry context to the next agent in ~2,000 tokens".to_string(),
            "       ctxra handoff create --file handoff.json".to_string(),
            String::new(),
        ]
        .join("\n"),
    );
    let Some(loaded) = load_config_or_report(io, cmd.config.as_deref(), None) else {
        return 1;
    };
    let (claude, logs) = run_audit(&loaded.config, io);
    io.out(&format!(
        "\n{}",
        format_audit(&loaded.config, &claude, &logs, io.paint)
    ));
    0
}

/* -------------------------------------------------------------------------- */
/*                                    audit                                   */
/* -------------------------------------------------------------------------- */

fn run_audit(config: &CtxraConfig, io: &CliIo) -> (ClaudeInstall, LogAudit) {
    let (host, port) = (&config.proxy.host, config.proxy.port);
    let proxy_url = local_proxy_url(host, port).unwrap_or(format!("http://{host}:{port}"));
    (
        detect_claude(&io.env, &proxy_url),
        audit_claude_logs(config, &claude_config_dir(&io.env), (io.now)()),
    )
}

fn format_caps(caps: &Caps) -> String {
    format!(
        "day {} or {} tokens · month {} or {} tokens",
        fmt_usd(caps.daily_usd),
        fmt_tokens(caps.daily_tokens),
        fmt_usd(caps.monthly_usd),
        fmt_tokens(caps.monthly_tokens)
    )
}

/// Empty when the last 30 days fit the caps.
fn cap_warning(config: &CtxraConfig, logs: &LogAudit, paint: Paint) -> Vec<String> {
    let caps = Caps::of(config);
    let Some(suggested) = suggest_caps(&caps, logs) else {
        return Vec::new();
    };
    let title = "Warning: the proxy stops requests above a cap";
    let mut lines = vec![
        paint.tone(Tone::Warn, title),
        format!("{}{}", paint.label("Your caps", 17), format_caps(&caps)),
    ];
    if logs.days_over_cap > 0 {
        lines.push(format!(
            "  You were above the daily cap on {} of {} days.",
            logs.days_over_cap, logs.active_days
        ));
    }
    let tokens = logs.capped_tokens as f64;
    if logs.cost_usd > caps.monthly_usd || tokens > caps.monthly_tokens {
        lines.push(format!(
            "  Your last {AUDIT_DAYS} days ({}, {} tokens) are above the monthly cap.",
            fmt_usd(logs.cost_usd),
            fmt_tokens(tokens)
        ));
    }
    lines.extend([
        format!(
            "{}{}",
            paint.label("Suggested caps", 17),
            format_caps(&suggested)
        ),
        format!(
            "  To use them: {}",
            paint.command("ctxra audit --apply-caps")
        ),
        String::new(),
    ]);
    lines
}

/// Whole numbers without a decimal point, as the config file has them.
fn cap_number(cap: f64) -> Value {
    if cap.fract() == 0.0 && cap < 9e15 {
        json!(cap as u64)
    } else {
        json!(cap)
    }
}

/// Raises the caps in the config file and leaves everything else in it alone.
fn apply_caps(loaded: &LoadedConfig, logs: &LogAudit, io: &CliIo) -> i32 {
    let caps = Caps::of(&loaded.config);
    let path = &loaded.config_path;
    let Some(suggested) = suggest_caps(&caps, logs) else {
        io.out(&format!(
            "Your last {AUDIT_DAYS} days fit your caps. Nothing was changed.\n"
        ));
        return 0;
    };
    if !loaded.file_exists {
        io.err(&format!(
            "There is no config file at {}. Run \"ctxra init\" first.\n",
            path.display()
        ));
        return 1;
    }
    let write = || -> Result<(), String> {
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let mut file: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        for ((key, cap), (_, before)) in suggested.entries().into_iter().zip(caps.entries()) {
            if cap != before {
                file["budgets"][key] = cap_number(cap);
            }
        }
        let text = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
        std::fs::write(path, format!("{text}\n")).map_err(|e| e.to_string())
    };
    if let Err(error) = write() {
        io.err(&format!("Could not write {}: {error}\n", path.display()));
        return 1;
    }
    io.out(&format!(
        "Changed the caps in {}\n  before  {}\n  now     {}\nRestart the proxy if it is running.\n",
        display_path(&io.cwd, path),
        format_caps(&caps),
        format_caps(&suggested)
    ));
    0
}

fn format_audit(
    config: &CtxraConfig,
    claude: &ClaudeInstall,
    logs: &LogAudit,
    paint: Paint,
) -> String {
    let count = |n: usize| group_thousands(n as i64);
    let name = if claude.found {
        let version = claude.version.as_deref().unwrap_or("(unknown version)");
        format!("Claude Code {version}")
    } else {
        "Claude Code was not found on PATH".to_string()
    };
    let base_url = match claude.base_url {
        BaseUrlState::Default => "not connected to Ctxra yet",
        BaseUrlState::Proxy => "connected to Ctxra",
        BaseUrlState::Other => "ANTHROPIC_BASE_URL already points to another address",
        BaseUrlState::Unreadable => "settings.json could not be read",
    };
    let mut lines = vec![
        format!("{} · {}", paint.bold(&name), paint.dim(base_url)),
        String::new(),
    ];
    if logs.responses == 0 {
        lines.push(format!("No Claude Code sessions from the last {AUDIT_DAYS} days on this computer, so there is nothing to sum up yet."));
    } else {
        let share = if logs.cost_usd > 0.0 {
            logs.idle_extra_usd / logs.cost_usd
        } else {
            0.0
        };
        let row = |label: &str, ratio: f64, tone: Tone, rest: &str| {
            format!(
                "{}{} {:>6}{}",
                paint.label(label, 15),
                paint.bar(ratio, tone),
                fmt_pct(ratio),
                paint.dim(rest)
            )
        };
        let idle = format!(
            " of the cost · {} extra · {} times",
            fmt_usd(logs.idle_extra_usd),
            count(logs.idle_rewrites)
        );
        lines.extend([
            format!(
                "Your last {AUDIT_DAYS} days {}",
                paint.dim(&format!(
                    "({} session logs, read on this computer only)",
                    count(logs.log_files)
                ))
            ),
            String::new(),
            format!(
                "{}{} {}",
                paint.label("Cost", 15),
                paint.bold(&fmt_usd(logs.cost_usd)),
                paint.dim("at API list prices")
            ),
            format!(
                "{}{} {}",
                paint.label("Sessions", 15),
                count(logs.sessions),
                paint.dim(&format!("· {} responses", count(logs.responses)))
            ),
            row("Cache hits", logs.cache_hit_ratio, Tone::Good, " of the prompt"),
            row("Idle rebuilds", share, Tone::Warn, &idle),
            String::new(),
            paint.dim("Idle rebuilds: a session came back after 60+ minutes and its cache was written again."),
            paint.dim("An estimate from API list prices, not your bill. A Pro or Max plan is billed differently."),
        ]);
    }
    let next = if claude.found && claude.base_url == BaseUrlState::Default {
        "ctxra connect claude"
    } else {
        "ctxra proxy"
    };
    lines.push(String::new());
    lines.extend(cap_warning(config, logs, paint));
    lines.extend([format!("Next: {}", paint.command(next)), String::new()]);
    lines.join("\n")
}

/// Four anonymous lines to paste on X, Hacker News or Slack. Only totals go in: no path, session
/// id, project name or prompt can reach this string.
fn format_audit_share(logs: &LogAudit) -> String {
    if logs.responses == 0 {
        return format!(
            "No Claude Code sessions from the last {AUDIT_DAYS} days on this computer, so there is nothing to share yet.\n"
        );
    }
    let count = |n: usize| group_thousands(n as i64);
    let share = if logs.cost_usd > 0.0 {
        logs.idle_extra_usd / logs.cost_usd
    } else {
        0.0
    };
    format!(
        "Claude Code, last {AUDIT_DAYS} days · {} sessions · {} at API list prices · {} prompt-cache hit rate\n\
         Cache rebuilt after 60+ idle minutes: {} times · {} extra · {} of the cost\n\
         Measured with ctxra audit. Totals only; logs stay on this computer.\n\
         github.com/ctxra/ctxra\n",
        count(logs.sessions),
        fmt_usd(logs.cost_usd),
        fmt_pct(logs.cache_hit_ratio),
        count(logs.idle_rewrites),
        fmt_usd(logs.idle_extra_usd),
        fmt_pct(share)
    )
}

fn cmd_audit(args: &[String], io: &CliIo) -> i32 {
    let usage = format!(
        "Usage: ctxra audit [options]

Sums up the Claude Code sessions of the last {AUDIT_DAYS} days from the logs on this computer.
Calls no API and prints totals only: no prompts, paths, or session ids.

Options:
  --json              Print the totals as JSON
  --share             Print four anonymous lines to paste on X, Hacker News or Slack
  --apply-caps        Raise the caps that these days were above to the suggested ones
  --config <path>     Config file with your prices and caps (default .ctxra/config.json)
  -h, --help          Show this help\n"
    );
    let Some(cmd) = parse_cli::<AuditCmd>(args, &usage, io) else {
        return 1;
    };
    if cmd.help {
        io.out(&usage);
        return 0;
    }
    for (name, on) in [("json", cmd.json), ("apply-caps", cmd.apply_caps)] {
        if cmd.share && on {
            io.err(&format!("--share cannot be used with --{name}\n"));
            return 1;
        }
    }
    let Some(loaded) = load_config_or_report(io, cmd.config.as_deref(), None) else {
        return 1;
    };
    let (claude, logs) = run_audit(&loaded.config, io);
    if cmd.apply_caps {
        return apply_caps(&loaded, &logs, io);
    }
    if cmd.share {
        io.out(&format_audit_share(&logs));
        return 0;
    }
    if !cmd.json {
        io.out(&format_audit(&loaded.config, &claude, &logs, io.paint));
        return 0;
    }
    let mut report = json!({ "claude": claude, "days": AUDIT_DAYS });
    if let (Some(report), Ok(Value::Object(totals))) =
        (report.as_object_mut(), serde_json::to_value(&logs))
    {
        report.extend(totals);
        let suggested = suggest_caps(&Caps::of(&loaded.config), &logs).map(|caps| {
            let caps = caps
                .entries()
                .map(|(key, cap)| (key.to_string(), cap_number(cap)));
            Value::Object(caps.into_iter().collect())
        });
        report.insert("suggestedCaps".to_string(), json!(suggested));
    }
    io.out(&format!(
        "{}\n",
        serde_json::to_string_pretty(&report).unwrap_or_default()
    ));
    0
}

/* -------------------------------------------------------------------------- */
/*                            connect / disconnect                            */
/* -------------------------------------------------------------------------- */

const CONNECT_USAGE: &str = "Usage: ctxra connect claude [options]

Adds the proxy address and one hook to the Claude Code user settings, after a backup. The hook stops a
prompt with a message when the proxy is off; without it Claude Code would hang.
Undo with: ctxra disconnect claude

Options:
  --config <path>     Config file with the proxy port (default .ctxra/config.json)
  -h, --help          Show this help
";

fn cmd_connect(args: &[String], io: &CliIo) -> i32 {
    let Some(cmd) = parse_cli::<ConnectCmd>(args, CONNECT_USAGE, io) else {
        return 1;
    };
    if cmd.help {
        io.out(CONNECT_USAGE);
        return 0;
    }
    if cmd.targets != ["claude"] {
        io.err(CONNECT_USAGE);
        return 1;
    }
    let Some(loaded) = load_config_or_report(io, cmd.config.as_deref(), None) else {
        return 1;
    };
    let config = &loaded.config;
    let Some(url) = local_proxy_url(&config.proxy.host, config.proxy.port) else {
        io.err("Nothing was changed. proxy.host is not an address of this computer (127.0.0.1 or localhost).\n");
        return 1;
    };
    // Open sessions switch to the new address at once, so it has to work already.
    if !(io.proxy_answers)(&url) {
        io.err(&format!("Nothing was changed. The Ctxra proxy does not answer at {url}. Start it first, in another terminal: ctxra proxy\n"));
        return 1;
    }
    let config_dir = claude_config_dir(&io.env);
    let now = (io.now)();
    let mut lines = cap_warning(
        config,
        &audit_claude_logs(config, &config_dir, now),
        io.paint,
    );
    let connected = match connect_claude(&config_dir, &url, &io.env, now) {
        Ok(connected) => connected,
        Err(reason) => {
            io.err(&format!("Nothing was changed. {reason}\n"));
            return 1;
        }
    };
    if !connected.changed {
        io.out(&format!(
            "Claude Code is already connected to {url}. Nothing was changed.\n"
        ));
        return 0;
    }
    let backup = match &connected.backup {
        Some(backup) => backup.display().to_string(),
        None => "none, there was no settings file".to_string(),
    };
    lines.extend([
        format!("Connected Claude Code to {url}"),
        String::new(),
        format!("Changed {}", connected.file.display()),
        format!("  + env.ANTHROPIC_BASE_URL = {url}"),
        "  + a UserPromptSubmit hook that stops with a message when the proxy is off".to_string(),
        format!("Backup: {backup}"),
        String::new(),
        "Claude Code turns Remote Control off while it uses another address.".to_string(),
        String::new(),
        "Keep the proxy running: Claude Code sessions that are open now use it too.".to_string(),
        "Undo, before you stop the proxy: ctxra disconnect claude".to_string(),
        String::new(),
    ]);
    io.out(&lines.join("\n"));
    0
}

const DISCONNECT_USAGE: &str = "Usage: ctxra disconnect claude

Puts the Claude Code user settings back as they were before \"ctxra connect claude\". If you changed them
since, only the proxy address and the hook are removed.

Options:
  -h, --help          Show this help
";

fn cmd_disconnect(args: &[String], io: &CliIo) -> i32 {
    let Some(cmd) = parse_cli::<DisconnectCmd>(args, DISCONNECT_USAGE, io) else {
        return 1;
    };
    if cmd.help {
        io.out(DISCONNECT_USAGE);
        return 0;
    }
    if cmd.targets != ["claude"] {
        io.err(DISCONNECT_USAGE);
        return 1;
    }
    let config_dir = claude_config_dir(&io.env);
    let released = match release_sessions(&config_dir) {
        Ok(released) => released,
        Err(reason) => {
            io.err(&format!("Nothing was changed. {reason}\n"));
            return 1;
        }
    };
    if released {
        io.out(
            "Sending open Claude Code sessions back to Anthropic. This takes about ten seconds.\n",
        );
        std::thread::sleep(io.settle);
    }
    let done = match disconnect_claude(&config_dir) {
        Ok(done) => done,
        Err(reason) => {
            io.err(&format!(
                "Not finished. {reason} Then run this again: ctxra disconnect claude\n"
            ));
            return 1;
        }
    };
    if released {
        std::thread::sleep(io.settle); // open sessions run the hook until they read the file again
    }
    let file = done.file.display();
    io.out(&match done.result {
        Undo::NotConnected => {
            "Claude Code is not connected to Ctxra. Nothing was changed.\n".to_string()
        }
        Undo::Restored => format!("Disconnected. {file} is back to what it was.\n"),
        Undo::Removed => format!("Disconnected. {file} changed after connecting, so only the proxy address and the hook were removed.\n"),
    });
    if let Some(backup) = done.backup {
        io.out(&format!(
            "The copy from before connecting is still there: {}\n",
            backup.display()
        ));
    }
    if done.result != Undo::NotConnected {
        io.out("Open Claude Code sessions no longer need the proxy. Restart one if it still shows a connection error.\n");
    }
    0
}

/* -------------------------------------------------------------------------- */
/*                                    proxy                                   */
/* -------------------------------------------------------------------------- */

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn cmd_proxy(args: &[String], io: &CliIo) -> i32 {
    let usage = proxy_usage();
    let Some(cmd) = parse_cli::<ProxyCmd>(args, &usage, io) else {
        return 1;
    };
    if cmd.help {
        io.out(&usage);
        return 0;
    }

    let mut errors: Vec<String> = Vec::new();
    let port = num_opt(&cmd.port, "port", &mut errors);
    let daily_usd = num_opt(&cmd.daily_usd, "daily-usd", &mut errors);
    let monthly_usd = num_opt(&cmd.monthly_usd, "monthly-usd", &mut errors);
    let daily_tokens = num_opt(&cmd.daily_tokens, "daily-tokens", &mut errors);
    let monthly_tokens = num_opt(&cmd.monthly_tokens, "monthly-tokens", &mut errors);
    let warn_ratio = num_opt(&cmd.warn_ratio, "warn-ratio", &mut errors);
    if !errors.is_empty() {
        io.err(&format!("{}\n\n{}", errors.join("\n"), usage));
        return 1;
    }

    let mut proxy_patch = Map::new();
    if let Some(v) = port {
        proxy_patch.insert("port".to_string(), json!(v));
    }
    if let Some(v) = &cmd.host {
        proxy_patch.insert("host".to_string(), json!(v));
    }
    if let Some(v) = &cmd.upstream {
        proxy_patch.insert("upstreamUrl".to_string(), json!(v));
    }
    let mut budgets_patch = Map::new();
    if let Some(v) = daily_usd {
        budgets_patch.insert("dailyUsd".to_string(), json!(v));
    }
    if let Some(v) = monthly_usd {
        budgets_patch.insert("monthlyUsd".to_string(), json!(v));
    }
    if let Some(v) = daily_tokens {
        budgets_patch.insert("dailyTokens".to_string(), json!(v));
    }
    if let Some(v) = monthly_tokens {
        budgets_patch.insert("monthlyTokens".to_string(), json!(v));
    }
    if let Some(v) = warn_ratio {
        budgets_patch.insert("warnRatio".to_string(), json!(v));
    }
    let mut overrides = Map::new();
    overrides.insert("proxy".to_string(), Value::Object(proxy_patch));
    overrides.insert("budgets".to_string(), Value::Object(budgets_patch));
    if cmd.auto_handoff {
        let guard = json!({"enabled": true, "autoHandoff": true});
        overrides.insert("idleGuard".to_string(), guard);
    }
    let overrides_value = Value::Object(overrides);

    let Some(loaded) = load_config_or_report(io, cmd.config.as_deref(), Some(&overrides_value))
    else {
        return 1;
    };
    let config = loaded.config;
    if !loaded.unknown_settings.is_empty() {
        io.err(&format!(
            "Warning: {} has names Ctxra does not know, so they do nothing: {}\n",
            display_path(&io.cwd, &loaded.config_path),
            loaded.unknown_settings.join(", ")
        ));
    }

    let logger: Option<ProxyLogger> = if cmd.quiet {
        None
    } else {
        let errw = io.stderr.clone();
        Some(Arc::new(move |event: ProxyLogEvent| {
            errw(&format!("{}\n", format_log_event(&event)));
        }))
    };

    let running = start_proxy_server(ProxyOptions {
        config: config.clone(),
        engine: None,
        data_dir: cmd.data_dir.as_ref().map(PathBuf::from),
        cwd: Some(io.cwd.clone()),
        logger,
        now: Some(io.now.clone()),
        host: None,
        port: None,
        claude_dir: Some(claude_config_dir(&io.env)),
    })
    .await;

    let running = match running {
        Ok(r) => r,
        Err(message) => {
            if message.contains("EADDRINUSE") {
                io.err(&format!(
                    "Port {} is already in use. Pick another with --port <n>.\n",
                    config.proxy.port
                ));
            } else {
                io.err(&format!("Could not start the proxy: {}\n", message));
            }
            return 1;
        }
    };

    let budgets = &config.budgets;
    let loop_guard = &config.loop_guard;
    let upstream_display = config.proxy.upstream_url.trim_end_matches('/');
    let loop_line = if loop_guard.enabled {
        format!(
            "  loop guard  {} repeats → warn · {} → block (window {}m)",
            loop_guard.repeat_threshold,
            loop_guard.block_threshold,
            (loop_guard.ttl_ms / 60_000.0).round() as i64
        )
    } else {
        "  loop guard  disabled".to_string()
    };
    let idle_guard = &config.idle_guard;
    let idle_line = if idle_guard.enabled {
        format!(
            "  idle guard  prompt cache expired and {}+ extra → {}",
            fmt_usd(idle_guard.min_extra_usd),
            if idle_guard.auto_handoff {
                "pause once with a handoff packet ready"
            } else if idle_guard.pause_on_expired {
                "pause once"
            } else {
                "warn"
            }
        )
    } else {
        "  idle guard  disabled".to_string()
    };
    let secret_line = match config.secret_guard.mode {
        SecretGuardMode::Off => "  secrets     not checked".to_string(),
        mode => format!(
            "  secrets     {} when a request contains a credential",
            mode.as_str()
        ),
    };
    io.out(
        &[
            format!("ctxra proxy v{CTXRA_VERSION}"),
            format!("  listening   {}", running.url),
            format!("  upstream    {}", upstream_display),
            format!("  ledger      {}", running.engine.ledger_path.display()),
            format!(
                "  budgets     day {} / {} tok · month {} / {} tok · warn at {}%",
                fmt_usd(budgets.daily_usd),
                fmt_tokens(budgets.daily_tokens),
                fmt_usd(budgets.monthly_usd),
                fmt_tokens(budgets.monthly_tokens),
                (budgets.warn_ratio * 100.0).round() as i64
            ),
            loop_line,
            idle_line,
            secret_line,
            String::new(),
            "Point your agent at the proxy:".to_string(),
            format!("  export ANTHROPIC_BASE_URL={}", running.url),
            format!(
                "  export OPENAI_BASE_URL={}/v1   # when started with --upstream https://api.openai.com",
                running.url
            ),
            String::new(),
            "Press Ctrl+C to stop.".to_string(),
            String::new(),
        ]
        .join("\n"),
    );

    wait_for_shutdown().await;
    io.out("\nstopping…\n");
    running.close().await;
    0
}

/* -------------------------------------------------------------------------- */
/*                                   metrics                                  */
/* -------------------------------------------------------------------------- */

const MAX_SESSIONS_SHOWN: usize = 5;

/// A used share of a cap, in the color of the verdict it leads to.
fn cap_tone(ratio: f64, warn_ratio: f64) -> Tone {
    if ratio > 1.0 {
        Tone::Bad
    } else if ratio >= warn_ratio {
        Tone::Warn
    } else {
        Tone::Good
    }
}

pub fn format_metrics_report(
    snap: &FinOpsSnapshot,
    source: &str,
    endpoint: &str,
    paint: Paint,
) -> String {
    const LABEL: usize = 14;
    let mut lines: Vec<String> = Vec::new();
    let usage = &snap.budget.usage;
    let caps = &snap.budget.caps;
    let ratios = &snap.budget.ratios;
    let row = |label: &str, value: String| format!("{}{}", paint.label(label, LABEL), value);

    let from = if source == "proxy" {
        format!("live proxy {endpoint}")
    } else {
        format!("local ledger (proxy not reachable at {endpoint})")
    };
    lines.extend([
        format!("{} · {}", paint.bold("Ctxra metrics"), paint.dim(&from)),
        String::new(),
    ]);
    lines.push(row("Spend (est.)", paint.bold(&fmt_usd(snap.cost_usd))));
    let requests = &snap.request_stats;
    lines.push(row(
        "Requests",
        format!(
            "{} total · {} completed · {} blocked · {} warned · {} errors",
            requests.total, requests.completed, requests.blocked, requests.warned, requests.errors
        ),
    ));
    lines.push(row(
        "Tokens",
        format!(
            "{} {}",
            fmt_tokens(snap.tokens.total),
            paint.dim(&format!(
                "(input {} · output {} · cache read {} · cache write {})",
                fmt_tokens(snap.tokens.input),
                fmt_tokens(snap.tokens.output),
                fmt_tokens(snap.tokens.cache_read),
                fmt_tokens(snap.tokens.cache_creation)
            ))
        ),
    ));
    lines.push(String::new());

    let (tone, status) = match snap.budget.action {
        crate::finops::Action::Allow => (Tone::Good, "allow"),
        crate::finops::Action::Warn => (Tone::Warn, "warn — approaching a cap"),
        crate::finops::Action::Block => (Tone::Bad, "block — cap reached"),
    };
    lines.push(row("Budget", paint.tone(tone, status)));
    let mut cap = |label: &str, ratio: f64, used: String, limit: String| {
        lines.push(format!(
            "    {}{} {:>6}  {} {}",
            paint.dim(&format!("{label:<12}")),
            paint.bar(ratio, cap_tone(ratio, caps.warn_ratio)),
            fmt_pct(ratio),
            used,
            paint.dim(&format!("/ {limit}"))
        ));
    };
    let tokens = |n: f64| format!("{} tok", fmt_tokens(n));
    cap(
        &usage.day_key,
        ratios.daily_usd,
        fmt_usd(usage.day_cost_usd),
        fmt_usd(caps.daily_usd),
    );
    cap(
        "",
        ratios.daily_tokens,
        fmt_tokens(usage.day_tokens),
        tokens(caps.daily_tokens),
    );
    cap(
        &usage.month_key,
        ratios.monthly_usd,
        fmt_usd(usage.month_cost_usd),
        fmt_usd(caps.monthly_usd),
    );
    cap(
        "",
        ratios.monthly_tokens,
        fmt_tokens(usage.month_tokens),
        tokens(caps.monthly_tokens),
    );
    for reason in &snap.budget.reasons {
        let tone = match reason.action {
            crate::finops::Action::Block => Tone::Bad,
            _ => Tone::Warn,
        };
        let text = format!("· {}: {}", reason.action.as_str(), reason.message);
        lines.push(format!("    {}", paint.tone(tone, &text)));
    }
    lines.push(String::new());

    if let Some(hit) = snap.cache.hit_ratio {
        lines.push(row(
            "Cache hits",
            format!(
                "{} {:>6}  {}",
                paint.bar(hit, Tone::Good),
                fmt_pct(hit),
                paint.dim(&format!(
                    "read {} · write {}",
                    fmt_tokens(snap.cache.read_tokens),
                    fmt_tokens(snap.cache.creation_tokens)
                ))
            ),
        ));
    }
    lines.push(row(
        "Cache (est.)",
        format!(
            "{} from repeated prefixes",
            fmt_pct(snap.cache.estimated_hit_ratio)
        ),
    ));
    lines.push(row(
        "Duplication",
        format!(
            "{} prefix tokens resent in {} request(s) ({} of {} prefix tokens)",
            fmt_tokens(snap.duplicate_context.duplicate_tokens),
            snap.duplicate_context.repeated_requests,
            fmt_pct(snap.duplicate_context.duplicate_ratio),
            fmt_tokens(snap.duplicate_context.prefix_tokens)
        ),
    ));
    lines.push(row(
        "Loop guard",
        format!(
            "{} detected · {} warned · {} blocked",
            snap.loops.detected, snap.loops.warned, snap.loops.blocked
        ),
    ));
    if let Some(idle) = &snap.idle {
        lines.push(row(
            "Idle cache",
            format!(
                "{} continued after expiry (about {} extra) · {} paused",
                idle.warned,
                fmt_usd(idle.extra_usd),
                idle.paused
            ),
        ));
        for s in idle.sessions.iter().take(MAX_SESSIONS_SHOWN) {
            let (state, later) = if s.expires_in_minutes > 0 {
                let state = format!("cache expires in {} min", s.expires_in_minutes);
                (state, "later ")
            } else {
                ("cache expired".to_string(), "")
            };
            lines.push(format!(
                "    {} {} · continuing {}costs about {} extra",
                pad_end(&s.session_id, 36),
                paint.tone(Tone::Warn, &state),
                later,
                fmt_usd(s.extra_usd)
            ));
        }
        if !idle.sessions.is_empty() {
            lines.push(format!(
                "    → start a new session from a handoff packet instead, in the project folder: {}",
                paint.command(&new_session_command("<id>", None))
            ));
        }
    }
    lines.push(String::new());

    let used = |requests: u64, tokens: f64, cost: f64| {
        format!(
            "{:>5} req  {:>8} tok  {:>10}",
            requests,
            fmt_tokens(tokens),
            fmt_usd(cost)
        )
    };
    let mut models: Vec<(&String, &crate::finops::ModelUsage)> = snap.by_model.iter().collect();
    models.sort_by(|a, b| {
        b.1.cost_usd
            .partial_cmp(&a.1.cost_usd)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if !models.is_empty() {
        lines.push(format!("  {}", paint.bold("By model")));
        for (model, usage) in models {
            lines.push(format!(
                "    {} {}",
                pad_end(model, 36),
                used(usage.requests, usage.tokens, usage.cost_usd)
            ));
        }
        lines.push(String::new());
    }
    let mut sessions: Vec<(&String, &crate::finops::SessionUsage)> =
        snap.by_session.iter().collect();
    sessions.sort_by(|a, b| b.1.last_at.cmp(&a.1.last_at));
    if !sessions.is_empty() {
        lines.push(format!(
            "  {} {}",
            paint.bold("By session"),
            paint.dim("(latest first)")
        ));
        for (id, session) in sessions.iter().take(MAX_SESSIONS_SHOWN) {
            let total = &session.total;
            lines.push(format!(
                "    {} {}",
                pad_end(id, 36),
                used(total.requests, total.tokens, total.cost_usd)
            ));
            let subagents = session.agents.iter().filter(|(id, _)| *id != MAIN_AGENT);
            let costs: Vec<f64> = subagents.map(|(_, usage)| usage.cost_usd).collect();
            if !costs.is_empty() {
                let text = format!(
                    "of which {} subagent(s): {}",
                    costs.len(),
                    fmt_usd(costs.iter().sum())
                );
                lines.push(format!("      {}", paint.dim(&text)));
            }
        }
        if sessions.len() > MAX_SESSIONS_SHOWN {
            let text = format!("… {} more with --json", sessions.len() - MAX_SESSIONS_SHOWN);
            lines.push(format!("    {}", paint.dim(&text)));
        }
        lines.push(String::new());
    }
    lines.push(row("Pricing", paint.dim(&snap.pricing.note)));
    format!("{}\n", lines.join("\n"))
}

async fn fetch_text(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    accept: &str,
) -> Option<(u16, String)> {
    let response = client
        .get(url)
        .header("accept", accept)
        .timeout(timeout)
        .send()
        .await
        .ok()?;
    let status = response.status().as_u16();
    let text = response.text().await.ok()?;
    Some((status, text))
}

async fn cmd_metrics(args: &[String], io: &CliIo) -> i32 {
    let usage = metrics_usage();
    let Some(cmd) = parse_cli::<MetricsCmd>(args, &usage, io) else {
        return 1;
    };
    if cmd.help {
        io.out(&usage);
        return 0;
    }

    let Some(loaded) = load_config_or_report(io, cmd.config.as_deref(), None) else {
        return 1;
    };
    let config = loaded.config;

    let mut errors: Vec<String> = Vec::new();
    let timeout_ms = num_opt(&cmd.timeout, "timeout", &mut errors).unwrap_or(1500.0);
    if !errors.is_empty() {
        io.err(&format!("{}\n\n{}", errors.join("\n"), usage));
        return 1;
    }
    let timeout = Duration::from_millis(timeout_ms.max(0.0) as u64);

    let host = if config.proxy.host == "0.0.0.0" || config.proxy.host == "::" {
        "127.0.0.1".to_string()
    } else {
        config.proxy.host.clone()
    };
    let endpoint = cmd
        .url
        .clone()
        .unwrap_or_else(|| format!("http://{}:{}", host, config.proxy.port))
        .trim_end_matches('/')
        .to_string();
    let want_json = cmd.json;
    let want_prom = cmd.prometheus;
    let client = reqwest::Client::builder().build().unwrap_or_default();

    let mut snapshot: Option<FinOpsSnapshot> = None;
    let mut source = "ledger";

    if !want_prom {
        if let Some((status, text)) = fetch_text(
            &client,
            &format!("{}/metrics", endpoint),
            timeout,
            "application/json",
        )
        .await
        {
            if (200..300).contains(&status) {
                if let Ok(parsed) = serde_json::from_str::<FinOpsSnapshot>(&text) {
                    snapshot = Some(parsed);
                    source = "proxy";
                }
            }
        }
    }

    let snapshot = match snapshot {
        Some(s) => s,
        None => {
            let engine = FinOpsEngine::with_options(FinOpsEngineOptions {
                config: config.clone(),
                cwd: Some(io.cwd.clone()),
                data_dir: cmd.data_dir.as_ref().map(PathBuf::from),
                ledger_file: None,
                now: Some(io.now.clone()),
                persist: Some(false),
                on_error: None,
            });
            source = "ledger";
            engine.snapshot()
        }
    };

    if want_prom {
        if source == "proxy" || cmd.data_dir.is_none() {
            if let Some((status, text)) = fetch_text(
                &client,
                &format!("{}/metrics?format=prometheus", endpoint),
                timeout,
                "text/plain",
            )
            .await
            {
                if (200..300).contains(&status) {
                    if text.ends_with('\n') {
                        io.out(&text);
                    } else {
                        io.out(&format!("{}\n", text));
                    }
                    return 0;
                }
            }
        }
        io.out(&render_prometheus(&snapshot));
        return 0;
    }

    if want_json {
        let mut map = Map::new();
        map.insert("source".to_string(), json!(source));
        if let Ok(Value::Object(snap_obj)) = serde_json::to_value(&snapshot) {
            for (k, v) in snap_obj {
                map.insert(k, v);
            }
        }
        io.out(&format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_else(|_| "{}".to_string())
        ));
        return 0;
    }

    io.out(&format_metrics_report(
        &snapshot, source, &endpoint, io.paint,
    ));
    0
}

/* -------------------------------------------------------------------------- */
/*                                   handoff                                  */
/* -------------------------------------------------------------------------- */

async fn cmd_handoff(args: &[String], io: &CliIo) -> i32 {
    let sub = args.first().map(String::as_str);
    match sub {
        None | Some("help") | Some("--help") | Some("-h") => {
            io.out(&handoff_help());
            0
        }
        Some("create") => cmd_handoff_create(&args[1..], io, false),
        Some("auto") => cmd_handoff_create(&args[1..], io, true),
        Some("show") => cmd_handoff_show(&args[1..], io),
        Some("list") => cmd_handoff_list(&args[1..], io),
        Some("validate") => cmd_handoff_validate(&args[1..], io),
        Some(other) => {
            io.err(&format!(
                "Unknown handoff subcommand: {}\n\n{}",
                other,
                handoff_help()
            ));
            1
        }
    }
}

fn open_handoff_store(
    io: &CliIo,
    config_flag: Option<&str>,
    data_dir_flag: Option<&str>,
) -> Option<HandoffStore> {
    let loaded = load_config_or_report(io, config_flag, None)?;
    let data_dir = match data_dir_flag {
        Some(dir) => resolve_path(&io.cwd, dir),
        None => resolve_path(&io.cwd, &loaded.config.data_dir),
    };
    Some(HandoffStore::new(data_dir.join("handoffs.jsonl")))
}

fn draft_from_session(io: &CliIo, session: &str) -> Result<(PathBuf, Map<String, Value>), String> {
    let config_dir = claude_config_dir(&io.env);
    let unreadable = |error: std::io::Error| format!("Cannot read the session log: {error}\n");
    let path = find_claude_log(session, &config_dir, &io.cwd)
        .map_err(unreadable)?
        .ok_or_else(|| {
            format!(
                "No Claude Code session log for \"{session}\" (looked in {}).\n",
                config_dir.display()
            )
        })?;
    let log = std::fs::read(&path).map_err(unreadable)?;
    let draft = read_claude_log(&String::from_utf8_lossy(&log))
        .ok_or_else(|| format!("{} has no user request to hand off.\n", path.display()))?;
    Ok((path, draft))
}

/// `handoff create`, or `handoff auto` when the input is a session log.
fn cmd_handoff_create(args: &[String], io: &CliIo, auto: bool) -> i32 {
    let usage = handoff_create_usage(auto);
    let parsed = if auto {
        parse_cli::<HandoffAutoCmd>(args, &usage, io).map(|cmd| {
            let session = cmd.session.unwrap_or_else(|| "latest".to_string());
            (None, Some(session), cmd.packet)
        })
    } else {
        parse_cli::<HandoffCreateCmd>(args, &usage, io).map(|cmd| (cmd.file, None, cmd.packet))
    };
    let Some((file, session, cmd)) = parsed else {
        return 1;
    };
    if cmd.help {
        io.out(&usage);
        return 0;
    }

    let mut errors: Vec<String> = Vec::new();
    let limit_flag = num_opt(&cmd.limit, "limit", &mut errors);
    if let Some(limit) = limit_flag {
        if !limit.is_finite() || limit <= 0.0 {
            errors.push("--limit must be a positive number".to_string());
        }
    }
    let format = cmd.format.clone().unwrap_or_else(|| "md".to_string());
    if format != "md" && format != "json" {
        errors.push("--format must be \"md\" or \"json\"".to_string());
    }
    if !errors.is_empty() {
        io.err(&format!("{}\n\n{}", errors.join("\n"), usage));
        return 1;
    }

    if file.is_none() && cmd.goal.is_none() && session.is_none() {
        io.err(&format!(
            "Provide --file <handoff.json> or --goal <text>.\n\n{}",
            usage
        ));
        return 1;
    }

    let mut input_record: Map<String, Value> = Map::new();
    if let Some(file_flag) = &file {
        let file_path = resolve_path(&io.cwd, file_flag);
        let raw = match std::fs::read_to_string(&file_path) {
            Ok(r) => r,
            Err(error) => {
                io.err(&format!("Cannot read {}: {}\n", file_flag, error));
                return 1;
            }
        };
        let parsed: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(error) => {
                io.err(&format!("Invalid JSON in {}: {}\n", file_flag, error));
                return 1;
            }
        };
        match parsed {
            Value::Object(map) => input_record = map,
            _ => {
                io.err(&format!("{} must contain a JSON object\n", file_flag));
                return 1;
            }
        }
    }

    let mut log_path: Option<PathBuf> = None;
    if let Some(session) = &session {
        match draft_from_session(io, session) {
            Ok((path, draft)) => {
                log_path = Some(path);
                input_record = draft;
            }
            Err(message) => {
                io.err(&message);
                return 1;
            }
        }
    }

    if let Some(goal) = &cmd.goal {
        input_record.insert("goal".to_string(), json!(goal));
    }
    if let Some(from) = &cmd.from {
        input_record.insert("from".to_string(), json!(from));
    }
    if let Some(to) = &cmd.to {
        input_record.insert("to".to_string(), json!(to));
    }
    if let Some(project) = &cmd.project {
        input_record.insert("project".to_string(), json!(project));
    }
    if let Some(limit) = limit_flag {
        input_record.insert("tokenBudget".to_string(), json!(limit));
    }

    let goal_ok =
        matches!(input_record.get("goal"), Some(Value::String(s)) if !s.trim().is_empty());
    if !goal_ok {
        io.err("A non-empty \"goal\" is required (--goal or \"goal\" in the input file).\n");
        return 1;
    }

    let mut findings_summary = String::new();
    let mut input_value = Value::Object(input_record);
    if !cmd.no_redact {
        let mut guard = create_secret_guard();
        let (redacted, findings) = redact_deep(&input_value, &mut guard);
        input_value = redacted;
        guard.clear();
        if !findings.is_empty() {
            let mut ids: Vec<String> = Vec::new();
            for finding in &findings {
                if !ids.contains(&finding.pattern_id) {
                    ids.push(finding.pattern_id.clone());
                }
            }
            findings_summary = format!(
                "masked {} potential secret{} ({})\n",
                findings.len(),
                if findings.len() == 1 { "" } else { "s" },
                ids.join(", ")
            );
        }
    }

    if log_path.is_some() {
        input_value = fit_session_draft(&input_value);
    }

    let packet = match create_handoff_packet_with_options(
        &input_value,
        HandoffCreateOptions {
            now: Some((io.now)()),
            id: None,
        },
    ) {
        Ok(p) => p,
        Err(error) => {
            io.err(&format!("{}\n", error));
            return 1;
        }
    };

    let packet_value = serde_json::to_value(&packet).unwrap_or(Value::Null);
    let validation = validate_handoff_packet(&packet_value);
    let mut validation_errors = validation.errors.clone();
    let mut warnings: Vec<String> = validation.warnings.clone();
    if cmd.allow_over_budget {
        let mut kept: Vec<String> = Vec::new();
        for error in validation_errors {
            if error.starts_with("token_budget_exceeded") {
                warnings.push(format!(
                    "over budget (allowed by --allow-over-budget): {}",
                    error
                ));
            } else {
                kept.push(error);
            }
        }
        validation_errors = kept;
    }
    for warning in &validation.warnings {
        if !warnings.contains(warning) {
            warnings.push(warning.clone());
        }
    }
    if !validation_errors.is_empty() {
        io.err(&format!(
            "Invalid handoff packet:\n{}\n",
            validation_errors
                .iter()
                .map(|error| format!("  - {}", error))
                .collect::<Vec<_>>()
                .join("\n")
        ));
        return 1;
    }

    let Some(store) = open_handoff_store(io, cmd.config.as_deref(), cmd.data_dir.as_deref()) else {
        return 1;
    };
    if let Err(error) = store.save(&packet) {
        io.err(&format!("{}\n", error));
        return 1;
    }

    if let Some(path) = &log_path {
        io.err(&format!(
            "drafted from {} without calling a model\n",
            display_path(&io.cwd, path)
        ));
        io.err(
            "note: decisions are not in the log; add them yourself before you paste the packet\n",
        );
    }
    if !findings_summary.is_empty() {
        io.err(&findings_summary);
    }
    let mut unique_warnings: Vec<String> = Vec::new();
    for warning in warnings {
        if !unique_warnings.contains(&warning) {
            unique_warnings.push(warning);
        }
    }
    for warning in &unique_warnings {
        io.err(&format!("warning: {}\n", warning));
    }
    io.err(&format!(
        "saved {} · {}/{} tokens · {}\n",
        packet.id,
        packet.token_budget.used,
        packet.token_budget.limit,
        display_path(&io.cwd, &store.file_path)
    ));

    if format == "json" {
        io.out(&handoff_to_json(&packet));
    } else {
        io.out(&handoff_to_markdown(&packet));
    }
    0
}

fn read_handoff_from_file(io: &CliIo, file_flag: &str) -> Option<Value> {
    let file_path = resolve_path(&io.cwd, file_flag);
    let raw = match std::fs::read_to_string(&file_path) {
        Ok(r) => r,
        Err(error) => {
            io.err(&format!("Cannot read {}: {}\n", file_flag, error));
            return None;
        }
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(v) => Some(v),
        Err(error) => {
            io.err(&format!("Invalid JSON in {}: {}\n", file_flag, error));
            None
        }
    }
}

fn cmd_handoff_show(args: &[String], io: &CliIo) -> i32 {
    let usage = HANDOFF_SHOW_USAGE;
    let Some(cmd) = parse_cli::<HandoffShowCmd>(args, usage, io) else {
        return 1;
    };
    if cmd.help {
        io.out(usage);
        return 0;
    }
    let format = cmd.format.clone().unwrap_or_else(|| "md".to_string());
    if format != "md" && format != "json" {
        io.err(&format!("--format must be \"md\" or \"json\"\n{}", usage));
        return 1;
    }

    let Some(store) = open_handoff_store(io, cmd.config.as_deref(), cmd.data_dir.as_deref()) else {
        return 1;
    };
    let id = cmd.id.clone().unwrap_or_else(|| "latest".to_string());
    let packet = if id == "latest" {
        store.latest()
    } else {
        store.get(&id)
    };
    let packet = match packet {
        Some(p) => p,
        None => {
            if id == "latest" {
                io.err("No handoff packets yet. Create one with: ctxra handoff create --file handoff.json\n");
            } else {
                io.err(&format!(
                    "No handoff packet with id {} in {}\n",
                    id,
                    display_path(&io.cwd, &store.file_path)
                ));
            }
            return 1;
        }
    };

    let text = if format == "json" {
        handoff_to_json(&packet)
    } else {
        handoff_to_markdown(&packet)
    };
    if let Some(out_flag) = &cmd.out {
        let out_path = resolve_path(&io.cwd, out_flag);
        if let Some(parent) = out_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(error) = std::fs::write(&out_path, &text) {
            io.err(&format!(
                "Cannot write {}: {}\n",
                display_path(&io.cwd, &out_path),
                error
            ));
            return 1;
        }
        io.err(&format!(
            "wrote {} ({})\n",
            display_path(&io.cwd, &out_path),
            packet.id
        ));
    } else {
        io.out(&text);
    }
    0
}

fn cmd_handoff_list(args: &[String], io: &CliIo) -> i32 {
    let usage = HANDOFF_LIST_USAGE;
    let Some(cmd) = parse_cli::<HandoffListCmd>(args, usage, io) else {
        return 1;
    };
    if cmd.help {
        io.out(usage);
        return 0;
    }
    let mut errors: Vec<String> = Vec::new();
    let limit = num_opt(&cmd.limit, "limit", &mut errors).unwrap_or(20.0);
    if !errors.is_empty() {
        io.err(&format!("{}\n\n{}", errors.join("\n"), usage));
        return 1;
    }

    let Some(store) = open_handoff_store(io, cmd.config.as_deref(), cmd.data_dir.as_deref()) else {
        return 1;
    };
    let packets = store.list(limit as i64);
    if cmd.json {
        io.out(&format!(
            "{}\n",
            serde_json::to_string_pretty(&packets).unwrap_or_else(|_| "[]".to_string())
        ));
        return 0;
    }
    if packets.is_empty() {
        io.out(
            "No handoff packets yet. Create one with: ctxra handoff create --file handoff.json\n",
        );
        return 0;
    }

    let rows: Vec<String> = packets
        .iter()
        .map(|packet| {
            let route = match &packet.to {
                Some(to) => format!("{}→{}", packet.from, to),
                None => packet.from.clone(),
            };
            let goal = packet.goal.split_whitespace().collect::<Vec<_>>().join(" ");
            let goal_col = if goal.encode_utf16().count() > 48 {
                format!("{}…", slice_chars(&goal, 45))
            } else {
                goal
            };
            let created: String = packet
                .created_at
                .chars()
                .take(16)
                .collect::<String>()
                .replace('T', " ");
            let tokens = format!("{}/{}", packet.token_budget.used, packet.token_budget.limit);
            [
                pad_end(&packet.id, 20),
                pad_end(&created, 18),
                pad_end(&route, 22),
                pad_end(&tokens, 10),
                goal_col,
            ]
            .join(" ")
        })
        .collect();
    io.out(&format!(
        "{}\n",
        [
            pad_end("ID", 20),
            pad_end("CREATED (UTC)", 18),
            pad_end("ROUTE", 22),
            pad_end("TOKENS", 10),
            "GOAL".to_string(),
        ]
        .join(" ")
    ));
    io.out(&format!("{}\n", rows.join("\n")));
    0
}

fn cmd_handoff_validate(args: &[String], io: &CliIo) -> i32 {
    let usage = HANDOFF_VALIDATE_USAGE;
    let Some(cmd) = parse_cli::<HandoffValidateCmd>(args, usage, io) else {
        return 1;
    };
    if cmd.help {
        io.out(usage);
        return 0;
    }
    let file_flag = cmd.file_pos.clone().or(cmd.file_opt.clone());
    let Some(file_flag) = file_flag else {
        io.err(&format!("Provide a packet JSON file.\n{}", usage));
        return 1;
    };
    let Some(data) = read_handoff_from_file(io, &file_flag) else {
        return 1;
    };

    let result = validate_handoff_packet(&data);
    if cmd.json {
        io.out(&format!(
            "{}\n",
            serde_json::to_string_pretty(&result).unwrap_or_else(|_| "{}".to_string())
        ));
        return if result.valid { 0 } else { 1 };
    }

    let id = data
        .as_object()
        .and_then(|o| o.get("id"))
        .and_then(|v| v.as_str())
        .unwrap_or("(no id)");
    if result.valid {
        io.out(&format!(
            "valid · {} · ~{} tokens\n",
            id,
            result.estimated_tokens.unwrap_or(0)
        ));
    } else {
        io.err(&format!(
            "invalid · {}\n{}\n",
            id,
            result
                .errors
                .iter()
                .map(|error| format!("  - {}", error))
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    for warning in &result.warnings {
        io.err(&format!("warning: {}\n", warning));
    }
    if result.valid {
        0
    } else {
        1
    }
}

/* -------------------------------------------------------------------------- */
/*                                    main                                    */
/* -------------------------------------------------------------------------- */

pub async fn run_cli(argv: &[String], io: &CliIo) -> i32 {
    let command = argv.first().map(String::as_str);
    match command {
        None | Some("help") | Some("--help") | Some("-h") => {
            io.out(&help_text());
            0
        }
        Some("version") | Some("--version") | Some("-v") => {
            io.out(&format!("{}\n", CTXRA_VERSION));
            0
        }
        Some("init") => cmd_init(&argv[1..], io),
        Some("audit") => cmd_audit(&argv[1..], io),
        Some("connect") => cmd_connect(&argv[1..], io),
        Some("disconnect") => cmd_disconnect(&argv[1..], io),
        Some("proxy") => cmd_proxy(&argv[1..], io).await,
        Some("metrics") => cmd_metrics(&argv[1..], io).await,
        Some("handoff") => cmd_handoff(&argv[1..], io).await,
        Some(other) => {
            io.err(&format!("Unknown command: {}\n\n", other));
            io.out(&help_text());
            1
        }
    }
}

/// Test hook: the default config path for a cwd (mirrors [`default_config_path`]).
pub fn config_path_for(cwd: &Path) -> PathBuf {
    default_config_path(cwd)
}

/// Keep the config type import used in doc/tests.
pub fn default_config_for_cli() -> CtxraConfig {
    default_config()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{iso_string, parse_iso_ms};

    fn io_for(
        cwd: &Path,
        now: i64,
    ) -> (
        CliIo,
        Arc<std::sync::Mutex<String>>,
        Arc<std::sync::Mutex<String>>,
    ) {
        let out = Arc::new(std::sync::Mutex::new(String::new()));
        let err = Arc::new(std::sync::Mutex::new(String::new()));
        let out_c = out.clone();
        let err_c = err.clone();
        let io = CliIo {
            paint: Paint::default(),
            cwd: cwd.to_path_buf(),
            // Never the real home folder: init and audit read the session logs in it.
            env: HashMap::from([("HOME".to_string(), cwd.display().to_string())]),
            now: Arc::new(move || now),
            stdout: Arc::new(move |text| out_c.lock().unwrap().push_str(text)),
            stderr: Arc::new(move |text| err_c.lock().unwrap().push_str(text)),
            proxy_answers: Arc::new(|_| true),
            settle: Duration::ZERO,
        };
        (io, out, err)
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let tag = format!(
            "{}-{}",
            tag,
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(format!(
            "ctxra-cli-{}-{}-{}",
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

    async fn cli(cwd: &Path, args: &[&str]) -> (i32, String, String) {
        cli_with_env(cwd, &[], args).await
    }

    async fn cli_with_env(
        cwd: &Path,
        env: &[(&str, &str)],
        args: &[&str],
    ) -> (i32, String, String) {
        let (mut io, out, err) = io_for(cwd, 1_798_592_400_000);
        for (name, value) in env {
            io.env.insert(name.to_string(), value.to_string());
        }
        let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let code = run_cli(&argv, &io).await;
        let out_text = out.lock().unwrap().clone();
        let err_text = err.lock().unwrap().clone();
        (code, out_text, err_text)
    }

    #[tokio::test]
    async fn version_and_help() {
        let dir = temp_dir("help");
        let (code, out, _) = cli(&dir, &["--version"]).await;
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "0.1.7");

        let (code, out, _) = cli(&dir, &[]).await;
        assert_eq!(code, 0);
        assert!(out.contains("\n  ctxra <command> [options]\n"), "{out}");
        assert!(out.contains("handoff"));

        let (code, _, err) = cli(&dir, &["frobnicate"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("Unknown command"));
    }

    #[tokio::test]
    async fn init_writes_default_config_and_refuses_overwrite() {
        let dir = temp_dir("init");
        let (code, out, _) = cli(&dir, &["init"]).await;
        assert_eq!(code, 0);
        assert!(out.contains("Created .ctxra/config.json"));
        assert!(out.contains("ctxra proxy"));

        let config_path = dir.join(".ctxra").join("config.json");
        let config: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(config["proxy"]["port"], 8787);
        assert!(config["budgets"]["dailyUsd"].as_f64().unwrap() > 0.0);
        assert!(config["prices"]["default"].is_object());

        let (code, _, err) = cli(&dir, &["init"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("already exists"));

        let (code, _, _) = cli(&dir, &["init", "--force"]).await;
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn broken_config_is_reported() {
        let dir = temp_dir("broken");
        std::fs::create_dir_all(dir.join(".ctxra")).unwrap();
        std::fs::write(dir.join(".ctxra").join("config.json"), "{ broken").unwrap();
        let (code, _, err) = cli(&dir, &["metrics"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("Config error"));
    }

    #[tokio::test]
    async fn metrics_falls_back_to_local_ledger() {
        let dir = temp_dir("metrics");
        let (code, out, _) = cli(
            &dir,
            &["metrics", "--url", "http://127.0.0.1:1", "--timeout", "200"],
        )
        .await;
        assert_eq!(code, 0);
        assert!(out.contains("local ledger"));
        assert!(out.contains("Requests"), "{out}");
        assert!(out.contains("0 total"));
        assert!(out.contains("allow"));
        assert!(out.contains("Pricing"));
    }

    #[tokio::test]
    async fn reports_say_the_same_with_and_without_colors() {
        let dir = temp_dir("colors");
        let record = |model: &str, cost: f64| {
            json!({"ts": "2026-12-30T00:30:00.000Z", "model": model, "sessionId": "s1", "outcome": "completed",
                "tokens": 1_900_000, "inputTokens": 1_900_000, "costUsd": cost})
        };
        std::fs::create_dir_all(dir.join(".ctxra")).unwrap();
        let ledger = format!("{}\n{}\n", record("a", 8504.54), record("b", 1.0));
        std::fs::write(dir.join(".ctxra/usage.jsonl"), ledger).unwrap();
        let codes = regex::Regex::new("\x1b\\[[0-9]+m").unwrap();

        for args in [
            vec!["audit"],
            vec!["metrics", "--url", "http://127.0.0.1:1"],
        ] {
            let args: Vec<String> = args.into_iter().map(str::to_string).collect();
            let run = |color: bool| {
                let (mut io, out, _) = io_for(&dir, 1_798_592_400_000);
                io.env
                    .insert("CLAUDE_CONFIG_DIR".to_string(), CLAUDE_HOME.to_string());
                io.paint = Paint { color };
                let args = args.clone();
                async move {
                    assert_eq!(run_cli(&args, &io).await, 0);
                    let text = out.lock().unwrap().clone();
                    text
                }
            };
            let (plain, colored) = (run(false).await, run(true).await);
            assert!(!plain.contains('\x1b'), "{plain}");
            assert_ne!(plain, colored);
            assert_eq!(codes.replace_all(&colored, ""), plain);
        }
    }

    #[tokio::test]
    async fn metrics_json_and_prometheus() {
        let dir = temp_dir("metrics-json");
        let (code, out, _) = cli(
            &dir,
            &[
                "metrics",
                "--json",
                "--url",
                "http://127.0.0.1:1",
                "--timeout",
                "200",
            ],
        )
        .await;
        assert_eq!(code, 0);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["source"], "ledger");
        assert_eq!(parsed["service"], "ctxra");
        assert_eq!(parsed["budget"]["action"], "allow");

        let (code, out, _) = cli(
            &dir,
            &[
                "metrics",
                "--prometheus",
                "--url",
                "http://127.0.0.1:1",
                "--timeout",
                "200",
            ],
        )
        .await;
        assert_eq!(code, 0);
        assert!(out.contains("# TYPE ctxra_requests_total counter"));
    }

    #[tokio::test]
    async fn handoff_create_list_show_validate_round_trip() {
        let dir = temp_dir("handoff");
        let input = json!({
            "from": "claude-code",
            "to": "cursor",
            "goal": "Finish the proxy budget caps and hand off to Cursor.",
            "touchedFiles": [{"path": "src/proxy/server.ts", "change": "added block path"}],
            "decisions": [{"decision": "meter at the proxy", "rationale": "works for every agent"}],
            "failedAttempts": [{"attempt": "sqlite", "error": "native build issues", "lesson": "use JSONL"}],
            "nextSteps": [{"step": "wire ANTHROPIC_BASE_URL", "priority": "high"}]
        });
        std::fs::write(
            dir.join("handoff.json"),
            serde_json::to_string(&input).unwrap(),
        )
        .unwrap();

        let (code, out, err) = cli(
            &dir,
            &[
                "handoff",
                "create",
                "--file",
                "handoff.json",
                "--format",
                "json",
            ],
        )
        .await;
        assert_eq!(code, 0, "{err}");
        let packet: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(packet["from"], "claude-code");
        assert_eq!(packet["to"], "cursor");
        let id = packet["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("ho_"));
        let used = packet["tokenBudget"]["used"].as_i64().unwrap();
        assert!(used > 0 && used <= 2000);
        assert!(err.contains("saved ho_"));
        assert!(dir.join(".ctxra").join("handoffs.jsonl").exists());

        let (code, out, _) = cli(&dir, &["handoff", "list"]).await;
        assert_eq!(code, 0);
        assert!(out.contains(&id));

        let (_, out, _) = cli(&dir, &["handoff", "list", "--json"]).await;
        let list_parsed: Vec<Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(list_parsed.len(), 1);
        assert_eq!(list_parsed[0]["id"], id);

        let (code, out, _) = cli(&dir, &["handoff", "show"]).await;
        assert_eq!(code, 0);
        assert!(out.contains("## Goal"));
        assert!(out.contains("Finish the proxy budget caps"));

        let (code, out, _) = cli(&dir, &["handoff", "show", &id, "--format", "json"]).await;
        assert_eq!(code, 0);
        let shown: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(shown["id"], id);

        std::fs::write(dir.join("packet.json"), &out).unwrap();
        let (code, out, _) = cli(&dir, &["handoff", "validate", "packet.json"]).await;
        assert_eq!(code, 0);
        assert!(out.contains("valid"));

        let out_path = dir.join("out").join("packet.md");
        let (code, _, _) = cli(
            &dir,
            &["handoff", "show", "--out", out_path.to_str().unwrap()],
        )
        .await;
        assert_eq!(code, 0);
        assert!(std::fs::read_to_string(&out_path)
            .unwrap()
            .contains("## Next steps"));
    }

    #[tokio::test]
    async fn handoff_create_goal_masks_secrets() {
        let dir = temp_dir("secret");
        let token = ["ghp", "16CharactersLongToken1234567890abcd"].join("_");
        let goal = format!("Rotate the leaked key {token} before the demo");
        let (code, out, err) = cli(&dir, &["handoff", "create", "--goal", &goal]).await;
        assert_eq!(code, 0, "{err}");
        assert!(
            err.contains("masked 1 potential secret (github_token)"),
            "{err}"
        );
        assert!(!out.contains(&token));
        assert!(out.contains("[CTXRA_SECRET_1]"));
        let stored = std::fs::read_to_string(dir.join(".ctxra").join("handoffs.jsonl")).unwrap();
        assert!(!stored.contains(&token));
    }

    #[tokio::test]
    async fn handoff_create_rejects_over_budget_unless_allowed() {
        let dir = temp_dir("budget");
        let input = json!({
            "goal": "A very long goal that will not fit in a small budget. ".repeat(20),
            "nextSteps": [{"step": "do the thing"}]
        });
        std::fs::write(dir.join("big.json"), serde_json::to_string(&input).unwrap()).unwrap();

        let (code, _, err) = cli(
            &dir,
            &["handoff", "create", "--file", "big.json", "--limit", "40"],
        )
        .await;
        assert_eq!(code, 1);
        assert!(err.contains("token_budget_exceeded"));

        let (code, _, err) = cli(
            &dir,
            &[
                "handoff",
                "create",
                "--file",
                "big.json",
                "--limit",
                "40",
                "--allow-over-budget",
            ],
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("warning: over budget"), "{err}");
    }

    #[tokio::test]
    async fn handoff_error_paths_exit_non_zero() {
        let dir = temp_dir("errors");
        let (code, _, err) = cli(&dir, &["handoff", "create"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("--file <handoff.json> or --goal"));

        std::fs::write(dir.join("bad.json"), "{ nope").unwrap();
        let (code, _, err) = cli(&dir, &["handoff", "create", "--file", "bad.json"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("Invalid JSON"));

        std::fs::write(dir.join("nogoal.json"), r#"{"touchedFiles":[]}"#).unwrap();
        let (code, _, err) = cli(&dir, &["handoff", "create", "--file", "nogoal.json"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("goal"));

        let (code, _, err) = cli(&dir, &["handoff", "show"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("No handoff packets yet"));

        let (code, _, err) = cli(&dir, &["handoff", "show", "ho_missing"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("ho_missing"));

        let (code, _, err) = cli(&dir, &["handoff", "validate", "nothing.json"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("Cannot read"));
    }

    #[tokio::test]
    async fn handoff_validate_reports_invalid_packet() {
        let dir = temp_dir("validate");
        std::fs::write(
            dir.join("broken.json"),
            r#"{"version":1,"id":"x","goal":""}"#,
        )
        .unwrap();
        let (code, _, err) = cli(&dir, &["handoff", "validate", "broken.json"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("invalid"));
        assert!(err.contains("goal"));

        let (code, out, _) = cli(&dir, &["handoff", "validate", "broken.json", "--json"]).await;
        assert_eq!(code, 1);
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["valid"], false);
        assert!(!parsed["errors"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn handoff_data_dir_and_config_are_honored() {
        let dir = temp_dir("datadir");
        let data_dir = dir.join("custom-data");
        let (code, _, err) = cli(
            &dir,
            &[
                "handoff",
                "create",
                "--goal",
                "use a custom data dir",
                "--data-dir",
                data_dir.to_str().unwrap(),
            ],
        )
        .await;
        assert_eq!(code, 0, "{err}");
        assert!(data_dir.join("handoffs.jsonl").exists());

        let (code, out, _) = cli(
            &dir,
            &["handoff", "list", "--data-dir", data_dir.to_str().unwrap()],
        )
        .await;
        assert_eq!(code, 0);
        assert!(out.contains("use a custom data dir"));
    }

    #[tokio::test]
    async fn proxy_rejects_invalid_numeric_flags() {
        let dir = temp_dir("proxy-bad");
        let (code, _, err) = cli(&dir, &["proxy", "--port", "abc"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("--port must be a number"), "{err}");
    }

    #[tokio::test]
    async fn handoff_auto_drafts_from_a_log() {
        let dir = temp_dir("session");
        let log = include_str!("../../tests/fixtures/claude-session.jsonl");
        std::fs::write(dir.join("log.jsonl"), log).unwrap();
        let args = [
            "handoff",
            "auto",
            "--session",
            "log.jsonl",
            "--format",
            "json",
        ];
        let (code, out, err) = cli(&dir, &args).await;
        assert_eq!(code, 0, "{err}");
        let packet: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(packet["goal"], "Refund endpoint");
        assert_eq!(packet["project"], "shop");
        assert_eq!(
            packet["touchedFiles"],
            json!([
                { "path": "/etc/shop.conf", "change": "edited once" },
                { "path": "src/refund.ts", "change": "written, edited 2 times" },
                { "path": "src/routes.ts", "change": "edited once" },
            ])
        );
        assert_eq!(
            packet["failedAttempts"],
            json!([
                { "attempt": "Bash: npm run e2e", "error": "Exit code 1 connection refused" },
                { "attempt": "Edit: /work/shop/src/never.ts", "error": "String to replace not found in file." },
            ])
        );
        assert_eq!(
            packet["nextSteps"],
            json!([
                { "step": "Continue from the last request: 환불 한도를 10만원으로 넣어 줘" },
                { "step": "The last session stopped here, in its own words: 한도 검사를 넣었습니다. e2e는 아직 실패합니다." },
                { "step": "Commands that worked last, latest first: `npm test`" },
                { "step": "Check `git status` first: files changed by shell commands are not listed here." },
            ])
        );
        assert!(
            err.contains("drafted from log.jsonl without calling a model"),
            "{err}"
        );
        assert!(err.contains("decisions are not in the log"), "{err}");

        let (_, out, _) = cli(&dir, &[&args[..], &["--goal", "Ship refunds"]].concat()).await;
        let packet: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(packet["goal"], "Ship refunds");
    }

    #[tokio::test]
    async fn handoff_auto_fits_and_masks_before_cutting() {
        let dir = temp_dir("session-long");
        // The 1,200-character cut lands inside the key.
        let secret = format!("sk-ant-api03-{}", "A1b2C3d4".repeat(8));
        let text = format!("{}{} {}", "x ".repeat(590), secret, "긴 요청 ".repeat(4000));
        let row = json!({ "type": "user", "cwd": "/work/shop", "message": { "role": "user", "content": text } });
        std::fs::write(dir.join("long.jsonl"), row.to_string()).unwrap();
        let args = [
            "handoff",
            "auto",
            "--session",
            "long.jsonl",
            "--format",
            "json",
        ];
        let (code, out, err) = cli(&dir, &args).await;
        assert_eq!(code, 0, "{err}");
        let packet: Value = serde_json::from_str(&out).unwrap();
        assert!(packet["tokenBudget"]["remaining"].as_i64().unwrap() >= 0);
        assert!(!out.contains("sk-ant-api03"));
        let stored = std::fs::read_to_string(dir.join(".ctxra").join("handoffs.jsonl")).unwrap();
        assert!(!stored.contains("sk-ant-api03"));
    }

    #[tokio::test]
    async fn handoff_auto_masks_env_lines_anywhere() {
        let dir = temp_dir("session-env");
        let lines = "Use this file:\nPORT=1\nDB_PASSWORD=abc12345\n     3\tADMIN_TOKEN=zyx98765";
        let row = json!({ "type": "user", "cwd": "/work/shop", "message": { "role": "user", "content": lines } });
        std::fs::write(dir.join("env.jsonl"), row.to_string()).unwrap();
        let (code, out, err) = cli(&dir, &["handoff", "auto", "--session", "env.jsonl"]).await;
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("masked"), "{err}");
        assert!(
            !out.contains("abc12345") && !out.contains("zyx98765"),
            "{out}"
        );
        assert!(out.contains("PORT=1"), "{out}");
    }

    #[test]
    fn find_claude_log_by_folder_or_id() {
        let config = temp_dir("claude-config");
        let project = config.join("projects").join("-work-my-shop");
        std::fs::create_dir_all(&project).unwrap();
        for (name, at) in [("new-1.jsonl", 2000), ("old-1.jsonl", 1000)] {
            let file = std::fs::File::create(project.join(name)).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(at))
                .unwrap();
        }
        let find =
            |session: &str, cwd: &str| find_claude_log(session, &config, Path::new(cwd)).unwrap();
        assert_eq!(
            find("latest", "/work/my_shop"),
            Some(project.join("new-1.jsonl"))
        );
        assert_eq!(find("latest", "/work/other"), None);
        assert_eq!(
            find("old-1", "/work/other"),
            Some(project.join("old-1.jsonl"))
        );
        assert_eq!(find("../-work-my-shop/old-1", "/work/other"), None);
    }

    #[tokio::test]
    async fn handoff_auto_reports_missing_logs() {
        let dir = temp_dir("session-missing");
        let (code, _, err) = cli(&dir, &["handoff", "auto", "--session", "missing.jsonl"]).await;
        assert_eq!(code, 1);
        assert!(
            err.contains("No Claude Code session log for \"missing.jsonl\""),
            "{err}"
        );

        std::fs::write(dir.join("empty.jsonl"), "").unwrap();
        let (code, _, err) = cli(&dir, &["handoff", "auto", "--session", "empty.jsonl"]).await;
        assert_eq!(code, 1);
        assert!(err.contains("no user request to hand off"), "{err}");
    }

    const CLAUDE_HOME: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/fixtures/claude-home");

    #[cfg(unix)]
    #[tokio::test]
    async fn init_ends_with_a_four_line_summary_of_the_last_30_days() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("init-audit");
        // A stand-in for the real client: tests must not depend on what is installed.
        let claude = dir.join("claude");
        std::fs::write(&claude, "#!/bin/sh\necho \"2.1.358 (Claude Code)\"\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = [
            ("PATH", dir.to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", CLAUDE_HOME),
        ];
        let (code, out, _) = cli_with_env(&dir, &env, &["init"]).await;
        assert_eq!(code, 0);
        assert_eq!(
            &out[out.find("Claude Code 2.1.358").unwrap()..],
            "Claude Code 2.1.358 · not connected to Ctxra yet

Your last 30 days (3 session logs, read on this computer only)

  Cost           $2.97 at API list prices
  Sessions       3 · 6 responses
  Cache hits     ████░░░░░░░░░░░░░░░░  20.1% of the prompt
  Idle rebuilds  ██████████████░░░░░░  68.8% of the cost · $2.04 extra · 3 times

Idle rebuilds: a session came back after 60+ minutes and its cache was written again.
An estimate from API list prices, not your bill. A Pro or Max plan is billed differently.

Next: ctxra connect claude
"
        );
        for private in ["secret plan", "private", "\"s1\"", "work-a"] {
            assert!(!out.contains(private), "{out}");
        }
    }

    #[tokio::test]
    async fn audit_json_counts_each_response_once() {
        let env = [("CLAUDE_CONFIG_DIR", CLAUDE_HOME)];
        let dir = temp_dir("audit-json");
        let (_, out, _) = cli_with_env(&dir, &env, &["audit", "--json"]).await;
        let report: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            report["claude"],
            json!({"found": false, "version": null, "baseUrl": "default"})
        );
        for (field, expected) in [
            ("days", 30),
            ("logFiles", 3),
            ("sessions", 3),
            ("responses", 6),
            ("idleRewrites", 3),
            ("activeDays", 2),
            ("daysOverCap", 0),
            ("cappedTokens", 403_500),
        ] {
            assert_eq!(report[field], expected, "{field}");
        }
        let usd = |field: &str| format!("{:.4}", report[field].as_f64().unwrap());
        assert_eq!(usd("costUsd"), "2.9662");
        assert_eq!(usd("cacheHitRatio"), "0.2008");
        assert_eq!(usd("idleExtraUsd"), "2.0400");
    }

    #[tokio::test]
    async fn audit_share_prints_four_anonymous_lines() {
        let dir = temp_dir("audit-share");
        let env = [("CLAUDE_CONFIG_DIR", CLAUDE_HOME)];
        let (code, out, _) = cli_with_env(&dir, &env, &["audit", "--share"]).await;
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "Claude Code, last 30 days · 3 sessions · $2.97 at API list prices · 20.1% prompt-cache hit rate\n\
             Cache rebuilt after 60+ idle minutes: 3 times · $2.04 extra · 68.8% of the cost\n\
             Measured with ctxra audit. Totals only; logs stay on this computer.\n\
             github.com/ctxra/ctxra\n"
        );
        let mut lines = out.lines();
        assert_eq!(out.lines().count(), 4);
        // Only the link line has a path separator; no log, folder or session id leaves this output.
        for line in [
            lines.next().unwrap(),
            lines.next().unwrap(),
            lines.next().unwrap(),
        ] {
            assert!(!line.contains('/'), "{line}");
        }
        assert_eq!(lines.next(), Some("github.com/ctxra/ctxra"));
        for private in [
            "secret plan",
            "private",
            "\"s1\"",
            "work-a",
            ".jsonl",
            ".claude",
            CLAUDE_HOME,
            dir.to_str().unwrap(),
        ] {
            assert!(!out.contains(private), "{out}");
        }
        let (_, help, _) = cli(&dir, &["audit", "--help"]).await;
        assert!(help.contains("--share"), "{help}");
    }

    #[tokio::test]
    async fn audit_shows_less_later_only_by_responses_that_left_the_window() {
        let now = parse_iso_ms("2026-12-30T01:00:00.000Z").unwrap();
        let edge = now - 30 * 86_400_000;
        let row = |id: &str, at: i64, output: u64| {
            json!({"type": "assistant", "timestamp": iso_string(at), "sessionId": "s", "message": {
                "id": id, "model": "claude-opus-5-5", "usage": {"output_tokens": output}}})
            .to_string()
        };
        // Every response is logged twice, and a resumed session has copied both with a later time.
        let log = |shift: i64| {
            [
                row("old", edge + shift, 5_500),
                row("old", edge + shift, 5_500),
                row("new", now - 1000, 1),
                row("new", now - 1000 + shift, 425_227_000),
            ]
            .join("\n")
        };
        let home = temp_dir("audit-window");
        let project = home.join("projects").join("p");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("a.jsonl"), log(0)).unwrap();
        std::fs::write(project.join("b.jsonl"), log(500)).unwrap();

        let at = |time: i64| audit_claude_logs(&default_config(), &home, time);
        let shown = |time: i64| (at(time).responses, format!("{:.2}", at(time).cost_usd));
        assert_eq!(at(now), at(now));
        assert_eq!(shown(now), (2, "8504.65".to_string()));
        assert_eq!(shown(now + 1), (1, "8504.54".to_string()));

        let env = [("CLAUDE_CONFIG_DIR", home.to_str().unwrap())];
        let dir = temp_dir("audit-window-share");
        let (_, out, _) = cli_with_env(&dir, &env, &["audit", "--share"]).await;
        assert!(out.contains(" · $8,504.65 at API list prices · "), "{out}");
    }

    #[tokio::test]
    async fn audit_share_says_there_is_nothing_to_share_without_logs() {
        let (code, out, _) = cli(&temp_dir("audit-share-empty"), &["audit", "--share"]).await;
        assert_eq!(code, 0);
        assert_eq!(
            out,
            "No Claude Code sessions from the last 30 days on this computer, so there is nothing to share yet.\n"
        );
    }

    #[tokio::test]
    async fn audit_share_refuses_json_and_apply_caps() {
        let env = [("CLAUDE_CONFIG_DIR", CLAUDE_HOME)];
        for other in ["json", "apply-caps"] {
            let dir = temp_dir("audit-share-conflict");
            let flag = format!("--{other}");
            let (code, out, err) =
                cli_with_env(&dir, &env, &["audit", "--share", flag.as_str()]).await;
            assert_eq!(code, 1, "{other}");
            assert_eq!(out, "", "{other}");
            assert!(
                err.contains(&format!("--share cannot be used with --{other}")),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn audit_explains_itself_without_logs_or_client() {
        let (code, out, _) = cli(&temp_dir("audit-empty"), &["audit"]).await;
        assert_eq!(code, 0);
        assert!(out.contains("Claude Code was not found on PATH · not connected"));
        assert!(out.contains("No Claude Code sessions from the last 30 days"));
        assert!(out.contains("Next: ctxra proxy"));
    }

    #[tokio::test]
    async fn audit_tells_where_claude_code_sends_its_requests() {
        let url = |value: &str| json!({"env": {"ANTHROPIC_BASE_URL": value}}).to_string();
        let shell = [("ANTHROPIC_BASE_URL", "https://gateway.example")];
        let cases: [(String, &[(&str, &str)], &str); 6] = [
            ("{}".to_string(), &[], "default"),
            (url("http://localhost:8787/"), &[], "proxy"),
            (url("https://gateway.example"), &[], "other"),
            ("{}".to_string(), &shell, "other"),
            (url("http://127.0.0.1:8787"), &shell, "proxy"),
            ("{ broken".to_string(), &[], "unreadable"),
        ];
        for (settings, env, expected) in cases {
            let dir = temp_dir("audit-url");
            std::fs::create_dir(dir.join(".claude")).unwrap();
            std::fs::write(dir.join(".claude/settings.json"), &settings).unwrap();
            let (_, out, _) = cli_with_env(&dir, env, &["audit", "--json"]).await;
            let report: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(report["claude"]["baseUrl"], expected, "{settings}");
        }
    }

    /// A home folder with these Claude Code settings; `None` for no settings file.
    fn claude_home(settings: Option<&str>) -> (PathBuf, PathBuf) {
        let dir = temp_dir("connect");
        let file = dir.join(".claude/settings.json");
        std::fs::create_dir(dir.join(".claude")).unwrap();
        if let Some(text) = settings {
            std::fs::write(&file, text).unwrap();
        }
        (dir, file)
    }

    fn file_count(settings_file: &Path) -> usize {
        std::fs::read_dir(settings_file.parent().unwrap())
            .unwrap()
            .count()
    }

    fn read(file: &Path) -> String {
        std::fs::read_to_string(file).unwrap()
    }

    #[tokio::test]
    async fn connect_and_disconnect_bring_the_settings_back_byte_for_byte() {
        let original = "{\n\t\"model\": \"opus\", \"env\": {},\n\t\"hooks\": {\"UserPromptSubmit\": [{\"hooks\": [{\"type\": \"command\", \"command\": \"true\"}]}]}\n}";
        let (dir, file) = claude_home(Some(original));
        #[cfg(unix)]
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions();
        let (code, out, _) = cli(&dir, &["connect", "claude"]).await;
        assert_eq!(code, 0);
        assert!(out.contains("proxy: ctxra disconnect claude"), "{out}");
        assert!(!out.contains("Warning"), "{out}");
        let connected = read(&file);
        let settings: Value = serde_json::from_str(&connected).unwrap();
        assert_eq!(settings["model"], "opus");
        assert_eq!(
            settings["env"],
            json!({"ANTHROPIC_BASE_URL": "http://127.0.0.1:8787"})
        );
        let groups = settings["hooks"]["UserPromptSubmit"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(file_count(&file), 2); // the settings and one backup

        let (_, out, _) = cli(&dir, &["connect", "claude"]).await;
        assert!(out.contains("already connected"), "{out}");
        assert_eq!((read(&file), file_count(&file)), (connected, 2));

        let (_, out, _) = cli(&dir, &["disconnect", "claude"]).await;
        assert!(out.contains("is back to what it was"), "{out}");
        assert_eq!((read(&file).as_str(), file_count(&file)), (original, 1));
        assert_eq!(std::fs::metadata(&file).unwrap().permissions(), mode);
        let (code, out, _) = cli(&dir, &["disconnect", "claude"]).await;
        assert!(code == 0 && out.contains("not connected to Ctxra"), "{out}");
        assert_eq!(read(&file), original);
    }

    #[tokio::test]
    async fn connect_changes_nothing_while_the_proxy_is_off() {
        let (dir, file) = claude_home(Some("{}"));
        let (mut io, _, err) = io_for(&dir, 0);
        io.proxy_answers = Arc::new(|url| url != "http://127.0.0.1:8787");
        let args = ["connect", "claude"].map(String::from);
        assert_eq!(run_cli(&args, &io).await, 1);
        let err = err.lock().unwrap().clone();
        assert!(err.starts_with("Nothing was changed. "), "{err}");
        assert!(err.contains("Start it first"), "{err}");
        assert_eq!((read(&file).as_str(), file_count(&file)), ("{}", 1));
    }

    #[test]
    fn proxy_answers_only_for_a_ctxra_proxy() {
        use std::io::{Read, Write};
        for (service, expected) in [("ctxra", true), ("other", false)] {
            let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", server.local_addr().unwrap());
            std::thread::spawn(move || {
                for client in server.incoming() {
                    let mut client = client.unwrap();
                    let _ = client.read(&mut [0; 1024]);
                    let body = format!("{{\"service\":\"{service}\"}}");
                    let _ = write!(client, "HTTP/1.1 200 OK\r\n\r\n{body}");
                }
            });
            assert_eq!(proxy_answers(&url), expected, "{service}");
        }
    }

    #[tokio::test]
    async fn disconnect_can_be_run_again_after_it_was_stopped_halfway() {
        for original in [Some(r#"{"model": "opus"}"#), None] {
            let (dir, file) = claude_home(original);
            cli(&dir, &["connect", "claude"]).await;
            assert!(release_sessions(&dir.join(".claude")).unwrap());
            let halfway: Value = serde_json::from_str(&read(&file)).unwrap();
            assert_eq!(
                halfway["env"]["ANTHROPIC_BASE_URL"],
                "https://api.anthropic.com"
            );
            let (code, _, err) = cli(&dir, &["connect", "claude"]).await;
            assert!(code == 1 && err.contains("Run this first"), "{err}");

            let (_, out, _) = cli(&dir, &["disconnect", "claude"]).await;
            assert!(out.contains("is back to what it was"), "{out}");
            assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), original);
        }
    }

    #[tokio::test]
    async fn disconnect_keeps_what_the_user_changed_after_connecting() {
        let (dir, file) = claude_home(Some(r#"{"model": "opus"}"#));
        cli(&dir, &["connect", "claude"]).await;
        let mut settings: Value = serde_json::from_str(&read(&file)).unwrap();
        settings["model"] = json!("sonnet");
        settings["env"]["OTHER"] = json!("1");
        settings["hooks"]["UserPromptSubmit"][0]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "command", "command": "mine"}));
        std::fs::write(&file, settings.to_string()).unwrap();
        let (_, out, _) = cli(&dir, &["disconnect", "claude"]).await;
        assert!(out.contains("changed after connecting") && out.contains("still there"));
        let left: Value = serde_json::from_str(&read(&file)).unwrap();
        assert_eq!(
            left,
            json!({
                "model": "sonnet",
                "env": {"OTHER": "1"},
                "hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": "mine"}]}]}
            })
        );
        assert_eq!(file_count(&file), 2);
    }

    #[tokio::test]
    async fn disconnect_removes_a_settings_file_that_connect_made() {
        let (dir, file) = claude_home(None);
        let (_, out, _) = cli(&dir, &["connect", "claude"]).await;
        assert!(out.contains("Backup: none"), "{out}");
        assert_eq!(file_count(&file), 1);
        cli(&dir, &["disconnect", "claude"]).await;
        assert_eq!(file_count(&file), 0);
    }

    #[tokio::test]
    async fn connect_changes_nothing_when_that_would_not_be_safe() {
        let gateway = [("ANTHROPIC_BASE_URL", "https://gateway.example")];
        // The config file can come with a cloned project.
        let host = [("CTXRA_HOST", "proxy.example")];
        let cases: [(&str, &[(&str, &str)], &str); 8] = [
            (
                r#"{"env": {"ANTHROPIC_BASE_URL": "https://gateway.example"}}"#,
                &[],
                "already points to another address",
            ),
            ("{}", &gateway, "already points to another address"),
            (
                r#"{"env": {"CLAUDE_CODE_USE_BEDROCK": 1}}"#,
                &[],
                "CLAUDE_CODE_USE_BEDROCK is set",
            ),
            (r#"{"disableAllHooks": true}"#, &[], "disableAllHooks"),
            (r#"{"hooks": []}"#, &[], "unexpected structure"),
            ("[]", &[], "unexpected structure"),
            ("{ broken", &[], "not valid JSON"),
            ("{}", &host, "not an address of this computer"),
        ];
        for (settings, env, reason) in cases {
            let (dir, file) = claude_home(Some(settings));
            let (code, _, err) = cli_with_env(&dir, env, &["connect", "claude"]).await;
            assert_eq!(code, 1, "{settings}");
            assert!(err.starts_with("Nothing was changed. "), "{err}");
            assert!(err.contains(reason), "{err}");
            assert_eq!((read(&file).as_str(), file_count(&file)), (settings, 1));
        }
        assert_eq!(cli(&temp_dir("connect-none"), &["connect"]).await.0, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connect_keeps_a_linked_settings_file_a_link() {
        let (dir, file) = claude_home(None);
        let real = dir.join("dotfiles.json");
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, &file).unwrap();
        cli(&dir, &["connect", "claude"]).await;
        assert!(read(&real).contains("ANTHROPIC_BASE_URL"));
        cli(&dir, &["disconnect", "claude"]).await;
        assert!(std::fs::symlink_metadata(&file).unwrap().is_symlink());
        assert_eq!(read(&real), "{}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connect_hook_stops_the_prompt_while_the_proxy_is_off() {
        let (dir, file) = claude_home(Some("{}"));
        cli_with_env(&dir, &[("CTXRA_PORT", "9")], &["connect", "claude"]).await;
        let settings: Value = serde_json::from_str(&read(&file)).unwrap();
        let hook = &settings["hooks"]["UserPromptSubmit"][0]["hooks"][0];
        let output = std::process::Command::new("sh")
            .args(["-c", hook["command"].as_str().unwrap()])
            .output()
            .unwrap();
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(answer["decision"], "block");
        let reason = answer["reason"].as_str().unwrap();
        assert!(reason.contains("(curl exit 7). "), "{reason}");
        assert!(reason.contains("ctxra proxy. ") && reason.contains("ctxra disconnect claude"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn connect_hook_lets_the_prompt_through_when_the_proxy_answers_a_moment_later() {
        use std::io::{Read, Write};
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = free.local_addr().unwrap();
        drop(free);
        let (dir, file) = claude_home(Some("{}"));
        let port = address.port().to_string();
        cli_with_env(&dir, &[("CTXRA_PORT", &port)], &["connect", "claude"]).await;
        let settings: Value = serde_json::from_str(&read(&file)).unwrap();
        let hook = &settings["hooks"]["UserPromptSubmit"][0]["hooks"][0];
        let command = std::process::Command::new("sh")
            .args(["-c", hook["command"].as_str().unwrap()])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(600));
            let server = std::net::TcpListener::bind(address).unwrap();
            let (mut client, _) = server.accept().unwrap();
            let _ = client.read(&mut [0; 1024]);
            let _ = client.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}");
        });
        let output = command.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    }

    #[tokio::test]
    async fn connect_asks_to_disconnect_first_when_an_older_version_made_the_hook() {
        let original = r#"{"model": "opus"}"#;
        let (dir, file) = claude_home(Some(original));
        cli(&dir, &["connect", "claude"]).await;
        let old = read(&file).replace("-m 1 ", "-m 2 ");
        std::fs::write(&file, &old).unwrap();
        let (code, _, err) = cli(&dir, &["connect", "claude"]).await;
        assert_eq!(code, 1);
        let advice = "by another version. Run this first: ctxra disconnect claude";
        assert!(err.contains(advice), "{err}");
        assert_eq!(read(&file), old);
        cli(&dir, &["disconnect", "claude"]).await;
        assert_eq!(read(&file), original);
    }

    #[tokio::test]
    async fn connect_warns_first_when_the_last_30_days_were_above_the_caps() {
        let (dir, _) = claude_home(None);
        let logs = dir.join(".claude/projects/-work-a");
        std::fs::create_dir_all(&logs).unwrap();
        for name in ["s1.jsonl", "s2.jsonl"] {
            let from = Path::new(CLAUDE_HOME).join("projects/-work-a").join(name);
            std::fs::write(logs.join(name), std::fs::read(from).unwrap()).unwrap();
        }
        let env = [("CTXRA_DAILY_USD", "0.0001"), ("CTXRA_MONTHLY_USD", "1")];
        let (_, out, _) = cli_with_env(&dir, &env, &["connect", "claude"]).await;
        assert!(
            out.starts_with("Warning: the proxy stops requests above a cap\n"),
            "{out}"
        );
        assert!(out.contains("are above the monthly cap."), "{out}");
        assert!(
            out.contains("To use them: ctxra audit --apply-caps"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn audit_suggests_caps_and_raises_them_only_when_asked() {
        let dir = temp_dir("caps");
        let config = dir.join(".ctxra/config.json");
        std::fs::create_dir(dir.join(".ctxra")).unwrap();
        let before = r#"{"budgets": {"dailyUsd": 1, "monthlyUsd": 400}, "note": "mine"}"#;
        std::fs::write(&config, before).unwrap();
        let env = [("CLAUDE_CONFIG_DIR", CLAUDE_HOME)];

        let (_, out, _) = cli_with_env(&dir, &env, &["audit"]).await;
        assert!(out.contains("  Suggested caps   day $3.00 or 2.00M tokens · month $400.00 or 40.00M tokens\n  To use them: ctxra audit --apply-caps\n\nNext: "), "{out}");
        assert_eq!(read(&config), before);

        let (code, out, _) = cli_with_env(&dir, &env, &["audit", "--apply-caps"]).await;
        assert!(code == 0 && out.contains("now     day $3.00 or"), "{out}");
        let after: Value = serde_json::from_str(&read(&config)).unwrap();
        assert_eq!(
            after,
            json!({"budgets": {"dailyUsd": 3, "monthlyUsd": 400}, "note": "mine"})
        );
        let (_, out, _) = cli_with_env(&dir, &env, &["audit", "--apply-caps"]).await;
        assert!(out.contains("Nothing was changed"), "{out}");

        let env = [env[0], ("CTXRA_DAILY_USD", "1")];
        let empty = temp_dir("caps-none");
        let (code, _, err) = cli_with_env(&empty, &env, &["audit", "--apply-caps"]).await;
        assert!(
            code == 1 && err.contains("Run \"ctxra init\" first"),
            "{err}"
        );
    }
}
