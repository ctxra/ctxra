import fs from 'node:fs';
import path from 'node:path';
import { isRecord } from './tokens.js';

export const CTXRA_VERSION = '0.1.5';
export const CONFIG_VERSION = 1;

export const PRICING_NOTE =
  'Default prices are estimates in USD per 1M tokens — override them under "prices" in .ctxra/config.json.';

/** USD per 1M tokens. */
export interface PriceRates {
  inputPerMTok: number;
  outputPerMTok: number;
  cacheReadPerMTok: number;
  cacheWritePerMTok: number;
}

/** Rates for the whole request once its prompt (cached tokens included) is larger than `overPromptTokens`. */
export interface LongContextPrice extends PriceRates {
  overPromptTokens: number;
}

/** Every number here is an estimate the user can override. */
export interface ModelPrice extends PriceRates {
  longContext?: LongContextPrice;
}

/** Shorthand for the table below: input, output, cache read, cache write, then [threshold, ...same four rates]. */
function price(
  input: number,
  output: number,
  cacheRead: number,
  cacheWrite: number,
  long?: [over: number, input: number, output: number, cacheRead: number, cacheWrite: number],
): ModelPrice {
  const row: ModelPrice = { inputPerMTok: input, outputPerMTok: output, cacheReadPerMTok: cacheRead, cacheWritePerMTok: cacheWrite };
  if (long) row.longContext = { overPromptTokens: long[0], ...price(long[1], long[2], long[3], long[4]) };
  return row;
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

export interface IdleGuardSettings {
  enabled: boolean;
  /** `ctxra metrics` lists a session as about to expire once it has been idle this long. */
  warnAfterMinutes: number;
  /** Only speak up when writing the context to the cache again costs at least this much more than reading it. */
  minExtraUsd: number;
  /** Stop the first request after the cache expired once, so the user can hand off instead. Sending again continues. */
  pauseOnExpired: boolean;
  /** Pause like `pauseOnExpired`, with a handoff packet already drafted from the local session log. */
  autoHandoff: boolean;
}

export const SECRET_GUARD_MODES = ['off', 'warn', 'block'] as const;
export type SecretGuardMode = (typeof SECRET_GUARD_MODES)[number];

export interface SecretGuardSettings {
  /** `warn` reports credentials found in requests; `block` also stops requests with a clearly recognizable key. */
  mode: SecretGuardMode;
}

export interface CtxraConfig {
  version: number;
  /** Directory (relative to the working dir, or absolute) holding usage.jsonl and handoffs.jsonl. */
  dataDir: string;
  proxy: ProxySettings;
  budgets: BudgetCaps;
  loopGuard: LoopGuardSettings;
  idleGuard: IdleGuardSettings;
  secretGuard: SecretGuardSettings;
  /** Model price table keyed by model id or longest-prefix key; `default` is the fallback. */
  prices: Record<string, ModelPrice>;
}

export interface ConfigOverrides {
  dataDir?: string;
  proxy?: Partial<ProxySettings>;
  budgets?: Partial<BudgetCaps>;
  loopGuard?: Partial<LoopGuardSettings>;
  idleGuard?: Partial<IdleGuardSettings>;
  secretGuard?: Partial<SecretGuardSettings>;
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
  /** Names in the config file that Ctxra does not know, such as `budgets.dailyUSD`. They have no effect. */
  unknownSettings: string[];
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
    idleGuard: {
      enabled: true,
      warnAfterMinutes: 50,
      minExtraUsd: 1,
      pauseOnExpired: false,
      autoHandoff: false,
    },
    secretGuard: { mode: 'off' },
    // Published standard rates of 2026-12-30: platform.claude.com and developers.openai.com pricing pages.
    prices: {
      'claude-fable-5-2': price(8, 40, 0.2, 10),
      'claude-fable-5-1': price(10, 50, 0.25, 12.5),
      'claude-fable-5': price(10, 50, 1, 12.5),
      'claude-opus-5-6': price(4, 20, 0.2, 5),
      'claude-opus-5-5': price(4, 20, 0.2, 5),
      'claude-opus-5': price(5, 25, 0.5, 6.25),
      'claude-opus-4-8': price(5, 25, 0.5, 6.25),
      'claude-opus-4-7': price(5, 25, 0.5, 6.25),
      'claude-opus-4-6': price(5, 25, 0.5, 6.25),
      'claude-opus-4-5': price(5, 25, 0.5, 6.25),
      'claude-opus-4-1': price(15, 75, 1.5, 18.75),
      'claude-opus-4': price(15, 75, 1.5, 18.75),
      'claude-sonnet-5-6': price(2, 10, 0.1, 2.5),
      'claude-sonnet-5-5': price(2, 10, 0.1, 2.5),
      'claude-sonnet-5': price(2, 10, 0.2, 2.5),
      'claude-sonnet-4-6': price(3, 15, 0.3, 3.75),
      'claude-sonnet-4-5': price(3, 15, 0.3, 3.75),
      'claude-sonnet-4': price(3, 15, 0.3, 3.75),
      'claude-haiku-5-5': price(0.1, 0.5, 0.01, 0.125, [100000, 0.5, 2.5, 0.05, 0.625]),
      'claude-haiku-4-5': price(1, 5, 0.1, 1.25),
      'gpt-6.3-astra': price(8, 40, 0.4, 10, [272000, 16, 60, 0.8, 20]),
      'gpt-6.2-astra': price(8, 40, 0.4, 10, [272000, 16, 60, 0.8, 20]),
      'gpt-6-astra': price(10, 50, 1, 12.5, [272000, 20, 75, 2, 25]),
      'gpt-6.2-sol': price(2, 10, 0.1, 2.5, [272000, 4, 15, 0.2, 5]),
      'gpt-6.1-sol': price(2, 10, 0.1, 2.5, [272000, 4, 15, 0.2, 5]),
      'gpt-6-sol': price(2, 10, 0.2, 2.5, [272000, 4, 15, 0.4, 5]),
      'gpt-6.1-terra': price(1, 5, 0.05, 1.25, [272000, 2, 7.5, 0.1, 2.5]),
      'gpt-6-luna': price(0.1, 0.5, 0.01, 0.125, [272000, 0.2, 0.75, 0.02, 0.25]),
      'gpt-5.6-sol': price(5, 30, 0.5, 6.25, [272000, 10, 45, 1, 12.5]),
      'gpt-5.6-terra': price(2, 12, 0.2, 2.5, [272000, 4, 18, 0.4, 5]),
      'gpt-5.6-luna': price(0.2, 1.2, 0.02, 0.25, [272000, 0.4, 1.8, 0.04, 0.5]),
      'gpt-5.5': price(5, 30, 0.5, 5, [272000, 10, 45, 1, 10]),
      'gpt-5.4': price(2.5, 15, 0.25, 2.5, [272000, 5, 22.5, 0.5, 5]),
      'gpt-5.4-mini': price(0.75, 4.5, 0.075, 0.75),
      'gpt-5.4-nano': price(0.2, 1.25, 0.02, 0.2),
      'gpt-5.2': price(1.75, 14, 0.175, 1.75),
      'gpt-5-codex': price(1.25, 10, 0.125, 1.25),
      'gpt-5-mini': price(0.25, 2, 0.025, 0.25),
      'gpt-5': price(1.25, 10, 0.125, 1.25),
      'gpt-4.1': price(2, 8, 0.5, 2),
      o3: price(2, 8, 0.5, 2),
      'gemini-2.5-pro': price(1.25, 10, 0.3125, 1.25),
      'gemini-2.5-flash': price(0.3, 2.5, 0.075, 0.3),
      default: price(3, 15, 0.3, 3.75),
    },
  };
}

