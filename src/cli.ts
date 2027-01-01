#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import {
  CTXRA_VERSION,
  defaultConfig,
  defaultConfigPath,
  loadConfig,
  type ConfigOverrides,
  type CtxraConfig,
  type LoadedConfig,
} from './core/config.js';
import { FinOpsEngine, MAIN_AGENT, fmtUsd, type FinOpsSnapshot } from './core/finops.js';
import {
  DEFAULT_HANDOFF_TOKEN_BUDGET,
  createHandoffPacket,
  handoffToJson,
  handoffToMarkdown,
  validateHandoffPacket,
  type HandoffInput,
  type HandoffPacket,
} from './core/handoff.js';
import { HandoffStore } from './core/handoff-store.js';
import { newSessionCommand } from './core/idle-handoff.js';
import { findClaudeLog, fitSessionDraft, readClaudeLog, type SessionDraft } from './core/claude-log.js';
import { ConnectError, connectClaude, disconnectClaude, localProxyUrl } from './core/claude-connect.js';
import { AUDIT_DAYS, auditClaudeLogs, claudeConfigDir, detectClaude, suggestCaps, type Caps, type ClaudeInstall, type LogAudit } from './core/claude-audit.js';
import { createSecretGuard, redactDeep } from './core/secret-guard.js';
import { isRecord } from './core/tokens.js';
import {
  formatLogEvent,
  renderPrometheus,
  startProxyServer,
  type ProxyLogEvent,
  type RunningProxy,
} from './proxy/server.js';

export interface CliIO {
  stdout: (text: string) => void;
  stderr: (text: string) => void;
  cwd: string;
  env: NodeJS.ProcessEnv;
  now: () => number;
}

type OptionValues = Record<string, string | boolean | string[] | undefined>;

interface ParsedOptions {
  values: OptionValues;
  positionals: string[];
}

export const HELP_TEXT = `Ctxra v${CTXRA_VERSION} — token FinOps, loop guard, and session handoff for coding agents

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

Run \`ctxra <command> --help\` for command-specific options.
`;

const HANDOFF_HELP = `Usage: ctxra handoff <create|auto|show|list|validate> [options]

Create a ~2,000-token handoff packet so the next agent (Claude Code → Cursor → Codex)
starts with the goal, decisions, failed attempts, and next steps instead of re-reading
the whole session.

  ctxra handoff create --file handoff.json [--from claude-code] [--to cursor]
      Build, validate, redact secrets, and save a packet from a JSON input file.
      Input fields: goal (required), touchedFiles, decisions, failedAttempts,
      nextSteps, openQuestions, from, to, project, tokenBudget (number or { limit }).

  ctxra handoff create --goal "Ship the proxy" [--from codex --to claude-code]
      Quick packet with only a goal.

  ctxra handoff auto [--session latest]
      Draft a packet from a Claude Code session log on this computer, without calling a model.
      Takes latest (this folder), a session id from \`ctxra metrics\`, or a .jsonl file.

  ctxra handoff show [id] [--format md|json] [--out <file>]
      Print a saved packet (default: the latest).

  ctxra handoff list [--limit 20] [--json]
      List saved packets, newest first.

  ctxra handoff validate <file> [--json]
      Validate a packet JSON file without saving it.

Options
  --data-dir <dir>       Where handoffs.jsonl lives (default: config dataDir, ".ctxra")
  --config <path>        Config file (default: .ctxra/config.json)
  --limit <tokens>       Token budget for the packet (default: ${DEFAULT_HANDOFF_TOKEN_BUDGET})
  --allow-over-budget    Save even if the packet exceeds its token budget
  --no-redact            Do not mask secrets found in packet text
  -h, --help             Show this help
`;

function defaultIO(): CliIO {
  return {
    stdout: (text) => process.stdout.write(text),
    stderr: (text) => process.stderr.write(text),
    cwd: process.cwd(),
    env: process.env,
    now: Date.now,
  };
}

function parseOptions(
  args: string[],
  options: Record<string, { type: 'string' | 'boolean'; short?: string }>,
  usage: string,
  io: CliIO,
): ParsedOptions | null {
  try {
    const parsed = parseArgs({ args, options, allowPositionals: true, strict: true });
    return { values: parsed.values as OptionValues, positionals: parsed.positionals };
  } catch (error) {
    io.stderr(`${error instanceof Error ? error.message : String(error)}\n\n${usage}\n`);
    return null;
  }
}

function strOpt(values: OptionValues, key: string): string | undefined {
  const value = values[key];
  if (typeof value === 'string') return value;
  if (Array.isArray(value)) return value[value.length - 1];
  return undefined;
}

function numOpt(values: OptionValues, key: string, errors: string[]): number | undefined {
  const raw = strOpt(values, key);
  if (raw === undefined) return undefined;
  const parsed = Number(raw);
  if (!Number.isFinite(parsed)) {
    errors.push(`--${key} must be a number (got "${raw}")`);
    return undefined;
  }
  return parsed;
}

function displayPath(cwd: string, target: string): string {
  const relative = path.relative(cwd, target);
  if (relative === '' || relative.startsWith('..') || path.isAbsolute(relative)) return target;
  return relative;
}

function fmtTokens(value: number): string {
  if (value >= 1_000_000_000) return `${(value / 1_000_000_000).toFixed(2)}B`;
  if (value >= 1_000_000) return `${(value / 1_000_000).toFixed(2)}M`;
  if (value >= 1_000) return `${(value / 1_000).toFixed(1)}k`;
  return String(Math.round(value));
}

function fmtPct(ratio: number): string {
  if (!Number.isFinite(ratio)) return '∞';
  return `${(ratio * 100).toFixed(1)}%`;
}

function loadConfigOrReport(io: CliIO, configFlag: string | undefined, overrides?: ConfigOverrides): LoadedConfig | null {
  try {
    return loadConfig({ cwd: io.cwd, configPath: configFlag, env: io.env, overrides });
  } catch (error) {
    io.stderr(`Config error: ${error instanceof Error ? error.message : String(error)}\n`);
    return null;
  }
}

/* -------------------------------------------------------------------------- */
/*                                    init                                    */
/* -------------------------------------------------------------------------- */

