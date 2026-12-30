import fs from 'node:fs';
import path from 'node:path';
import { isRecord } from './tokens.js';

export const CTXRA_VERSION = '0.1.0';
export const CONFIG_VERSION = 1;

export const PRICING_NOTE =
  'Default prices are estimates in USD per 1M tokens — override them under "prices" in .ctxra/config.json.';

/** USD per 1M tokens. Every number here is an estimate the user can override. */
export interface ModelPrice {
  inputPerMTok: number;
  outputPerMTok: number;
  cacheReadPerMTok: number;
  cacheWritePerMTok: number;
}

export interface ProxySettings {
  host: string;
  port: number;
  upstreamUrl: string;
  timeoutMs: number;
}

export interface BudgetCaps {
  dailyTokens: number;
  monthlyTokens: number;
  dailyUsd: number;
  monthlyUsd: number;
  /** Fraction of a cap at which the verdict becomes `warn` (0–1). Reaching the cap becomes `block`. */
  warnRatio: number;
}

export interface LoopGuardSettings {
  enabled: boolean;
  /** How many recent requests are kept in the loop window. */
  windowSize: number;
  /** Entries older than this (ms) leave the loop window. */
  ttlMs: number;
  /** Repeats of the same request / tool call that trigger `warn`. */
  repeatThreshold: number;
  /** Repeats that trigger `block`. */
  blockThreshold: number;
  /** Last-message texts shorter than this are not treated as a tool-call step (e.g. "continue"). */
  minStepChars: number;
}

export interface CtxraConfig {
  version: number;
  /** Directory (relative to the working dir, or absolute) holding usage.jsonl and handoffs.jsonl. */
  dataDir: string;
  proxy: ProxySettings;
  budgets: BudgetCaps;
  loopGuard: LoopGuardSettings;
  /** Model price table keyed by model id or longest-prefix key; `default` is the fallback. */
  prices: Record<string, ModelPrice>;
}

export interface ConfigOverrides {
  dataDir?: string;
  proxy?: Partial<ProxySettings>;
  budgets?: Partial<BudgetCaps>;
  loopGuard?: Partial<LoopGuardSettings>;
  prices?: Record<string, Partial<ModelPrice>>;
}

export interface LoadConfigOptions {
  cwd?: string;
  configPath?: string;
  env?: NodeJS.ProcessEnv;
  overrides?: ConfigOverrides;
}

export interface LoadedConfig {
  config: CtxraConfig;
  configPath: string;
  fileExists: boolean;
}