export function defaultConfigPath(cwd: string): string {
  return path.join(cwd, '.ctxra', 'config.json');
}

const PRICE_FIELDS: Array<keyof PriceRates> = [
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

  if (patch.idleGuard !== undefined) {
    if (!isRecord(patch.idleGuard)) throw new Error(`${source}: idleGuard must be an object`);
    const g = patch.idleGuard;
    for (const field of ['enabled', 'pauseOnExpired', 'autoHandoff'] as const) {
      const v = g[field];
      if (v === undefined) continue;
      if (typeof v !== 'boolean') throw new Error(`${source}: idleGuard.${field} must be a boolean`);
      out.idleGuard[field] = v;
    }
    for (const field of ['warnAfterMinutes', 'minExtraUsd'] as const) {
      if (g[field] !== undefined) out.idleGuard[field] = numberField(g[field], `${source}: idleGuard.${field}`, { min: 0 });
    }
  }

  if (patch.secretGuard !== undefined) {
    if (!isRecord(patch.secretGuard)) throw new Error(`${source}: secretGuard must be an object`);
    const { mode } = patch.secretGuard;
    if (mode !== undefined) {
      const known = SECRET_GUARD_MODES.find((name) => name === mode);
      if (known === undefined) throw new Error(`${source}: secretGuard.mode must be "off", "warn" or "block"`);
      out.secretGuard.mode = known;
    }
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
      if (value.longContext === null) {
        delete merged.longContext; // one flat price for this model
      } else if (value.longContext !== undefined) {
        const field = `${source}: prices.${key}.longContext`;
        if (!isRecord(value.longContext)) throw new Error(`${field} must be an object or null`);
        const { longContext: base, ...rates } = merged;
        const long: LongContextPrice = { ...(base ?? { overPromptTokens: Number.NaN, ...rates }) };
        long.overPromptTokens = numberField(value.longContext.overPromptTokens ?? long.overPromptTokens, `${field}.overPromptTokens`, { min: 0 });
        for (const f of PRICE_FIELDS) {
          const v = value.longContext[f];
          if (v !== undefined) long[f] = numberField(v, `${field}.${f}`, { min: 0 });
        }
        merged.longContext = long;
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

function unknownSettings(file: Record<string, unknown>): string[] {
  const rates = Object.fromEntries(PRICE_FIELDS.map((field) => [field, 0]));
  const priceRow = { ...rates, longContext: { ...rates, overPromptTokens: 0 } };
  const unknown: string[] = [];
  const visit = (value: Record<string, unknown>, known: Record<string, unknown>, prefix: string): void => {
    for (const [key, child] of Object.entries(value)) {
      const name = prefix + key;
      const inner = prefix === 'prices.' ? priceRow : Object.hasOwn(known, key) ? known[key] : undefined;
      if (inner === undefined) unknown.push(name);
      else if (isRecord(child) && isRecord(inner)) visit(child, inner, `${name}.`);
    }
  };
  visit(file, { ...defaultConfig() }, '');
  return unknown;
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
  let unknown: string[] = [];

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
    unknown = unknownSettings(parsed);
  }

  config = mergeConfig(config, envPatch(env), 'environment');
  if (options.overrides) config = mergeConfig(config, options.overrides, 'CLI flags');

  // A block threshold below the warn threshold would make `warn` unreachable.
  config.loopGuard.blockThreshold = Math.max(config.loopGuard.blockThreshold, config.loopGuard.repeatThreshold);

  return { config, configPath, fileExists, unknownSettings: unknown };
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