async function cmdInit(args: string[], io: CliIO): Promise<number> {
  const usage = 'Usage: ctxra init [--force] [--config <path>]\n';
  const parsed = parseOptions(
    args,
    { force: { type: 'boolean' }, config: { type: 'string' }, help: { type: 'boolean', short: 'h' } },
    usage,
    io,
  );
  if (!parsed) return 1;
  if (parsed.values.help === true) {
    io.stdout(usage);
    return 0;
  }

  const configFlag = strOpt(parsed.values, 'config');
  const configPath = configFlag ? path.resolve(io.cwd, configFlag) : defaultConfigPath(io.cwd);
  if (fs.existsSync(configPath) && parsed.values.force !== true) {
    io.stderr(`Config already exists at ${displayPath(io.cwd, configPath)} (use --force to overwrite)\n`);
    return 1;
  }

  fs.mkdirSync(path.dirname(configPath), { recursive: true });
  fs.writeFileSync(configPath, `${JSON.stringify(defaultConfig(), null, 2)}\n`, 'utf8');

  const shown = displayPath(io.cwd, configPath);
  io.stdout(
    [
      `Created ${shown}`,
      '',
      'Next steps',
      '  1. Start the proxy',
      '       ctxra proxy',
      '  2. Point your agents at it',
      '       ctxra connect claude                              # Claude Code; undo with: ctxra disconnect claude',
      '       export ANTHROPIC_BASE_URL=http://127.0.0.1:8787   # other Anthropic clients',
      '       export OPENAI_BASE_URL=http://127.0.0.1:8787/v1   # with --upstream https://api.openai.com',
      '  3. Watch spend, prompt-cache hit rate, and loop alerts',
      '       ctxra metrics',
      '  4. Carry context to the next agent in ~2,000 tokens',
      '       ctxra handoff create --file handoff.json',
      '',
    ].join('\n'),
  );
  const config = loadConfigOrReport(io, configFlag);
  if (!config) return 1;
  io.stdout(`\n${formatAudit(config.config, ...runAudit(config.config, io))}`);
  return 0;
}

/* -------------------------------------------------------------------------- */
/*                                    audit                                   */
/* -------------------------------------------------------------------------- */

function runAudit(config: CtxraConfig, io: CliIO): [ClaudeInstall, LogAudit] {
  const { host, port } = config.proxy;
  return [detectClaude(io.env, localProxyUrl(host, port) ?? `http://${host}:${port}`), auditClaudeLogs(config, claudeConfigDir(io.env), io.now())];
}

const BASE_URL_TEXT: Record<ClaudeInstall['baseUrl'], string> = {
  default: 'not connected to Ctxra yet',
  proxy: 'connected to Ctxra',
  other: 'ANTHROPIC_BASE_URL already points to another address',
  unreadable: 'settings.json could not be read',
};

const formatCaps = (caps: Caps): string =>
  `day ${fmtUsd(caps.dailyUsd)} or ${fmtTokens(caps.dailyTokens)} tokens · month ${fmtUsd(caps.monthlyUsd)} or ${fmtTokens(caps.monthlyTokens)} tokens`;

/** Empty when the last 30 days fit the caps. */
function capWarning(config: CtxraConfig, logs: LogAudit): string[] {
  const suggested = suggestCaps(config.budgets, logs);
  if (suggested === null) return [];
  const { monthlyUsd, monthlyTokens } = config.budgets;
  const lines = ['Warning: the proxy stops requests above a cap', `  Your caps        ${formatCaps(config.budgets)}`];
  if (logs.daysOverCap > 0) lines.push(`  You were above the daily cap on ${logs.daysOverCap} of ${logs.activeDays} days.`);
  if (logs.costUsd > monthlyUsd || logs.cappedTokens > monthlyTokens) {
    lines.push(`  Your last ${AUDIT_DAYS} days (${fmtUsd(logs.costUsd)}, ${fmtTokens(logs.cappedTokens)} tokens) are above the monthly cap.`);
  }
  lines.push(`  Suggested caps   ${formatCaps(suggested)}`, '  To use them: ctxra audit --apply-caps', '');
  return lines;
}

/** Raises the caps in the config file and leaves everything else in it alone. */
function applyCaps({ config, configPath, fileExists }: LoadedConfig, logs: LogAudit, io: CliIO): number {
  const suggested = suggestCaps(config.budgets, logs);
  if (suggested === null) {
    io.stdout(`Your last ${AUDIT_DAYS} days fit your caps. Nothing was changed.\n`);
    return 0;
  }
  if (!fileExists) {
    io.stderr(`There is no config file at ${configPath}. Run "ctxra init" first.\n`);
    return 1;
  }
  const raised = Object.entries(suggested).filter(([key, cap]) => cap !== config.budgets[key as keyof Caps]);
  try {
    const file = JSON.parse(fs.readFileSync(configPath, 'utf8')) as Record<string, object | undefined>;
    file.budgets = { ...file.budgets, ...Object.fromEntries(raised) };
    fs.writeFileSync(configPath, `${JSON.stringify(file, null, 2)}\n`);
  } catch (error) {
    io.stderr(`Could not write ${configPath}: ${error instanceof Error ? error.message : String(error)}\n`);
    return 1;
  }
  io.stdout(
    `Changed the caps in ${displayPath(io.cwd, configPath)}\n  before  ${formatCaps(config.budgets)}\n  now     ${formatCaps(suggested)}\nRestart the proxy if it is running.\n`,
  );
  return 0;
}

function formatAudit(config: CtxraConfig, claude: ClaudeInstall, logs: LogAudit): string {
  const count = (n: number): string => n.toLocaleString('en-US');
  const name = !claude.found ? 'Claude Code was not found on PATH' : `Claude Code ${claude.version ?? '(unknown version)'}`;
  const lines = [`${name} · ${BASE_URL_TEXT[claude.baseUrl]}`, ''];
  if (logs.responses === 0) {
    lines.push(`No Claude Code sessions from the last ${AUDIT_DAYS} days on this computer, so there is nothing to sum up yet.`);
  } else {
    const share = logs.costUsd > 0 ? logs.idleExtraUsd / logs.costUsd : 0;
    lines.push(
      `Your last ${AUDIT_DAYS} days (${count(logs.logFiles)} session logs, read on this computer only)`,
      `  Sessions / responses       ${count(logs.sessions)} / ${count(logs.responses)}`,
      `  Cost at API list prices    ${fmtUsd(logs.costUsd)}`,
      `  Prompt-cache hit rate      ${fmtPct(logs.cacheHitRatio)}`,
      `  Cache rebuilt after 60+ idle minutes  ${fmtUsd(logs.idleExtraUsd)} extra (${fmtPct(share)}, ${count(logs.idleRewrites)} times)`,
      'An estimate from API list prices, not your bill. A Pro or Max plan is billed differently.',
    );
  }
  lines.push('', ...capWarning(config, logs), `Next: ctxra ${claude.found && claude.baseUrl === 'default' ? 'connect claude' : 'proxy'}`, '');
  return lines.join('\n');
}

