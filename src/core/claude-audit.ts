import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
import { resolvePrice, type BudgetCaps, type CtxraConfig } from './config.js';
import { computeCostUsd, dayKeyOf, normalizeUsage, type NormalizedUsage } from './finops.js';
import { isRecord } from './tokens.js';

export const AUDIT_DAYS = 30;
const DAY_MS = 86_400_000;
const CACHE_TTL_MS = 60 * 60_000; // the longest prompt-cache lifetime
const MIN_REWRITE_TOKENS = 2_000; // smaller gaps are ordinary cache-block rounding

/** Where Claude Code keeps its settings and session logs. */
export function claudeConfigDir(env: NodeJS.ProcessEnv): string {
  return env.CLAUDE_CONFIG_DIR || path.join(env.HOME || os.homedir(), '.claude');
}

/** What Claude Code on this computer sends its requests to. */
export type BaseUrlState = 'default' | 'proxy' | 'other' | 'unreadable';

export interface ClaudeInstall {
  found: boolean;
  version: string | null;
  baseUrl: BaseUrlState;
}

function claudeVersion(env: NodeJS.ProcessEnv): Pick<ClaudeInstall, 'found' | 'version'> {
  const file = (env.PATH ?? '')
    .split(path.delimiter)
    .filter(Boolean)
    .map((dir) => path.join(dir, 'claude'))
    .find((candidate) => fs.existsSync(candidate));
  if (file === undefined) return { found: false, version: null };
  const { stdout } = spawnSync(file, ['--version'], { env, encoding: 'utf8', timeout: 3000, stdio: ['ignore', 'pipe', 'ignore'] });
  return { found: true, version: /\d+\.\d+\.\d+/.exec(stdout ?? '')?.[0] ?? null };
}

const comparable = (url: string): string => url.replace('//localhost', '//127.0.0.1').replace(/\/+$/, '');

export function detectClaude(env: NodeJS.ProcessEnv, proxyUrl: string): ClaudeInstall {
  let url = env.ANTHROPIC_BASE_URL;
  let baseUrl: BaseUrlState | null = null;
  try {
    const settings: unknown = JSON.parse(fs.readFileSync(path.join(claudeConfigDir(env), 'settings.json'), 'utf8'));
    // The settings file wins over the shell.
    if (isRecord(settings) && isRecord(settings.env) && typeof settings.env.ANTHROPIC_BASE_URL === 'string') {
      url = settings.env.ANTHROPIC_BASE_URL;
    }
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== 'ENOENT') baseUrl = 'unreadable';
  }
  baseUrl ??= !url ? 'default' : comparable(url) === comparable(proxyUrl) ? 'proxy' : 'other';
  return { ...claudeVersion(env), baseUrl };
}

/** Totals only: no prompt, path or session id leaves this function. */
export interface LogAudit {
  logFiles: number;
  sessions: number;
  responses: number;
  costUsd: number;
  cacheHitRatio: number;
  /** Times a session wrote its old context to the cache again after 60+ idle minutes. */
  idleRewrites: number;
  /** What those rewrites cost more than reading the context from a live cache. */
  idleExtraUsd: number;
  activeDays: number;
  /** Days whose usage was above a daily cap in the config. */
  daysOverCap: number;
  /** Tokens as the caps count them: without cache reads. */
  cappedTokens: number;
  peakDayUsd: number;
  peakDayTokens: number;
}

export type Caps = Omit<BudgetCaps, 'warnRatio'>;

/** Usage plus 25%, rounded up to two or three digits: the busiest day then sits at the default warning line. */
function withRoom(used: number): number {
  const target = used * 1.25;
  let step = 1;
  while (target / step >= 100) step *= 10;
  return Math.ceil(target / step) * step;
}

/** Caps that would have let the last 30 days through, or null when the current ones do. Never lowers a cap. */
export function suggestCaps(caps: Caps, logs: LogAudit): Caps | null {
  const fit = (cap: number, used: number): number => (used > cap ? withRoom(used) : cap);
  const suggested: Caps = {
    dailyTokens: fit(caps.dailyTokens, logs.peakDayTokens),
    monthlyTokens: fit(caps.monthlyTokens, logs.cappedTokens),
    dailyUsd: fit(caps.dailyUsd, logs.peakDayUsd),
    monthlyUsd: fit(caps.monthlyUsd, logs.costUsd),
  };
  return (Object.keys(suggested) as Array<keyof Caps>).some((key) => suggested[key] !== caps[key]) ? suggested : null;
}

interface LoggedResponse {
  at: number;
  session: string;
  model: string;
  usage: NormalizedUsage;
}

const NO_TOKENS = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheCreationTokens: 0 };
const promptOf = (u: NormalizedUsage): number => u.inputTokens + u.cacheReadTokens + u.cacheCreationTokens;

function recentLogs(dir: string, since: number): string[] {
  if (!fs.existsSync(dir)) return [];
  return fs
    .readdirSync(dir, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith('.jsonl'))
    .map((entry) => path.join(entry.parentPath, entry.name))
    .filter((file) => fs.statSync(file).mtimeMs >= since)
    .sort();
}