export function defaultConfig(): CtxraConfig {
  return {
    version: CONFIG_VERSION,
    dataDir: '.ctxra',
    proxy: {
      host: '127.0.0.1',
      port: 8787,
      upstreamUrl: 'https://api.anthropic.com',
      timeoutMs: 120_000,
    },
    budgets: {
      dailyTokens: 2_000_000,
      monthlyTokens: 40_000_000,
      dailyUsd: 25,
      monthlyUsd: 400,
      warnRatio: 0.8,
    },
    loopGuard: {
      enabled: true,
      windowSize: 64,
      ttlMs: 10 * 60_000,
      repeatThreshold: 3,
      blockThreshold: 5,
      minStepChars: 24,
    },
    prices: {
      'claude-opus-4-5': { inputPerMTok: 5, outputPerMTok: 25, cacheReadPerMTok: 0.5, cacheWritePerMTok: 6.25 },
      'claude-opus-4-1': { inputPerMTok: 15, outputPerMTok: 75, cacheReadPerMTok: 1.5, cacheWritePerMTok: 18.75 },
      'claude-opus-4': { inputPerMTok: 15, outputPerMTok: 75, cacheReadPerMTok: 1.5, cacheWritePerMTok: 18.75 },
      'claude-sonnet-4-5': { inputPerMTok: 3, outputPerMTok: 15, cacheReadPerMTok: 0.3, cacheWritePerMTok: 3.75 },
      'claude-sonnet-4': { inputPerMTok: 3, outputPerMTok: 15, cacheReadPerMTok: 0.3, cacheWritePerMTok: 3.75 },
      'claude-haiku-4-5': { inputPerMTok: 1, outputPerMTok: 5, cacheReadPerMTok: 0.1, cacheWritePerMTok: 1.25 },
      'gpt-5-codex': { inputPerMTok: 1.25, outputPerMTok: 10, cacheReadPerMTok: 0.125, cacheWritePerMTok: 1.25 },
      'gpt-5-mini': { inputPerMTok: 0.25, outputPerMTok: 2, cacheReadPerMTok: 0.025, cacheWritePerMTok: 0.25 },
      'gpt-5': { inputPerMTok: 1.25, outputPerMTok: 10, cacheReadPerMTok: 0.125, cacheWritePerMTok: 1.25 },
      'gpt-4.1': { inputPerMTok: 2, outputPerMTok: 8, cacheReadPerMTok: 0.5, cacheWritePerMTok: 2 },
      'o3': { inputPerMTok: 2, outputPerMTok: 8, cacheReadPerMTok: 0.5, cacheWritePerMTok: 2 },
      'gemini-2.5-pro': { inputPerMTok: 1.25, outputPerMTok: 10, cacheReadPerMTok: 0.3125, cacheWritePerMTok: 1.25 },
      'gemini-2.5-flash': { inputPerMTok: 0.3, outputPerMTok: 2.5, cacheReadPerMTok: 0.075, cacheWritePerMTok: 0.3 },
      default: { inputPerMTok: 3, outputPerMTok: 15, cacheReadPerMTok: 0.3, cacheWritePerMTok: 3.75 },
    },
  };
}

export function defaultConfigPath(cwd: string): string {
  return path.join(cwd, '.ctxra', 'config.json');
}

const PRICE_FIELDS: Array<keyof ModelPrice> = [
  'inputPerMTok',
  'outputPerMTok',
  'cacheReadPerMTok',
  'cacheWritePerMTok',
];

interface NumberOpts {
  min?: number;
  max?: number;
  integer?: boolean;
}

function numberField(value: unknown, field: string, opts: NumberOpts = {}): number {
  let n: number;
  if (typeof value === 'number') n = value;
  else if (typeof value === 'string' && value.trim() !== '') n = Number(value);
  else n = Number.NaN;
  if (!Number.isFinite(n)) throw new Error(`${field} must be a finite number`);
  if (opts.integer && !Number.isInteger(n)) throw new Error(`${field} must be an integer`);
  if (opts.min !== undefined && n < opts.min) throw new Error(`${field} must be >= ${opts.min}`);
  if (opts.max !== undefined && n > opts.max) throw new Error(`${field} must be <= ${opts.max}`);
  return n;
}

function stringField(value: unknown, field: string): string {
  if (typeof value !== 'string' || value.trim() === '') throw new Error(`${field} must be a non-empty string`);
  return value.trim();
}

function urlField(value: unknown, field: string): string {
  const raw = stringField(value, field);
  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    throw new Error(`${field} must be a valid URL`);
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    throw new Error(`${field} must use http or https`);
  }
  return raw.replace(/\/+$/, '');
}