/** Four anonymous lines to paste on X, Hacker News or Slack. Only totals go in: no path, session id, project name or prompt can reach this string. */
function formatAuditShare(logs: LogAudit): string {
  if (logs.responses === 0) {
    return `No Claude Code sessions from the last ${AUDIT_DAYS} days on this computer, so there is nothing to share yet.\n`;
  }
  const count = (n: number): string => n.toLocaleString('en-US');
  const share = logs.costUsd > 0 ? logs.idleExtraUsd / logs.costUsd : 0;
  return (
    [
      `Claude Code, last ${AUDIT_DAYS} days · ${count(logs.sessions)} sessions · ${fmtUsd(logs.costUsd)} at API list prices · ${fmtPct(logs.cacheHitRatio)} prompt-cache hit rate`,
      `Cache rebuilt after 60+ idle minutes: ${count(logs.idleRewrites)} times · ${fmtUsd(logs.idleExtraUsd)} extra · ${fmtPct(share)} of the cost`,
      'Measured with ctxra audit. Totals only; logs stay on this computer.',
      'github.com/ctxra/ctxra',
    ].join('\n') + '\n'
  );
}

async function cmdAudit(args: string[], io: CliIO): Promise<number> {
  const usage = `Usage: ctxra audit [options]

Sums up the Claude Code sessions of the last ${AUDIT_DAYS} days from the logs on this computer.
Calls no API and prints totals only: no prompts, paths, or session ids.

Options:
  --json              Print the totals as JSON
  --share             Print four anonymous lines to paste on X, Hacker News or Slack
  --apply-caps        Raise the caps that these days were above to the suggested ones
  --config <path>     Config file with your prices and caps (default .ctxra/config.json)
  -h, --help          Show this help
`;
  const parsed = parseOptions(
    args,
    { json: { type: 'boolean' }, share: { type: 'boolean' }, 'apply-caps': { type: 'boolean' }, config: { type: 'string' }, help: { type: 'boolean', short: 'h' } },
    usage,
    io,
  );
  if (!parsed) return 1;
  if (parsed.values.help === true) {
    io.stdout(usage);
    return 0;
  }
  if (parsed.values.share === true) {
    for (const other of ['json', 'apply-caps']) {
      if (parsed.values[other] === true) {
        io.stderr(`--share cannot be used with --${other}\n`);
        return 1;
      }
    }
  }
  const loaded = loadConfigOrReport(io, strOpt(parsed.values, 'config'));
  if (!loaded) return 1;
  const [claude, logs] = runAudit(loaded.config, io);
  if (parsed.values['apply-caps'] === true) return applyCaps(loaded, logs, io);
  if (parsed.values.share === true) {
    io.stdout(formatAuditShare(logs));
    return 0;
  }
  const report = { claude, days: AUDIT_DAYS, ...logs, suggestedCaps: suggestCaps(loaded.config.budgets, logs) };
  io.stdout(parsed.values.json === true ? `${JSON.stringify(report, null, 2)}\n` : formatAudit(loaded.config, claude, logs));
  return 0;
}

/* -------------------------------------------------------------------------- */
/*                            connect / disconnect                            */
/* -------------------------------------------------------------------------- */

function cmdConnect(command: 'connect' | 'disconnect', args: string[], io: CliIO): number {
  const connect = command === 'connect';
  const usage = connect
    ? `Usage: ctxra connect claude [options]

Adds the proxy address and one hook to the Claude Code user settings, after a backup. The hook stops a
prompt with a message when the proxy is off; without it Claude Code would hang.
Undo with: ctxra disconnect claude

Options:
  --config <path>     Config file with the proxy port (default .ctxra/config.json)
  -h, --help          Show this help
`
    : `Usage: ctxra disconnect claude

Puts the Claude Code user settings back as they were before "ctxra connect claude". If you changed them
since, only the proxy address and the hook are removed.

Options:
  -h, --help          Show this help
`;
  const help = { help: { type: 'boolean', short: 'h' } } as const;
  const parsed = parseOptions(args, connect ? { config: { type: 'string' }, ...help } : help, usage, io);
  if (!parsed) return 1;
  if (parsed.values.help === true) {
    io.stdout(usage);
    return 0;
  }
  if (parsed.positionals.length !== 1 || parsed.positionals[0] !== 'claude') {
    io.stderr(usage);
    return 1;
  }
  const configDir = claudeConfigDir(io.env);
  try {
    if (!connect) {
      const { file, result, backup } = disconnectClaude(configDir);
      const text = {
        'not-connected': `Claude Code is not connected to Ctxra. Nothing was changed.`,
        restored: `Disconnected. ${file} is back to what it was.`,
        removed: `Disconnected. ${file} changed after connecting, so only the proxy address and the hook were removed.`,
      }[result];
      io.stdout(`${text}\n`);
      if (backup !== null) io.stdout(`The copy from before connecting is still there: ${backup}\n`);
      if (result !== 'not-connected') io.stdout('Restart open Claude Code sessions.\n');
      return 0;
    }
    const loaded = loadConfigOrReport(io, strOpt(parsed.values, 'config'));
    if (!loaded) return 1;
    const { config } = loaded;
    const url = localProxyUrl(config.proxy.host, config.proxy.port);
    if (url === null) throw new ConnectError('proxy.host is not an address of this computer (127.0.0.1 or localhost).');
    const warning = capWarning(config, auditClaudeLogs(config, configDir, io.now()));
    const { file, changed, backup } = connectClaude(configDir, url, io.env, io.now());
    if (!changed) {
      io.stdout(`Claude Code is already connected to ${url}. Nothing was changed.\n`);
      return 0;
    }
    io.stdout(
      [
        ...warning,
        `Connected Claude Code to ${url}`,
        '',
        `Changed ${file}`,
        `  + env.ANTHROPIC_BASE_URL = ${url}`,
        '  + a UserPromptSubmit hook that stops with a message when the proxy is off',
        `Backup: ${backup ?? 'none, there was no settings file'}`,
        '',
        'Claude Code turns Remote Control off while it uses another address.',
        '',
        'Next: ctxra proxy (keep it running), then start a new Claude Code session',
        'Undo: ctxra disconnect claude',
        '',
      ].join('\n'),
    );
    return 0;
  } catch (error) {
    const reason = error instanceof Error ? error.message : String(error);
    io.stderr(`Nothing was changed. ${reason}\n`);
    return 1;
  }
}