/** Adds up the Claude Code session logs of the last 30 days. Calls no API.
 *
 * The window ends at `now` to the millisecond, so a later run can show a little less: every response
 * that has become older than 30 days leaves the total. The same logs and the same `now` always give
 * the same total, and a response that is in the logs many times is counted once. */
export function auditClaudeLogs(config: CtxraConfig, configDir: string, now: number): LogAudit {
  const since = now - AUDIT_DAYS * DAY_MS;
  const files = recentLogs(path.join(configDir, 'projects'), since);
  const responses = new Map<string, LoggedResponse>(); // the log repeats a response per content block
  const timelines: Array<Array<{ id: string; copied: boolean } | null>> = []; // null: the context was compacted

  for (const file of files) {
    const timeline: (typeof timelines)[number] = [];
    const inThisLog = new Set<string>();
    timelines.push(timeline);
    for (const line of fs.readFileSync(file, 'utf8').split('\n')) {
      if (!line.includes('"assistant"') && !line.includes('"compact_boundary"')) continue;
      let row: unknown;
      try {
        row = JSON.parse(line);
      } catch {
        continue; // a torn line
      }
      if (!isRecord(row)) continue;
      if (row.type === 'system' && row.subtype === 'compact_boundary') timeline.push(null);
      if (row.type !== 'assistant' || !isRecord(row.message)) continue;
      const { id, model, usage } = row.message;
      const at = Date.parse(String(row.timestamp));
      if (typeof id !== 'string' || typeof model !== 'string' || model === '<synthetic>' || !isRecord(usage) || Number.isNaN(at)) continue;
      const known = responses.get(id);
      const tokens = normalizeUsage(usage);
      if (!inThisLog.has(id)) {
        inThisLog.add(id);
        timeline.push({ id, copied: known !== undefined }); // a resumed session copies its history
      }
      // Later copies of a response carry the final output count.
      if (known === undefined) responses.set(id, { at, session: String(row.sessionId), model, usage: tokens });
      else if (tokens.outputTokens > known.usage.outputTokens) Object.assign(known, { model, usage: tokens });
    }
  }

  const audit: LogAudit = { logFiles: files.length, sessions: 0, responses: 0, costUsd: 0, cacheHitRatio: 0, idleRewrites: 0, idleExtraUsd: 0, activeDays: 0, daysOverCap: 0, cappedTokens: 0, peakDayUsd: 0, peakDayTokens: 0 };
  const days = new Map<string, { usd: number; tokens: number }>();
  const sessions = new Set<string>();
  let read = 0;
  let prompt = 0;
  for (const { at, session, model, usage } of responses.values()) {
    if (at < since || at > now) continue;
    sessions.add(session);
    audit.responses += 1;
    const usd = computeCostUsd(resolvePrice(config, model).price, usage);
    const tokens = usage.inputTokens + usage.cacheCreationTokens + usage.outputTokens;
    audit.costUsd += usd;
    audit.cappedTokens += tokens;
    const day = days.get(dayKeyOf(at)) ?? { usd: 0, tokens: 0 };
    days.set(dayKeyOf(at), { usd: day.usd + usd, tokens: day.tokens + tokens });
    read += usage.cacheReadTokens;
    prompt += promptOf(usage);
  }
  audit.sessions = sessions.size;
  audit.activeDays = days.size;
  audit.peakDayUsd = Math.max(0, ...[...days.values()].map((day) => day.usd));
  audit.peakDayTokens = Math.max(0, ...[...days.values()].map((day) => day.tokens));
  audit.daysOverCap = [...days.values()].filter((day) => day.usd > config.budgets.dailyUsd || day.tokens > config.budgets.dailyTokens).length;
  audit.cacheHitRatio = read / Math.max(1, prompt);

  for (const timeline of timelines) {
    let previous: LoggedResponse | null = null;
    for (const event of timeline) {
      const current: LoggedResponse | null = event === null ? null : responses.get(event.id)!;
      if (previous && current && !event!.copied && current.at >= since && current.at <= now && current.at - previous.at > CACHE_TTL_MS) {
        const u = current.usage;
        const tokens = Math.min(u.cacheCreationTokens, Math.max(0, promptOf(previous.usage) - u.cacheReadTokens));
        if (tokens >= MIN_REWRITE_TOKENS) {
          const { price } = resolvePrice(config, current.model);
          const written1h = Math.round((tokens * u.cacheCreation1hTokens) / u.cacheCreationTokens);
          audit.idleRewrites += 1;
          audit.idleExtraUsd +=
            computeCostUsd(price, { ...NO_TOKENS, cacheCreationTokens: tokens, cacheCreation1hTokens: written1h }) -
            computeCostUsd(price, { ...NO_TOKENS, cacheReadTokens: tokens });
        }
      }
      previous = current;
    }
  }
  return audit;
}