/** Merge a partial config (file contents, env-derived patch, or CLI overrides) onto a base config. */
export function mergeConfig(base: CtxraConfig, patch: unknown, source = 'config'): CtxraConfig {
  const out = structuredClone(base);
  if (!isRecord(patch)) return out;

  if (patch.dataDir !== undefined) out.dataDir = stringField(patch.dataDir, `${source}: dataDir`);

  if (patch.proxy !== undefined) {
    if (!isRecord(patch.proxy)) throw new Error(`${source}: proxy must be an object`);
    const p = patch.proxy;
    if (p.host !== undefined) out.proxy.host = stringField(p.host, `${source}: proxy.host`);
    if (p.port !== undefined) {
      out.proxy.port = numberField(p.port, `${source}: proxy.port`, { integer: true, min: 0, max: 65535 });
    }
    if (p.upstreamUrl !== undefined) out.proxy.upstreamUrl = urlField(p.upstreamUrl, `${source}: proxy.upstreamUrl`);
    if (p.timeoutMs !== undefined) out.proxy.timeoutMs = numberField(p.timeoutMs, `${source}: proxy.timeoutMs`, { min: 1 });
  }

  if (patch.budgets !== undefined) {
    if (!isRecord(patch.budgets)) throw new Error(`${source}: budgets must be an object`);
    const b = patch.budgets;
    if (b.dailyTokens !== undefined) out.budgets.dailyTokens = numberField(b.dailyTokens, `${source}: budgets.dailyTokens`, { min: 1 });
    if (b.monthlyTokens !== undefined) out.budgets.monthlyTokens = numberField(b.monthlyTokens, `${source}: budgets.monthlyTokens`, { min: 1 });
    if (b.dailyUsd !== undefined) out.budgets.dailyUsd = numberField(b.dailyUsd, `${source}: budgets.dailyUsd`, { min: 0 });
    if (b.monthlyUsd !== undefined) out.budgets.monthlyUsd = numberField(b.monthlyUsd, `${source}: budgets.monthlyUsd`, { min: 0 });
    if (b.warnRatio !== undefined) out.budgets.warnRatio = numberField(b.warnRatio, `${source}: budgets.warnRatio`, { min: 0, max: 1 });
  }

  if (patch.loopGuard !== undefined) {
    if (!isRecord(patch.loopGuard)) throw new Error(`${source}: loopGuard must be an object`);
    const l = patch.loopGuard;
    if (l.enabled !== undefined) {
      if (typeof l.enabled !== 'boolean') throw new Error(`${source}: loopGuard.enabled must be a boolean`);
      out.loopGuard.enabled = l.enabled;
    }
    if (l.windowSize !== undefined) out.loopGuard.windowSize = numberField(l.windowSize, `${source}: loopGuard.windowSize`, { integer: true, min: 1 });
    if (l.ttlMs !== undefined) out.loopGuard.ttlMs = numberField(l.ttlMs, `${source}: loopGuard.ttlMs`, { min: 1 });
    if (l.repeatThreshold !== undefined) out.loopGuard.repeatThreshold = numberField(l.repeatThreshold, `${source}: loopGuard.repeatThreshold`, { integer: true, min: 1 });
    if (l.blockThreshold !== undefined) out.loopGuard.blockThreshold = numberField(l.blockThreshold, `${source}: loopGuard.blockThreshold`, { integer: true, min: 1 });
    if (l.minStepChars !== undefined) out.loopGuard.minStepChars = numberField(l.minStepChars, `${source}: loopGuard.minStepChars`, { integer: true, min: 0 });
  }

  if (patch.prices !== undefined) {
    if (!isRecord(patch.prices)) throw new Error(`${source}: prices must be an object`);
    for (const [key, value] of Object.entries(patch.prices)) {
      if (!isRecord(value)) throw new Error(`${source}: prices.${key} must be an object`);
      const fallback = out.prices[key] ?? out.prices.default;
      if (!fallback) throw new Error(`${source}: prices.default is missing`);
      const merged: ModelPrice = { ...fallback };
      for (const field of PRICE_FIELDS) {
        const v = value[field];
        if (v !== undefined) merged[field] = numberField(v, `${source}: prices.${key}.${field}`, { min: 0 });
      }
      out.prices[key] = merged;
    }
  }

  return out;
}