/* -------------------------------------------------------------------------- */
/*                                    proxy                                   */
/* -------------------------------------------------------------------------- */

async function cmdProxy(args: string[], io: CliIO): Promise<number> {
  const usage = `Usage: ctxra proxy [options]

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
  -h, --help            Show this help
`;
  const parsed = parseOptions(
    args,
    {
      port: { type: 'string' },
      host: { type: 'string' },
      upstream: { type: 'string' },
      'data-dir': { type: 'string' },
      config: { type: 'string' },
      'daily-usd': { type: 'string' },
      'monthly-usd': { type: 'string' },
      'daily-tokens': { type: 'string' },
      'monthly-tokens': { type: 'string' },
      'warn-ratio': { type: 'string' },
      'auto-handoff': { type: 'boolean' },
      quiet: { type: 'boolean' },
      help: { type: 'boolean', short: 'h' },
    },
    usage,
    io,
  );
  if (!parsed) return 1;
  if (parsed.values.help === true) {
    io.stdout(usage);
    return 0;
  }

  const errors: string[] = [];
  const overrides: ConfigOverrides = { proxy: {}, budgets: {} };
  const port = numOpt(parsed.values, 'port', errors);
  if (port !== undefined) overrides.proxy!.port = port;
  const host = strOpt(parsed.values, 'host');
  if (host !== undefined) overrides.proxy!.host = host;
  const upstream = strOpt(parsed.values, 'upstream');
  if (upstream !== undefined) overrides.proxy!.upstreamUrl = upstream;
  const dailyUsd = numOpt(parsed.values, 'daily-usd', errors);
  if (dailyUsd !== undefined) overrides.budgets!.dailyUsd = dailyUsd;
  const monthlyUsd = numOpt(parsed.values, 'monthly-usd', errors);
  if (monthlyUsd !== undefined) overrides.budgets!.monthlyUsd = monthlyUsd;
  const dailyTokens = numOpt(parsed.values, 'daily-tokens', errors);
  if (dailyTokens !== undefined) overrides.budgets!.dailyTokens = dailyTokens;
  const monthlyTokens = numOpt(parsed.values, 'monthly-tokens', errors);
  if (monthlyTokens !== undefined) overrides.budgets!.monthlyTokens = monthlyTokens;
  const warnRatio = numOpt(parsed.values, 'warn-ratio', errors);
  if (warnRatio !== undefined) overrides.budgets!.warnRatio = warnRatio;
  if (parsed.values['auto-handoff'] === true) overrides.idleGuard = { enabled: true, autoHandoff: true };
  if (errors.length > 0) {
    io.stderr(`${errors.join('\n')}\n\n${usage}`);
    return 1;
  }

  const loaded = loadConfigOrReport(io, strOpt(parsed.values, 'config'), overrides);
  if (!loaded) return 1;
  const config = loaded.config;
  if (loaded.unknownSettings.length > 0) {
    io.stderr(
      `Warning: ${displayPath(io.cwd, loaded.configPath)} has names Ctxra does not know, so they do nothing: ${loaded.unknownSettings.join(', ')}\n`,
    );
  }

  const logger =
    parsed.values.quiet === true
      ? undefined
      : (event: ProxyLogEvent): void => {
          io.stderr(`${formatLogEvent(event)}\n`);
        };

  let running: RunningProxy;
  try {
    running = await startProxyServer({
      config,
      cwd: io.cwd,
      dataDir: strOpt(parsed.values, 'data-dir'),
      logger,
      now: io.now,
      claudeDir: claudeConfigDir(io.env),
    });
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    io.stderr(
      message.includes('EADDRINUSE')
        ? `Port ${config.proxy.port} is already in use. Pick another with --port <n>.\n`
        : `Could not start the proxy: ${message}\n`,
    );
    return 1;
  }

  const budgets = config.budgets;
  const loop = config.loopGuard;
  const upstreamDisplay = config.proxy.upstreamUrl.replace(/\/+$/, '');
  io.stdout(
    [
      `ctxra proxy v${CTXRA_VERSION}`,
      `  listening   ${running.url}`,
      `  upstream    ${upstreamDisplay}`,
      `  ledger      ${running.engine.ledgerPath}`,
      `  budgets     day ${fmtUsd(budgets.dailyUsd)} / ${fmtTokens(budgets.dailyTokens)} tok · month ${fmtUsd(budgets.monthlyUsd)} / ${fmtTokens(budgets.monthlyTokens)} tok · warn at ${Math.round(budgets.warnRatio * 100)}%`,
      loop.enabled
        ? `  loop guard  ${loop.repeatThreshold} repeats → warn · ${loop.blockThreshold} → block (window ${Math.round(loop.ttlMs / 60_000)}m)`
        : '  loop guard  disabled',
      config.idleGuard.enabled
        ? `  idle guard  prompt cache expired and ${fmtUsd(config.idleGuard.minExtraUsd)}+ extra → ${config.idleGuard.autoHandoff ? 'pause once with a handoff packet ready' : config.idleGuard.pauseOnExpired ? 'pause once' : 'warn'}`
        : '  idle guard  disabled',
      `  secrets     ${config.secretGuard.mode === 'off' ? 'not checked' : `${config.secretGuard.mode} when a request contains a credential`}`,
      '',
      'Point your agent at the proxy:',
      `  export ANTHROPIC_BASE_URL=${running.url}`,
      `  export OPENAI_BASE_URL=${running.url}/v1   # when started with --upstream https://api.openai.com`,
      '',
      'Press Ctrl+C to stop.',
      '',
    ].join('\n'),
  );

  await new Promise<void>((resolve) => {
    const stop = (): void => {
      io.stdout('\nstopping…\n');
      running.close().then(
        () => resolve(),
        () => resolve(),
      );
    };
    process.once('SIGINT', stop);
    process.once('SIGTERM', stop);
  });
  return 0;
}

/* -------------------------------------------------------------------------- */
/*                                   metrics                                  */
/* -------------------------------------------------------------------------- */

const MAX_SESSIONS_SHOWN = 5;

export function formatMetricsReport(
  snap: FinOpsSnapshot,
  opts: { source: 'proxy' | 'ledger'; endpoint: string },
): string {
  const lines: string[] = [];
  const usage = snap.budget.usage;
  const caps = snap.budget.caps;

  lines.push(
    opts.source === 'proxy'
      ? `Ctxra metrics · live proxy ${opts.endpoint}`
      : `Ctxra metrics · local ledger (proxy not reachable at ${opts.endpoint})`,
  );
  lines.push('');
  lines.push(
    `  Requests      ${snap.requestStats.total} total · ${snap.requestStats.completed} completed · ${snap.requestStats.blocked} blocked · ${snap.requestStats.warned} warned · ${snap.requestStats.errors} errors`,
  );
  lines.push(
    `  Tokens        ${fmtTokens(snap.tokens.total)} (input ${fmtTokens(snap.tokens.input)} · output ${fmtTokens(snap.tokens.output)} · cache read ${fmtTokens(snap.tokens.cacheRead)} · cache write ${fmtTokens(snap.tokens.cacheCreation)})`,
  );
  lines.push(`  Spend (est.)  ${fmtUsd(snap.costUsd)}`);
  lines.push('');

  const status =
    snap.budget.action === 'allow' ? 'allow' : snap.budget.action === 'warn' ? 'warn — approaching a cap' : 'block — cap reached';
  lines.push(`  Budget        ${status}`);
  lines.push(
    `    day   ${usage.dayKey}   ${fmtUsd(usage.dayCostUsd)} / ${fmtUsd(caps.dailyUsd)} (${fmtPct(snap.budget.ratios.dailyUsd)}) · ${fmtTokens(usage.dayTokens)} / ${fmtTokens(caps.dailyTokens)} tok (${fmtPct(snap.budget.ratios.dailyTokens)})`,
  );
  lines.push(
    `    month ${usage.monthKey}   ${fmtUsd(usage.monthCostUsd)} / ${fmtUsd(caps.monthlyUsd)} (${fmtPct(snap.budget.ratios.monthlyUsd)}) · ${fmtTokens(usage.monthTokens)} / ${fmtTokens(caps.monthlyTokens)} tok (${fmtPct(snap.budget.ratios.monthlyTokens)})`,
  );
  for (const reason of snap.budget.reasons) lines.push(`    · ${reason.action}: ${reason.message}`);
  lines.push('');

  const cacheBits: string[] = [];
  if (snap.cache.hitRatio !== null) {
    cacheBits.push(`reported ${fmtPct(snap.cache.hitRatio)} (read ${fmtTokens(snap.cache.readTokens)} · write ${fmtTokens(snap.cache.creationTokens)})`);
  }
  cacheBits.push(`estimated ${fmtPct(snap.cache.estimatedHitRatio)} from repeated prefixes`);
  lines.push(`  Cache         ${cacheBits.join(' · ')}`);
  lines.push(
    `  Duplication   ${fmtTokens(snap.duplicateContext.duplicateTokens)} prefix tokens resent in ${snap.duplicateContext.repeatedRequests} request(s) (${fmtPct(snap.duplicateContext.duplicateRatio)} of ${fmtTokens(snap.duplicateContext.prefixTokens)} prefix tokens)`,
  );
  lines.push(`  Loop guard    ${snap.loops.detected} detected · ${snap.loops.warned} warned · ${snap.loops.blocked} blocked`);
  // An older proxy does not report expired caches.
  if (snap.idle) {
    lines.push(`  Idle cache    ${snap.idle.warned} continued after expiry (about ${fmtUsd(snap.idle.extraUsd)} extra) · ${snap.idle.paused} paused`);
    for (const s of snap.idle.sessions.slice(0, MAX_SESSIONS_SHOWN)) {
      const state = s.expiresInMinutes > 0 ? `cache expires in ${s.expiresInMinutes} min` : 'cache expired';
      lines.push(`    ${s.sessionId.padEnd(36)} ${state} · continuing ${s.expiresInMinutes > 0 ? 'later ' : ''}costs about ${fmtUsd(s.extraUsd)} extra`);
    }
    if (snap.idle.sessions.length > 0) lines.push(`    → start a new session from a handoff packet instead, in the project folder: ${newSessionCommand('<id>')}`);
  }
  lines.push('');

  const models = Object.entries(snap.byModel).sort((a, b) => b[1].costUsd - a[1].costUsd);
  if (models.length > 0) {
    lines.push('  By model');
    for (const [model, usageByModel] of models) {
      lines.push(
        `    ${model.padEnd(24)} ${usageByModel.requests} req · ${fmtTokens(usageByModel.tokens)} tok · ${fmtUsd(usageByModel.costUsd)}`,
      );
    }
    lines.push('');
  }
  // An older proxy does not report sessions.
  const sessions = Object.entries(snap.bySession ?? {}).sort((a, b) => (a[1].lastAt < b[1].lastAt ? 1 : a[1].lastAt > b[1].lastAt ? -1 : 0));
  if (sessions.length > 0) {
    lines.push('  By session (latest first)');
    for (const [id, session] of sessions.slice(0, MAX_SESSIONS_SHOWN)) {
      lines.push(`    ${id.padEnd(36)} ${session.requests} req · ${fmtTokens(session.tokens)} tok · ${fmtUsd(session.costUsd)}`);
      const subagents = Object.entries(session.agents).filter(([agent]) => agent !== MAIN_AGENT);
      if (subagents.length > 0) {
        const cost = subagents.reduce((sum, [, usage]) => sum + usage.costUsd, 0);
        lines.push(`      of which ${subagents.length} subagent(s): ${fmtUsd(cost)}`);
      }
    }
    if (sessions.length > MAX_SESSIONS_SHOWN) lines.push(`    … ${sessions.length - MAX_SESSIONS_SHOWN} more with --json`);
    lines.push('');
  }
  lines.push(`  Pricing       ${snap.pricing.note}`);
  return `${lines.join('\n')}\n`;
}