function envPatch(env: NodeJS.ProcessEnv): Record<string, unknown> {
  const patch: Record<string, unknown> = {};
  if (env.CTXRA_DATA_DIR) patch.dataDir = env.CTXRA_DATA_DIR;

  const proxy: Record<string, unknown> = {};
  if (env.CTXRA_HOST) proxy.host = env.CTXRA_HOST;
  if (env.CTXRA_PORT) proxy.port = env.CTXRA_PORT;
  if (env.CTXRA_UPSTREAM_URL) proxy.upstreamUrl = env.CTXRA_UPSTREAM_URL;
  if (env.CTXRA_TIMEOUT_MS) proxy.timeoutMs = env.CTXRA_TIMEOUT_MS;
  if (Object.keys(proxy).length > 0) patch.proxy = proxy;

  const budgets: Record<string, unknown> = {};
  if (env.CTXRA_DAILY_TOKENS) budgets.dailyTokens = env.CTXRA_DAILY_TOKENS;
  if (env.CTXRA_MONTHLY_TOKENS) budgets.monthlyTokens = env.CTXRA_MONTHLY_TOKENS;
  if (env.CTXRA_DAILY_USD) budgets.dailyUsd = env.CTXRA_DAILY_USD;
  if (env.CTXRA_MONTHLY_USD) budgets.monthlyUsd = env.CTXRA_MONTHLY_USD;
  if (env.CTXRA_WARN_RATIO) budgets.warnRatio = env.CTXRA_WARN_RATIO;
  if (Object.keys(budgets).length > 0) patch.budgets = budgets;

  return patch;
}

/**
 * Load config with the precedence: defaults < `.ctxra/config.json` < `CTXRA_*` env vars < explicit overrides.
 */
export function loadConfig(options: LoadConfigOptions = {}): LoadedConfig {
  const cwd = options.cwd ?? process.cwd();
  const env = options.env ?? process.env;
  const configPath = options.configPath ? path.resolve(cwd, options.configPath) : defaultConfigPath(cwd);

  let config = defaultConfig();
  let fileExists = false;

  if (fs.existsSync(configPath)) {
    fileExists = true;
    const raw = fs.readFileSync(configPath, 'utf8');
    let parsed: unknown;
    try {
      parsed = JSON.parse(raw);
    } catch (err) {
      throw new Error(`Invalid JSON in ${configPath}: ${err instanceof Error ? err.message : String(err)}`);
    }
    if (!isRecord(parsed)) throw new Error(`Config at ${configPath} must be a JSON object`);
    config = mergeConfig(config, parsed, configPath);
  }

  config = mergeConfig(config, envPatch(env), 'environment');
  if (options.overrides) config = mergeConfig(config, options.overrides, 'CLI flags');

  // A block threshold below the warn threshold would make `warn` unreachable.
  config.loopGuard.blockThreshold = Math.max(config.loopGuard.blockThreshold, config.loopGuard.repeatThreshold);

  return { config, configPath, fileExists };
}

export interface ResolvedPrice {
  model: string;
  /** The key in the price table that matched, or `default`. */
  matched: string;
  price: ModelPrice;
  /** true when the model fell back to `prices.default`. */
  estimated: boolean;
}

/**
 * Resolve a model id against the price table: exact match, then the longest
 * prefix match (so dated snapshots like `claude-sonnet-4-5-20250929` resolve),
 * then `default`.
 */
export function resolvePrice(config: CtxraConfig, model: string): ResolvedPrice {
  const prices = config.prices;
  const exact = prices[model];
  if (exact) return { model, matched: model, price: exact, estimated: false };

  const lower = model.toLowerCase();
  let best: string | null = null;
  for (const key of Object.keys(prices)) {
    if (key === 'default') continue;
    if (lower.startsWith(key.toLowerCase())) {
      if (best === null || key.length > best.length) best = key;
    }
  }
  if (best !== null) {
    const price = prices[best];
    if (price) return { model, matched: best, price, estimated: false };
  }
  const fallback = prices.default ?? defaultConfig().prices.default!;
  return { model, matched: 'default', price: fallback, estimated: true };
}