async function cmdMetrics(args: string[], io: CliIO): Promise<number> {
  const usage = `Usage: ctxra metrics [options]

Options:
  --url <url>         Running proxy URL (default: http://<proxy.host>:<proxy.port>)
  --json              Print the raw snapshot JSON
  --prometheus        Print Prometheus text exposition
  --timeout <ms>      How long to wait for the live proxy (default 1500)
  --config <path>     Config file (default .ctxra/config.json)
  --data-dir <dir>    Ledger directory for the offline fallback (default .ctxra)
  -h, --help          Show this help
`;
  const parsed = parseOptions(
    args,
    {
      url: { type: 'string' },
      json: { type: 'boolean' },
      prometheus: { type: 'boolean' },
      timeout: { type: 'string' },
      config: { type: 'string' },
      'data-dir': { type: 'string' },
      help: { type: 'boolean', short: 'h' },
    },
    usage,
    io,
  );
  if (!parsed) return 1;
  if (parsed.values.help === true) {
    io.stdout(usage);
    return 0;
  }

  const loaded = loadConfigOrReport(io, strOpt(parsed.values, 'config'));
  if (!loaded) return 1;
  const config = loaded.config;

  const errors: string[] = [];
  const timeoutMs = numOpt(parsed.values, 'timeout', errors) ?? 1500;
  if (errors.length > 0) {
    io.stderr(`${errors.join('\n')}\n\n${usage}`);
    return 1;
  }

  const host = config.proxy.host === '0.0.0.0' || config.proxy.host === '::' ? '127.0.0.1' : config.proxy.host;
  const endpoint = (strOpt(parsed.values, 'url') ?? `http://${host}:${config.proxy.port}`).replace(/\/+$/, '');
  const wantJson = parsed.values.json === true;
  const wantProm = parsed.values.prometheus === true;

  let snapshot: FinOpsSnapshot | null = null;
  let source: 'proxy' | 'ledger' = 'ledger';

  if (!wantProm) {
    try {
      const response = await fetch(`${endpoint}/metrics`, {
        headers: { accept: 'application/json' },
        signal: AbortSignal.timeout(timeoutMs),
      });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      snapshot = (await response.json()) as FinOpsSnapshot;
      source = 'proxy';
    } catch {
      snapshot = null;
    }
  }

  if (snapshot === null) {
    const engine = new FinOpsEngine({
      config,
      cwd: io.cwd,
      dataDir: strOpt(parsed.values, 'data-dir'),
      persist: false,
      now: io.now,
    });
    snapshot = engine.snapshot();
    source = 'ledger';
  }

  if (wantProm) {
    if (source === 'proxy' || parsed.values['data-dir'] === undefined) {
      try {
        const response = await fetch(`${endpoint}/metrics?format=prometheus`, {
          headers: { accept: 'text/plain' },
          signal: AbortSignal.timeout(timeoutMs),
        });
        if (response.ok) {
          const text = await response.text();
          io.stdout(text.endsWith('\n') ? text : `${text}\n`);
          return 0;
        }
      } catch {
        // fall back to rendering from the local snapshot below
      }
    }
    io.stdout(renderPrometheus(snapshot));
    return 0;
  }

  if (wantJson) {
    io.stdout(`${JSON.stringify({ source, ...snapshot }, null, 2)}\n`);
    return 0;
  }

  io.stdout(formatMetricsReport(snapshot, { source, endpoint }));
  return 0;
}

/* -------------------------------------------------------------------------- */
/*                                   handoff                                  */
/* -------------------------------------------------------------------------- */

async function cmdHandoff(args: string[], io: CliIO): Promise<number> {
  const sub = args[0];
  if (sub === undefined || sub === 'help' || sub === '--help' || sub === '-h') {
    io.stdout(HANDOFF_HELP);
    return 0;
  }
  const rest = args.slice(1);
  switch (sub) {
    case 'create':
      return cmdHandoffCreate(rest, io);
    case 'auto':
      return cmdHandoffCreate(rest, io, true);
    case 'show':
      return cmdHandoffShow(rest, io);
    case 'list':
      return cmdHandoffList(rest, io);
    case 'validate':
      return cmdHandoffValidate(rest, io);
    default:
      io.stderr(`Unknown handoff subcommand: ${sub}\n\n${HANDOFF_HELP}`);
      return 1;
  }
}

function openHandoffStore(io: CliIO, values: OptionValues): HandoffStore | null {
  const loaded = loadConfigOrReport(io, strOpt(values, 'config'));
  if (!loaded) return null;
  const dataDir = path.resolve(io.cwd, strOpt(values, 'data-dir') ?? loaded.config.dataDir);
  return new HandoffStore(path.join(dataDir, 'handoffs.jsonl'));
}

/** `handoff create`, or `handoff auto` when the input is a session log. */
async function cmdHandoffCreate(args: string[], io: CliIO, auto = false): Promise<number> {
  const head = auto
    ? `Usage: ctxra handoff auto [--session <id>] [options]

Options:
  --session <id>       Claude Code session log: latest (default), a session id, or a .jsonl file
  --goal <text>        Replace the goal taken from the log`
    : `Usage: ctxra handoff create (--file <handoff.json> | --goal <text>) [options]

Options:
  --file <path>        JSON input (goal, touchedFiles, decisions, failedAttempts, nextSteps, ...)
  --goal <text>        Quick goal without an input file`;
  const usage = `${head}
  --from <agent>       Sending agent (default: claude-code, or "from" in the input)
  --to <agent>         Receiving agent
  --project <name>     Project label
  --limit <tokens>     Token budget (default ${DEFAULT_HANDOFF_TOKEN_BUDGET})
  --format <md|json>   Output format (default md)
  --allow-over-budget  Save even when the packet exceeds its token budget
  --no-redact          Do not mask secrets in packet text
  --data-dir <dir>     Where handoffs.jsonl lives (default .ctxra)
  --config <path>      Config file (default .ctxra/config.json)
  -h, --help           Show this help
`;
  const parsed = parseOptions(
    args,
    {
      [auto ? 'session' : 'file']: { type: 'string' },
      goal: { type: 'string' },
      from: { type: 'string' },
      to: { type: 'string' },
      project: { type: 'string' },
      limit: { type: 'string' },
      format: { type: 'string' },
      'allow-over-budget': { type: 'boolean' },
      'no-redact': { type: 'boolean' },
      'data-dir': { type: 'string' },
      config: { type: 'string' },
      help: { type: 'boolean', short: 'h' },
    },
    usage,
    io,
  );
  if (!parsed) return 1;
  if (parsed.values.help === true) {
    io.stdout(usage);
    return 0;
  }

  const errors: string[] = [];
  const limitFlag = numOpt(parsed.values, 'limit', errors);
  if (limitFlag !== undefined && (!Number.isFinite(limitFlag) || limitFlag <= 0)) {
    errors.push('--limit must be a positive number');
  }
  const format = strOpt(parsed.values, 'format') ?? 'md';
  if (format !== 'md' && format !== 'json') errors.push('--format must be "md" or "json"');
  if (errors.length > 0) {
    io.stderr(`${errors.join('\n')}\n\n${usage}`);
    return 1;
  }

  const fileFlag = strOpt(parsed.values, 'file');
  const goalFlag = strOpt(parsed.values, 'goal');
  const sessionFlag = auto ? (strOpt(parsed.values, 'session') ?? 'latest') : undefined;
  if (fileFlag === undefined && goalFlag === undefined && sessionFlag === undefined) {
    io.stderr(`Provide --file <handoff.json> or --goal <text>.\n\n${usage}`);
    return 1;
  }

  let inputRecord: Record<string, unknown> = {};
  if (fileFlag !== undefined) {
    const filePath = path.resolve(io.cwd, fileFlag);
    let raw: string;
    try {
      raw = fs.readFileSync(filePath, 'utf8');
    } catch (error) {
      io.stderr(`Cannot read ${fileFlag}: ${error instanceof Error ? error.message : String(error)}\n`);
      return 1;
    }
    let parsedInput: unknown;
    try {
      parsedInput = JSON.parse(raw);
    } catch (error) {
      io.stderr(`Invalid JSON in ${fileFlag}: ${error instanceof Error ? error.message : String(error)}\n`);
      return 1;
    }
    if (!isRecord(parsedInput)) {
      io.stderr(`${fileFlag} must contain a JSON object\n`);
      return 1;
    }
    inputRecord = parsedInput;
  }

  let logPath: string | null = null;
  if (sessionFlag !== undefined) {
    const configDir = claudeConfigDir(io.env);
    let draft: SessionDraft | null;
    try {
      logPath = findClaudeLog(sessionFlag, configDir, io.cwd);
      if (logPath === null) {
        io.stderr(`No Claude Code session log for "${sessionFlag}" (looked in ${configDir}).\n`);
        return 1;
      }
      draft = readClaudeLog(fs.readFileSync(logPath, 'utf8'));
    } catch (error) {
      io.stderr(`Cannot read the session log: ${error instanceof Error ? error.message : String(error)}\n`);
      return 1;
    }
    if (draft === null) {
      io.stderr(`${logPath} has no user request to hand off.\n`);
      return 1;
    }
    inputRecord = { ...draft };
  }

  if (goalFlag !== undefined) inputRecord.goal = goalFlag;
  const fromFlag = strOpt(parsed.values, 'from');
  if (fromFlag !== undefined) inputRecord.from = fromFlag;
  const toFlag = strOpt(parsed.values, 'to');
  if (toFlag !== undefined) inputRecord.to = toFlag;
  const projectFlag = strOpt(parsed.values, 'project');
  if (projectFlag !== undefined) inputRecord.project = projectFlag;

  if (limitFlag !== undefined) inputRecord.tokenBudget = limitFlag;

  if (typeof inputRecord.goal !== 'string' || inputRecord.goal.trim() === '') {
    io.stderr('A non-empty "goal" is required (--goal or "goal" in the input file).\n');
    return 1;
  }

  let findingsSummary = '';
  if (parsed.values['no-redact'] !== true) {
    const guard = createSecretGuard();
    const { value: redacted, findings } = redactDeep(inputRecord, guard);
    inputRecord = redacted;
    guard.clear();
    if (findings.length > 0) {
      const ids = [...new Set(findings.map((finding) => finding.patternId))].join(', ');
      findingsSummary = `masked ${findings.length} potential secret${findings.length === 1 ? '' : 's'} (${ids})\n`;
    }
  }

  if (logPath !== null) {
    const draft = inputRecord as unknown as SessionDraft & Pick<HandoffInput, 'from' | 'to' | 'tokenBudget'>;
    inputRecord = { ...fitSessionDraft(draft, { from: draft.from, to: draft.to, tokenBudget: draft.tokenBudget }) };
  }

  let packet: HandoffPacket;
  try {
    packet = createHandoffPacket(inputRecord as unknown as HandoffInput, { now: io.now() });
  } catch (error) {
    io.stderr(`${error instanceof Error ? error.message : String(error)}\n`);
    return 1;
  }

  const validation = validateHandoffPacket(packet);
  let validationErrors = validation.errors;
  const warnings = [...validation.warnings];
  if (parsed.values['allow-over-budget'] === true) {
    const kept: string[] = [];
    for (const error of validationErrors) {
      if (error.startsWith('token_budget_exceeded')) warnings.push(`over budget (allowed by --allow-over-budget): ${error}`);
      else kept.push(error);
    }
    validationErrors = kept;
  }
  for (const warning of validation.warnings) {
    if (!warnings.includes(warning)) warnings.push(warning);
  }
  if (validationErrors.length > 0) {
    io.stderr(`Invalid handoff packet:\n${validationErrors.map((error) => `  - ${error}`).join('\n')}\n`);
    return 1;
  }

  const store = openHandoffStore(io, parsed.values);
  if (!store) return 1;
  try {
    store.save(packet);
  } catch (error) {
    io.stderr(`${error instanceof Error ? error.message : String(error)}\n`);
    return 1;
  }

  if (logPath !== null) {
    io.stderr(`drafted from ${displayPath(io.cwd, logPath)} without calling a model\n`);
    io.stderr('note: decisions are not in the log; add them yourself before you paste the packet\n');
  }
  if (findingsSummary !== '') io.stderr(findingsSummary);
  for (const warning of [...new Set(warnings)]) io.stderr(`warning: ${warning}\n`);
  io.stderr(`saved ${packet.id} · ${packet.tokenBudget.used}/${packet.tokenBudget.limit} tokens · ${displayPath(io.cwd, store.filePath)}\n`);

  io.stdout(format === 'json' ? handoffToJson(packet) : handoffToMarkdown(packet));
  return 0;
}

function readHandoffFromFile(
  io: CliIO,
  fileFlag: string,
): { ok: true; data: unknown } | { ok: false } {
  const filePath = path.resolve(io.cwd, fileFlag);
  let raw: string;
  try {
    raw = fs.readFileSync(filePath, 'utf8');
  } catch (error) {
    io.stderr(`Cannot read ${fileFlag}: ${error instanceof Error ? error.message : String(error)}\n`);
    return { ok: false };
  }
  try {
    return { ok: true, data: JSON.parse(raw) as unknown };
  } catch (error) {
    io.stderr(`Invalid JSON in ${fileFlag}: ${error instanceof Error ? error.message : String(error)}\n`);
    return { ok: false };
  }
}

async function cmdHandoffShow(args: string[], io: CliIO): Promise<number> {
  const usage = 'Usage: ctxra handoff show [id|latest] [--format md|json] [--out <file>] [--data-dir <dir>]\n';
  const parsed = parseOptions(
    args,
    {
      format: { type: 'string' },
      out: { type: 'string' },
      'data-dir': { type: 'string' },
      config: { type: 'string' },
      help: { type: 'boolean', short: 'h' },
    },
    usage,
    io,
  );
  if (!parsed) return 1;
  if (parsed.values.help === true) {
    io.stdout(usage);
    return 0;
  }
  const format = strOpt(parsed.values, 'format') ?? 'md';
  if (format !== 'md' && format !== 'json') {
    io.stderr(`--format must be "md" or "json"\n${usage}`);
    return 1;
  }

  const store = openHandoffStore(io, parsed.values);
  if (!store) return 1;
  const id = parsed.positionals[0] ?? 'latest';
  const packet = id === 'latest' ? store.latest() : store.get(id);
  if (!packet) {
    io.stderr(
      id === 'latest'
        ? 'No handoff packets yet. Create one with: ctxra handoff create --file handoff.json\n'
        : `No handoff packet with id ${id} in ${displayPath(io.cwd, store.filePath)}\n`,
    );
    return 1;
  }

  const text = format === 'json' ? handoffToJson(packet) : handoffToMarkdown(packet);
  const outFlag = strOpt(parsed.values, 'out');
  if (outFlag !== undefined) {
    const outPath = path.resolve(io.cwd, outFlag);
    fs.mkdirSync(path.dirname(outPath), { recursive: true });
    fs.writeFileSync(outPath, text, 'utf8');
    io.stderr(`wrote ${displayPath(io.cwd, outPath)} (${packet.id})\n`);
  } else {
    io.stdout(text);
  }
  return 0;
}

async function cmdHandoffList(args: string[], io: CliIO): Promise<number> {
  const usage = 'Usage: ctxra handoff list [--limit 20] [--json] [--data-dir <dir>]\n';
  const parsed = parseOptions(
    args,
    {
      limit: { type: 'string' },
      json: { type: 'boolean' },
      'data-dir': { type: 'string' },
      config: { type: 'string' },
      help: { type: 'boolean', short: 'h' },
    },
    usage,
    io,
  );
  if (!parsed) return 1;
  if (parsed.values.help === true) {
    io.stdout(usage);
    return 0;
  }
  const errors: string[] = [];
  const limit = numOpt(parsed.values, 'limit', errors) ?? 20;
  if (errors.length > 0) {
    io.stderr(`${errors.join('\n')}\n\n${usage}`);
    return 1;
  }

  const store = openHandoffStore(io, parsed.values);
  if (!store) return 1;
  const packets = store.list(limit);
  if (parsed.values.json === true) {
    io.stdout(`${JSON.stringify(packets, null, 2)}\n`);
    return 0;
  }
  if (packets.length === 0) {
    io.stdout('No handoff packets yet. Create one with: ctxra handoff create --file handoff.json\n');
    return 0;
  }

  const rows = packets.map((packet) => {
    const route = packet.to ? `${packet.from}→${packet.to}` : packet.from;
    const goal = packet.goal.replace(/\s+/g, ' ');
    return [
      packet.id.padEnd(20),
      packet.createdAt.slice(0, 16).replace('T', ' ').padEnd(18),
      route.padEnd(22),
      `${packet.tokenBudget.used}/${packet.tokenBudget.limit}`.padEnd(10),
      goal.length > 48 ? `${goal.slice(0, 45)}…` : goal,
    ].join(' ');
  });
  io.stdout(`${['ID'.padEnd(20), 'CREATED (UTC)'.padEnd(18), 'ROUTE'.padEnd(22), 'TOKENS'.padEnd(10), 'GOAL'].join(' ')}\n`);
  io.stdout(`${rows.join('\n')}\n`);
  return 0;
}

async function cmdHandoffValidate(args: string[], io: CliIO): Promise<number> {
  const usage = 'Usage: ctxra handoff validate <file> [--json]\n';
  const parsed = parseOptions(
    args,
    { file: { type: 'string' }, json: { type: 'boolean' }, help: { type: 'boolean', short: 'h' } },
    usage,
    io,
  );
  if (!parsed) return 1;
  if (parsed.values.help === true) {
    io.stdout(usage);
    return 0;
  }
  const fileFlag = parsed.positionals[0] ?? strOpt(parsed.values, 'file');
  if (fileFlag === undefined) {
    io.stderr(`Provide a packet JSON file.\n${usage}`);
    return 1;
  }
  const read = readHandoffFromFile(io, fileFlag);
  if (!read.ok) return 1;

  const result = validateHandoffPacket(read.data);
  if (parsed.values.json === true) {
    io.stdout(`${JSON.stringify(result, null, 2)}\n`);
    return result.valid ? 0 : 1;
  }

  const record = isRecord(read.data) ? read.data : {};
  const id = typeof record.id === 'string' ? record.id : '(no id)';
  if (result.valid) {
    io.stdout(`valid · ${id} · ~${result.estimatedTokens ?? 0} tokens\n`);
  } else {
    io.stderr(`invalid · ${id}\n${result.errors.map((error) => `  - ${error}`).join('\n')}\n`);
  }
  for (const warning of result.warnings) io.stderr(`warning: ${warning}\n`);
  return result.valid ? 0 : 1;
}

/* -------------------------------------------------------------------------- */
/*                                    main                                    */
/* -------------------------------------------------------------------------- */

export async function runCli(argv: string[], io: Partial<CliIO> = {}): Promise<number> {
  const full: CliIO = { ...defaultIO(), ...io };
  const [command, ...rest] = argv;

  switch (command) {
    case undefined:
    case 'help':
    case '--help':
    case '-h':
      full.stdout(HELP_TEXT);
      return 0;
    case 'version':
    case '--version':
    case '-v':
      full.stdout(`${CTXRA_VERSION}\n`);
      return 0;
    case 'init':
      return cmdInit(rest, full);
    case 'audit':
      return cmdAudit(rest, full);
    case 'connect':
    case 'disconnect':
      return cmdConnect(command, rest, full);
    case 'proxy':
      return cmdProxy(rest, full);
    case 'metrics':
      return cmdMetrics(rest, full);
    case 'handoff':
      return cmdHandoff(rest, full);
    default:
      full.stderr(`Unknown command: ${command}\n\n`);
      full.stdout(HELP_TEXT);
      return 1;
  }
}

function isEntrypoint(): boolean {
  const argv1 = process.argv[1];
  if (argv1 === undefined) return false;
  try {
    return fs.realpathSync(argv1) === fs.realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return path.resolve(argv1) === fileURLToPath(import.meta.url);
  }
}

if (isEntrypoint()) {
  runCli(process.argv.slice(2)).then(
    (code) => {
      process.exitCode = code;
    },
    (error: unknown) => {
      process.stderr.write(`${error instanceof Error ? (error.stack ?? error.message) : String(error)}\n`);
      process.exitCode = 1;
    },
  );
}
