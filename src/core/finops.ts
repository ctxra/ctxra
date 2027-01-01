import fs from 'node:fs';
import path from 'node:path';
import {
  CTXRA_VERSION,
  PRICING_NOTE,
  resolvePrice,
  type BudgetCaps,
  type CtxraConfig,
  type LoopGuardSettings,
  type ModelPrice,
} from './config.js';
import { canonicalJson, estimateTokens, isRecord, sha256Hex } from './tokens.js';

export type Action = 'allow' | 'warn' | 'block';
export type RecordOutcome = 'completed' | 'blocked' | 'error';

export interface DecisionReason {
  code: string;
  action: 'warn' | 'block';
  message: string;
}

/* -------------------------------------------------------------------------- */
/*                              usage normalization                           */
/* -------------------------------------------------------------------------- */

export interface NormalizedUsage {
  /** Non-cached prompt tokens (Anthropic `input_tokens`, OpenAI prompt minus cached). */
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  /** The part of `cacheCreationTokens` written with the 1-hour TTL, which costs more. */
  cacheCreation1hTokens: number;
  /** true when the provider reported explicit prompt-cache fields. */
  cacheReported: boolean;
}

function countOf(value: unknown): number {
  if (typeof value === 'number' && Number.isFinite(value) && value > 0) return Math.floor(value);
  return 0;
}

/**
 * Normalize provider usage payloads into one shape.
 * Understands Anthropic Messages (`input_tokens` / `output_tokens` /
 * `cache_read_input_tokens` / `cache_creation_input_tokens`) and OpenAI
 * (`prompt_tokens` / `completion_tokens` / `prompt_tokens_details.cached_tokens`,
 * plus the Responses API `input_tokens` / `output_tokens` / `input_tokens_details.cached_tokens`).
 */
export function normalizeUsage(raw: unknown): NormalizedUsage {
  if (!isRecord(raw)) {
    return { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheCreationTokens: 0, cacheCreation1hTokens: 0, cacheReported: false };
  }
  const details = isRecord(raw.prompt_tokens_details)
    ? raw.prompt_tokens_details
    : isRecord(raw.input_tokens_details)
      ? raw.input_tokens_details
      : undefined;

  const rawInput = raw.input_tokens !== undefined ? countOf(raw.input_tokens) : countOf(raw.prompt_tokens);
  const output = raw.output_tokens !== undefined ? countOf(raw.output_tokens) : countOf(raw.completion_tokens);
  const cacheRead = countOf(raw.cache_read_input_tokens ?? details?.cached_tokens ?? raw.cache_read_tokens);
  const cacheCreation = countOf(raw.cache_creation_input_tokens ?? details?.cache_write_tokens ?? raw.cache_write_tokens);
  const cacheReported =
    raw.cache_read_input_tokens !== undefined ||
    raw.cache_creation_input_tokens !== undefined ||
    details?.cached_tokens !== undefined;
  // OpenAI prompt tokens include cache reads and writes; Anthropic input_tokens exclude them.
  const includesCached = raw.prompt_tokens !== undefined || details !== undefined;
  const inputTokens = includesCached ? Math.max(0, rawInput - cacheRead - countOf(details?.cache_write_tokens)) : rawInput;

  const written1h = isRecord(raw.cache_creation) ? countOf(raw.cache_creation.ephemeral_1h_input_tokens) : 0;
  return {
    inputTokens,
    outputTokens: output,
    cacheReadTokens: cacheRead,
    cacheCreationTokens: cacheCreation,
    cacheCreation1hTokens: Math.min(written1h, cacheCreation),
    cacheReported,
  };
}

/** Anthropic bills 1-hour cache writes at twice the input rate; `cacheWritePerMTok` is the 5-minute rate. */
const CACHE_WRITE_1H_INPUT_MULTIPLIER = 2;

export function computeCostUsd(
  price: ModelPrice,
  usage: Pick<NormalizedUsage, 'inputTokens' | 'outputTokens' | 'cacheReadTokens' | 'cacheCreationTokens'> & Partial<NormalizedUsage>,
): number {
  const promptTokens = usage.inputTokens + usage.cacheReadTokens + usage.cacheCreationTokens;
  const written1h = usage.cacheCreation1hTokens ?? 0;
  const rates = price.longContext && promptTokens > price.longContext.overPromptTokens ? price.longContext : price;
  return (
    (usage.inputTokens * rates.inputPerMTok +
      usage.outputTokens * rates.outputPerMTok +
      usage.cacheReadTokens * rates.cacheReadPerMTok +
      (usage.cacheCreationTokens - written1h) * rates.cacheWritePerMTok +
      written1h * rates.inputPerMTok * CACHE_WRITE_1H_INPUT_MULTIPLIER) /
    1_000_000
  );
}

/* -------------------------------------------------------------------------- */
/*                             request feature extraction                      */
/* -------------------------------------------------------------------------- */

const MESSAGE_OVERHEAD_TOKENS = 4;

function extractContentText(content: unknown): string {
  if (typeof content === 'string') return content;
  if (content === null || content === undefined) return '';
  if (Array.isArray(content)) {
    const parts: string[] = [];
    for (const block of content) {
      const text = blockToText(block);
      if (text.length > 0) parts.push(text);
    }
    return parts.join('\n');
  }
  if (isRecord(content)) return blockToText(content);
  return String(content);
}

function blockToText(block: unknown): string {
  if (typeof block === 'string') return block;
  if (!isRecord(block)) return block === null || block === undefined ? '' : String(block);
  const parts: string[] = [];
  if (typeof block.text === 'string') parts.push(block.text);
  if (typeof block.thinking === 'string') parts.push(block.thinking);
  if (typeof block.name === 'string') parts.push(block.name);
  if (typeof block.arguments === 'string') parts.push(block.arguments);
  if (block.output !== undefined) parts.push(typeof block.output === 'string' ? block.output : canonicalJson(block.output));
  if (block.input !== undefined) parts.push(canonicalJson(block.input));
  if (block.content !== undefined) parts.push(extractContentText(block.content));
  if (parts.length === 0) return canonicalJson(block);
  return parts.join(' ');
}

interface NormalizedMessage {
  role: string;
  text: string;
}

function extractMessages(body: Record<string, unknown>): NormalizedMessage[] {
  const rawMessages = body.messages;
  if (Array.isArray(rawMessages)) {
    return rawMessages.map((message) => {
      if (!isRecord(message)) {
        return { role: 'user', text: typeof message === 'string' ? message : canonicalJson(message) };
      }
      const role = typeof message.role === 'string' ? message.role : 'unknown';
      const parts: string[] = [];
      const text = extractContentText(message.content);
      if (text.length > 0) parts.push(text);
      if (typeof message.name === 'string') parts.push(message.name);
      if (message.tool_calls !== undefined) parts.push(canonicalJson(message.tool_calls));
      if (message.function_call !== undefined) parts.push(canonicalJson(message.function_call));
      return { role, text: parts.join('\n') };
    });
  }

  // OpenAI Responses API shape: `input` is a string or an array of items.
  const input = body.input;
  if (typeof input === 'string') return [{ role: 'user', text: input }];
  if (Array.isArray(input)) {
    return input.map((item) => {
      if (typeof item === 'string') return { role: 'user', text: item };
      if (!isRecord(item)) return { role: 'user', text: canonicalJson(item) };
      const role = typeof item.role === 'string' ? item.role : typeof item.type === 'string' ? item.type : 'user';
      const text = item.content !== undefined ? extractContentText(item.content) : blockToText(item);
      return { role, text };
    });
  }
  return [];
}

/** Tool calls and their results that belong together: one step of an agent. */
interface ToolStep {
  calls: unknown[];
  results: string[];
}

/** Text the user typed, not a note that the agent added by itself. */
function isTypedText(block: Record<string, unknown>): boolean {
  if (block.type !== 'text' || typeof block.text !== 'string') return false;
  const text = block.text.trim();
  return text !== '' && !text.startsWith('<system-reminder>');
}

/**
 * The tool steps at the end of the conversation, oldest first. Empty unless the
 * request ends with a tool result; words from the user start over. Ids are left
 * out, so the same call with the same result is the same step.
 */
function trailingToolSteps(body: Record<string, unknown>): ToolStep[] {
  const items = Array.isArray(body.messages) ? body.messages : Array.isArray(body.input) ? body.input : [];
  let steps: ToolStep[] = [];
  let current: ToolStep = { calls: [], results: [] };
  const call = (name: unknown, input: unknown): void => {
    if (current.results.length > 0) {
      steps.push(current);
      current = { calls: [], results: [] };
    }
    current.calls.push([name ?? null, input ?? null]);
  };

  for (const item of items) {
    if (!isRecord(item)) continue;
    const type = typeof item.type === 'string' ? item.type : '';
    if (item.role === 'tool' || type.endsWith('_call_output')) {
      current.results.push(extractContentText(item.content ?? item.output));
      continue;
    }
    if (type.endsWith('_call')) {
      call(item.name ?? type, item.arguments ?? item.input ?? item.action);
      continue;
    }
    const blocks = Array.isArray(item.content) ? item.content.filter(isRecord) : [];
    const results = blocks.filter((block) => block.type === 'tool_result');
    if (item.role === 'user' && results.length === 0) {
      steps = [];
      current = { calls: [], results: [] };
      continue;
    }
    for (const block of results) current.results.push(extractContentText(block.content));
    // Claude Code puts what the user typed after a stop next to the last tool result.
    if (item.role === 'user' && blocks.some(isTypedText)) steps = [];
    for (const block of blocks) if (block.type === 'tool_use') call(block.name, block.input);
    if (Array.isArray(item.tool_calls)) {
      for (const c of item.tool_calls) if (isRecord(c) && isRecord(c.function)) call(c.function.name, c.function.arguments);
    }
  }
  return current.results.length > 0 ? [...steps, current] : [];
}

export interface RequestFeatures {
  model: string;
  stream: boolean;
  /** sha256 of the canonical request body — identical requests share this hash. */
  requestHash: string;
  /** sha256 of the last tool call plus its result, else of the last message; null for tiny messages. */
  stepHash: string | null;
  /** How many times in a row the conversation ends with that same tool call and result (0: no tool result). */
  stepRun: number;
  /** sha256 of the reusable prefix: model + system + tools + every message except the last one. */
  prefixHash: string;
  /** Estimated tokens of the system prompt plus tool schemas. */
  systemTokens: number;
  /** Estimated tokens of all messages. */
  messageTokens: number;
  /** Estimated tokens that are identical across consecutive turns (system + tools + prior messages). */
  prefixTokens: number;
  /** Estimated total prompt tokens (system + tools + messages). */
  promptTokens: number;
  maxOutputTokens: number | null;
  /** Prompt-only preflight cost estimate (what the projected budget check uses). */
  estimatedInputCostUsd: number;
  /** Prompt + max_tokens ceiling, when the request declares max_tokens. */
  estimatedMaxCostUsd: number | null;
}

export function extractRequestFeatures(body: unknown, config: CtxraConfig): RequestFeatures {
  const record = isRecord(body) ? body : {};
  const model = typeof record.model === 'string' && record.model.trim() !== '' ? record.model.trim() : 'unknown';

  const systemRaw = record.system ?? null;
  const toolsRaw = record.tools ?? null;
  const messagesRaw = record.messages ?? record.input ?? null;

  const systemText = systemRaw === null ? '' : typeof systemRaw === 'string' ? systemRaw : extractContentText(systemRaw);
  const toolsText = toolsRaw === null ? '' : canonicalJson(toolsRaw);
  const systemTokens = estimateTokens(systemText) + estimateTokens(toolsText);

  const messages = extractMessages(record);
  const messageTokenList = messages.map((m) => estimateTokens(`${m.role}: ${m.text}`) + MESSAGE_OVERHEAD_TOKENS);
  const messageTokens = messageTokenList.reduce((sum, n) => sum + n, 0);

  const lastIndex = messages.length - 1;
  const priorMessageTokens = messageTokenList.slice(0, Math.max(0, lastIndex)).reduce((sum, n) => sum + n, 0);
  const prefixTokens = systemTokens + priorMessageTokens;
  const promptTokens = systemTokens + messageTokens;

  const lastMessage = lastIndex >= 0 ? messages[lastIndex] : undefined;
  let stepHash: string | null = null;
  let stepRun = 0;
  const toolSteps = trailingToolSteps(record).map((step) => canonicalJson(step));
  const lastStep = toolSteps[toolSteps.length - 1];
  if (lastStep !== undefined) {
    stepHash = sha256Hex(`step:${model}:tool:${lastStep}`);
    while (stepRun < toolSteps.length && toolSteps[toolSteps.length - 1 - stepRun] === lastStep) stepRun += 1;
  } else if (lastMessage) {
    const normalizedStep = lastMessage.text.replace(/\s+/g, ' ').trim();
    if (normalizedStep.length >= config.loopGuard.minStepChars) {
      stepHash = sha256Hex(`step:${model}:${lastMessage.role}:${normalizedStep}`);
    }
  }

  const requestHash = sha256Hex(`req:${canonicalJson(record)}`);

  const prefixMessages =
    messagesRaw === null ? null : Array.isArray(messagesRaw) ? messagesRaw.slice(0, -1) : null;
  const prefixHash = sha256Hex(
    `prefix:${canonicalJson({ model, system: systemRaw, tools: toolsRaw, messages: prefixMessages })}`,
  );

  const maxOutRaw = record.max_tokens ?? record.max_completion_tokens ?? record.max_output_tokens;
  const maxOutputTokens =
    typeof maxOutRaw === 'number' && Number.isFinite(maxOutRaw) && maxOutRaw > 0 ? Math.floor(maxOutRaw) : null;

  const { price } = resolvePrice(config, model);
  const promptOnly = { inputTokens: promptTokens, outputTokens: 0, cacheReadTokens: 0, cacheCreationTokens: 0 };
  const estimatedInputCostUsd = computeCostUsd(price, promptOnly);
  const estimatedMaxCostUsd =
    maxOutputTokens === null ? null : computeCostUsd(price, { ...promptOnly, outputTokens: maxOutputTokens });

  return {
    model,
    stream: record.stream === true,
    requestHash,
    stepHash,
    stepRun,
    prefixHash,
    systemTokens,
    messageTokens,
    prefixTokens,
    promptTokens,
    maxOutputTokens,
    estimatedInputCostUsd,
    estimatedMaxCostUsd,
  };
}

/* -------------------------------------------------------------------------- */
/*                                  verdicts                                  */
/* -------------------------------------------------------------------------- */

export interface LoopCheck {
  action: Action;
  kind: 'request' | 'step' | null;
  /** Highest repeat count observed (including the current request). */
  repeats: number;
  requestRepeats: number;
  stepRepeats: number;
  requestHash: string;
  stepHash: string | null;
  warnThreshold: number;
  blockThreshold: number;
}

export interface BudgetUsage {
  dayKey: string;
  monthKey: string;
  /** Tokens counted against the token caps: everything except cache reads (those count in USD only). */
  dayTokens: number;
  dayCostUsd: number;
  dayRequests: number;
  monthTokens: number;
  monthCostUsd: number;
  monthRequests: number;
}

export interface BudgetRatios {
  dailyTokens: number;
  monthlyTokens: number;
  dailyUsd: number;
  monthlyUsd: number;
}

export interface BudgetCheck {
  action: Action;
  reasons: DecisionReason[];
  usage: BudgetUsage;
  projected: { tokens: number; costUsd: number } | null;
  caps: BudgetCaps;
  ratios: BudgetRatios;
}

/** Who sent a request, from the ids agents put in their request headers. Never derived from the prompt. */
export interface Caller {
  sessionId: string | null;
  /** Subagent id; null for the session's main agent. */
  agentId: string | null;
}

/** An id as agents send it (a UUID or a short name). Anything else is dropped, so free text cannot reach the ledger. */
export function cleanId(value: unknown): string | null {
  return typeof value === 'string' && /^[A-Za-z0-9._:@-]{1,128}$/.test(value) ? value : null;
}

/** Whether the prompt cache of the session behind a request has expired, and what that costs. */
export interface IdleCheck {
  action: Action;
  idleMs: number;
  ttlMs: number;
  /** Tokens that have to be written to the cache again. */
  tokens: number;
  /** What writing them costs on top of reading them from the cache; 0 when there is nothing to report. */
  extraUsd: number;
  /** The packet drafted for this return, if there is one. */
  handoffId: string | null;
}

export interface PreflightResult {
  caller: Caller;
  action: Action;
  reasons: DecisionReason[];
  features: RequestFeatures;
  loop: LoopCheck;
  idle: IdleCheck;
  /** Set when this session's first message carries a packet that was drafted for an idle session. */
  fromHandoffId: string | null;
  budget: BudgetCheck;
  now: number;
}

export interface RecordOptions {
  /** Raw provider usage object (normalized internally) for completed requests. */
  usage?: unknown;
  /** Already-normalized usage (e.g. merged from an SSE stream); wins over `usage`, and is charged on errors too. */
  normalizedUsage?: NormalizedUsage;
  /** Output size estimated from the response; used when the provider reported no usage. */
  outputTokensEst?: number;
  /** true when `normalizedUsage` contains an estimate. */
  usageEstimated?: boolean;
  outcome: RecordOutcome;
  httpStatus?: number;
  now?: number;
}

export interface UsageRecord {
  ts: string;
  dayKey: string;
  monthKey: string;
  model: string;
  /** null when the client sent no session id. */
  sessionId: string | null;
  /** null for the session's main agent. */
  agentId: string | null;
  outcome: RecordOutcome;
  action: Action;
  httpStatus?: number;
  tokens: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  /** The part of `cacheCreationTokens` written with the 1-hour TTL. */
  cacheCreation1hTokens: number;
  cacheReported: boolean;
  /** true when the provider did not report (all of) the usage and Ctxra estimated it. */
  usageEstimated: boolean;
  costUsd: number;
  cacheHitRatio: number | null;
  loopAction: Action;
  loopRepeats: number;
  idleAction: Action;
  /** Estimated extra cost of continuing after the cache expired; 0 when it had not. */
  idleExtraUsd: number;
  /** How long the session was idle before this late request; 0 when its cache had not expired. */
  idleMs: number;
  /** Estimated tokens that continuing writes to the cache again. */
  idleTokens: number;
  /** The packet drafted for this return. On a request that was not blocked, the user continued anyway. */
  handoffId: string | null;
  /** The drafted packet this session started from; on its first request only. */
  fromHandoffId: string | null;
  duplicatePrefix: boolean;
  prefixTokens: number;
  promptTokensEst: number;
  requestHash: string;
  prefixHash: string;
}

export interface ModelUsage {
  requests: number;
  tokens: number;
  costUsd: number;
}

export interface SessionUsage extends ModelUsage {
  firstAt: string;
  lastAt: string;
  /** The same totals split by subagent id; `main` is the session's own agent. */
  agents: Record<string, ModelUsage>;
}

/** A session whose cache expired in the last day, or is about to. */
export interface IdleSession {
  sessionId: string;
  /** null for the session's main agent. */
  agentId: string | null;
  model: string;
  lastAt: string;
  ttlMinutes: number;
  /** Minutes until the cache is gone; 0 when it already is. */
  expiresInMinutes: number;
  tokens: number;
  extraUsd: number;
}

/** Session key for requests that carried no session id. */
export const NO_SESSION = 'unattributed';
export const MAIN_AGENT = 'main';

export interface FinOpsSnapshot {
  service: 'ctxra';
  version: string;
  now: string;
  requestStats: { total: number; completed: number; blocked: number; errors: number; warned: number };
  tokens: { input: number; output: number; cacheRead: number; cacheCreation: number; total: number };
  costUsd: number;
  cache: {
    reported: boolean;
    reportedRequests: number;
    hitRatio: number | null;
    readTokens: number;
    creationTokens: number;
    estimatedHitRatio: number;
    estimatedReadTokens: number;
    estimatedCreationTokens: number;
  };
  duplicateContext: { prefixTokens: number; duplicateTokens: number; duplicateRatio: number; repeatedRequests: number };
  loops: { detected: number; warned: number; blocked: number };
  /** `extraUsd` is an estimate for the requests that went through after the cache expired. */
  idle: { warned: number; paused: number; extraUsd: number; sessions: IdleSession[] };
  budget: {
    action: Action;
    reasons: DecisionReason[];
    usage: BudgetUsage;
    caps: BudgetCaps;
    ratios: BudgetRatios;
  };
  byModel: Record<string, ModelUsage>;
  /** Adds up to the overall totals. */
  bySession: Record<string, SessionUsage>;
  pricing: { note: string; models: string[] };
}

export interface FinOpsEngineOptions {
  config: CtxraConfig;
  /** Base for resolving relative dataDir / ledgerFile paths (default: process.cwd()). */
  cwd?: string;
  dataDir?: string;
  ledgerFile?: string;
  now?: () => number;
  /** Set false to keep everything in memory (useful for `ctxra metrics` on a ledger). */
  persist?: boolean;
  onError?: (error: unknown, context: string) => void;
}

/** Local-time day key, e.g. `2026-12-30`. Caps reset at local midnight. */
export function dayKeyOf(when: number | Date): string {
  const d = new Date(when);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`;
}

/** Local-time month key, e.g. `2026-12`. */
export function monthKeyOf(when: number | Date): string {
  const d = new Date(when);
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}`;
}

function ratioOf(used: number, cap: number): number {
  if (cap <= 0) return used > 0 ? Number.POSITIVE_INFINITY : 0;
  return used / cap;
}

/** USD amount (`$8,504.54`, or `$0.0412` below a dollar). */
export function fmtUsd(value: number): string {
  return value >= 1 ? `$${value.toFixed(2).replace(/\B(?=(\d{3})+\.)/g, ',')}` : `$${value.toFixed(4)}`;
}

function fmtAmount(isUsd: boolean, value: number): string {
  if (isUsd) return fmtUsd(value);
  return `${Math.round(value).toLocaleString('en-US')} tok`;
}

const MINUTE_MS = 60_000;
const CACHE_TTL_5M_MS = 5 * MINUTE_MS;
const CACHE_TTL_1H_MS = 60 * MINUTE_MS;
const IDLE_SESSION_SHOWN_MS = 24 * CACHE_TTL_1H_MS;
const MAX_OPEN_HANDOFFS = 20;
const PREFIX_TTL_MS = 30 * 60_000;
const MAX_SEEN_PREFIXES = 1000;

function addUsage(usage: ModelUsage, record: UsageRecord): void {
  usage.requests += 1;
  usage.tokens += record.tokens;
  usage.costUsd += record.costUsd;
}

interface LoopEntry {
  at: number;
  caller: Caller;
  requestHash: string;
  stepHash: string | null;
}

/** What a session's agent last had in the prompt cache. */
interface CachedContext {
  sessionId: string;
  agentId: string | null;
  model: string;
  at: number;
  ttlMs: number;
  tokens: number;
  /** Ctxra's own estimate for that prompt, to compare the next prompt with. */
  promptTokensEst: number;
  /** The user was already asked once since the cache expired. */
  paused: boolean;
  /** The packet drafted since the cache expired. */
  handoffId: string | null;
}

/** Caches belong to one model; subagents have their own. */
function contextKey(sessionId: string, agentId: string | null, model: string): string {
  return JSON.stringify([sessionId, agentId, model]);
}

interface Bucket {
  key: string;
  tokens: number;
  costUsd: number;
  requests: number;
}

interface Totals {
  requests: number;
  completed: number;
  blocked: number;
  errors: number;
  warned: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  tokens: number;
  costUsd: number;
  reportedCacheRequests: number;
  reportedPromptTokens: number;
  reportedCacheReadTokens: number;
  reportedCacheCreationTokens: number;
  estimatedCacheReadTokens: number;
  estimatedCacheCreationTokens: number;
  prefixTokens: number;
  duplicateContextTokens: number;
  repeatedPrefixRequests: number;
  loopsDetected: number;
  loopsWarned: number;
  loopsBlocked: number;
  idleWarned: number;
  idlePaused: number;
  idleExtraUsd: number;
}

function emptyTotals(): Totals {
  return {
    requests: 0,
    completed: 0,
    blocked: 0,
    errors: 0,
    warned: 0,
    inputTokens: 0,
    outputTokens: 0,
    cacheReadTokens: 0,
    cacheCreationTokens: 0,
    tokens: 0,
    costUsd: 0,
    reportedCacheRequests: 0,
    reportedPromptTokens: 0,
    reportedCacheReadTokens: 0,
    reportedCacheCreationTokens: 0,
    estimatedCacheReadTokens: 0,
    estimatedCacheCreationTokens: 0,
    prefixTokens: 0,
    duplicateContextTokens: 0,
    repeatedPrefixRequests: 0,
    loopsDetected: 0,
    loopsWarned: 0,
    loopsBlocked: 0,
    idleWarned: 0,
    idlePaused: 0,
    idleExtraUsd: 0,
  };
}

function numOrZero(value: unknown): number {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : 0;
}

function parseUsageRecord(raw: unknown): UsageRecord | null {
  if (!isRecord(raw)) return null;
  if (typeof raw.ts !== 'string') return null;
  const tsMs = Date.parse(raw.ts);
  if (!Number.isFinite(tsMs)) return null;
  const outcome: RecordOutcome =
    raw.outcome === 'blocked' ? 'blocked' : raw.outcome === 'error' ? 'error' : 'completed';
  const action: Action = raw.action === 'block' ? 'block' : raw.action === 'warn' ? 'warn' : 'allow';
  const loopAction: Action = raw.loopAction === 'block' ? 'block' : raw.loopAction === 'warn' ? 'warn' : 'allow';
  const idleAction: Action = raw.idleAction === 'block' ? 'block' : raw.idleAction === 'warn' ? 'warn' : 'allow';
  const inputTokens = numOrZero(raw.inputTokens);
  const outputTokens = numOrZero(raw.outputTokens);
  const cacheReadTokens = numOrZero(raw.cacheReadTokens);
  const cacheCreationTokens = numOrZero(raw.cacheCreationTokens);
  return {
    ts: raw.ts,
    dayKey: typeof raw.dayKey === 'string' ? raw.dayKey : dayKeyOf(tsMs),
    monthKey: typeof raw.monthKey === 'string' ? raw.monthKey : monthKeyOf(tsMs),
    model: typeof raw.model === 'string' && raw.model !== '' ? raw.model : 'unknown',
    sessionId: cleanId(raw.sessionId),
    agentId: cleanId(raw.agentId),
    outcome,
    action,
    httpStatus: typeof raw.httpStatus === 'number' ? raw.httpStatus : undefined,
    tokens: numOrZero(raw.tokens),
    inputTokens,
    outputTokens,
    cacheReadTokens,
    cacheCreationTokens,
    cacheCreation1hTokens: numOrZero(raw.cacheCreation1hTokens),
    cacheReported: raw.cacheReported === true,
    usageEstimated: raw.usageEstimated === true,
    costUsd: numOrZero(raw.costUsd),
    cacheHitRatio: typeof raw.cacheHitRatio === 'number' ? raw.cacheHitRatio : null,
    loopAction,
    loopRepeats: numOrZero(raw.loopRepeats),
    idleAction,
    idleExtraUsd: numOrZero(raw.idleExtraUsd),
    idleMs: numOrZero(raw.idleMs),
    idleTokens: numOrZero(raw.idleTokens),
    handoffId: cleanId(raw.handoffId),
    fromHandoffId: cleanId(raw.fromHandoffId),
    duplicatePrefix: raw.duplicatePrefix === true,
    prefixTokens: numOrZero(raw.prefixTokens),
    promptTokensEst: numOrZero(raw.promptTokensEst),
    requestHash: typeof raw.requestHash === 'string' ? raw.requestHash : '',
    prefixHash: typeof raw.prefixHash === 'string' ? raw.prefixHash : '',
  };
}

/**
 * Layer A — token FinOps engine.
 *
 * Stateful but dependency-free: a rolling loop window in memory, a prefix map
 * for duplicate-context / cache estimates, and an append-only JSONL ledger
 * (no prompts, no responses — only hashes, token counts, and costs).
 */
export class FinOpsEngine {
  readonly config: CtxraConfig;
  readonly dataDir: string;
  readonly ledgerPath: string;

  private readonly clock: () => number;
  private readonly persist: boolean;
  private readonly onError: (error: unknown, context: string) => void;

  private day: Bucket;
  private month: Bucket;
  private totals: Totals;
  private byModel: Record<string, ModelUsage>;
  private bySession: Map<string, ModelUsage & { firstAt: string; lastAt: string; agents: Map<string, ModelUsage> }>;
  private loopWindow: LoopEntry[];
  private cachedContexts: Map<string, CachedContext>;
  private seenPrefixes: Map<string, number>;
  /** Drafted packets that no session has started from yet, with the session each came from. */
  private openHandoffs: Map<string, string>;

  constructor(options: FinOpsEngineOptions) {
    this.config = options.config;
    const cwd = options.cwd ?? process.cwd();
    this.dataDir = path.resolve(cwd, options.dataDir ?? options.config.dataDir);
    this.ledgerPath = options.ledgerFile
      ? path.resolve(cwd, options.ledgerFile)
      : path.join(this.dataDir, 'usage.jsonl');
    this.clock = options.now ?? Date.now;
    this.persist = options.persist ?? true;
    this.onError = options.onError ?? (() => {});

    const nowTs = this.clock();
    this.day = { key: dayKeyOf(nowTs), tokens: 0, costUsd: 0, requests: 0 };
    this.month = { key: monthKeyOf(nowTs), tokens: 0, costUsd: 0, requests: 0 };
    this.totals = emptyTotals();
    this.byModel = {};
    this.bySession = new Map();
    this.loopWindow = [];
    this.cachedContexts = new Map();
    this.seenPrefixes = new Map();
    this.openHandoffs = new Map();

    this.loadLedger();
  }

  /* ----------------------------- preflight ----------------------------- */

  /**
   * Evaluate a request before it is sent upstream: updates the loop window,
   * projects usage against the budget caps, and returns allow / warn / block
   * with human-readable reasons.
   */
  preflight(body: unknown, caller: Caller = { sessionId: null, agentId: null }): PreflightResult {
    const now = this.clock();
    this.rollPeriods(now);

    const features = extractRequestFeatures(body, this.config);
    const loop = this.checkLoop(features, caller, now);
    const idle = this.checkIdle(features, caller, now);
    const budget = this.evaluateBudget(now, {
      tokens: features.promptTokens,
      costUsd: features.estimatedInputCostUsd,
    });

    const reasons: DecisionReason[] = [];
    if (loop.action !== 'allow' && loop.kind !== null) {
      const noun = loop.kind === 'step' ? 'tool call / step' : 'request';
      reasons.push({
        code: loop.kind === 'step' ? 'loop_step_repeat' : 'loop_request_repeat',
        action: loop.action,
        message:
          loop.action === 'block'
            ? `Identical ${noun} repeated ${loop.repeats} times within the loop window — blocked to stop a runaway loop`
            : `Identical ${noun} repeated ${loop.repeats} times within the loop window`,
      });
    }
    if (idle.action !== 'allow') {
      const minutes = (ms: number): number => Math.floor(ms / MINUTE_MS);
      reasons.push({
        code: 'cache_expired',
        action: idle.action,
        message: `this session was idle for ${minutes(idle.idleMs)} min and its ${minutes(idle.ttlMs)}-min prompt cache has expired; continuing writes about ${idle.tokens} tokens again, about $${idle.extraUsd.toFixed(2)} extra`,
      });
    }
    reasons.push(...budget.reasons);

    const action: Action = reasons.some((r) => r.action === 'block')
      ? 'block'
      : reasons.some((r) => r.action === 'warn')
        ? 'warn'
        : 'allow';

    // Asked once: the next request of this session goes through, unless something else blocked this one.
    if (idle.action === 'block' && !reasons.some((r) => r.action === 'block' && r.code !== 'cache_expired')) {
      this.cachedContexts.get(contextKey(caller.sessionId ?? '', caller.agentId, features.model))!.paused = true;
    }

    return { caller, action, reasons, features, loop, idle, fromHandoffId: this.findHandoff(body, caller), budget, now };
  }

  /** Notes the packet that was drafted for a paused request, so the request and its repeats are recorded with it. */
  attachHandoff(decision: PreflightResult, handoffId: string): void {
    decision.idle.handoffId = handoffId;
    const { caller, features } = decision;
    const context = this.cachedContexts.get(contextKey(caller.sessionId ?? '', caller.agentId, features.model));
    if (context) context.handoffId = handoffId;
  }

  /** The drafted packet in the first message of another session. Later messages can quote any packet. */
  private findHandoff(body: unknown, caller: Caller): string | null {
    if (this.openHandoffs.size === 0 || caller.sessionId === null || caller.agentId !== null || !isRecord(body)) return null;
    const messages = body.messages ?? body.input;
    const first = JSON.stringify(Array.isArray(messages) ? messages[0] : messages) ?? '';
    for (const [id, from] of this.openHandoffs) {
      if (from !== caller.sessionId && first.includes(id)) return id;
    }
    return null;
  }

  private checkLoop(features: RequestFeatures, caller: Caller, now: number): LoopCheck {
    const cfg: LoopGuardSettings = this.config.loopGuard;
    const base: LoopCheck = {
      action: 'allow',
      kind: null,
      repeats: 1,
      requestRepeats: 1,
      stepRepeats: 0,
      requestHash: features.requestHash,
      stepHash: features.stepHash,
      warnThreshold: cfg.repeatThreshold,
      blockThreshold: cfg.blockThreshold,
    };
    if (!cfg.enabled) return base;

    this.loopWindow = this.loopWindow.filter((entry) => now - entry.at <= cfg.ttlMs).slice(-cfg.windowSize);

    let requestMatches = 0;
    let stepMatches = 0;
    for (const entry of this.loopWindow) {
      // Parallel sessions and subagents often start with the same request; only one agent repeating itself is a loop.
      if (entry.caller.sessionId !== caller.sessionId || entry.caller.agentId !== caller.agentId) continue;
      if (entry.requestHash === features.requestHash) requestMatches += 1;
      if (features.stepHash !== null && entry.stepHash === features.stepHash) stepMatches += 1;
    }
    const requestRepeats = requestMatches + 1;
    const stepRepeats = features.stepHash === null ? 0 : Math.max(stepMatches + 1, features.stepRun);

    this.loopWindow.push({ at: now, caller, requestHash: features.requestHash, stepHash: features.stepHash });
    if (this.loopWindow.length > cfg.windowSize) this.loopWindow = this.loopWindow.slice(-cfg.windowSize);

    let kind: 'request' | 'step' | null = null;
    let repeats = 1;
    if (requestRepeats >= cfg.repeatThreshold || stepRepeats >= cfg.repeatThreshold) {
      kind = stepRepeats > requestRepeats ? 'step' : 'request';
      repeats = Math.max(requestRepeats, stepRepeats);
    }

    // A step seen again after other work is normal (re-running the tests), so it only warns.
    // Blocking needs the same request, or the same tool call and result several times in a row.
    let action: Action = 'allow';
    if (Math.max(requestRepeats, features.stepRun) >= cfg.blockThreshold) action = 'block';
    else if (repeats >= cfg.repeatThreshold) action = 'warn';

    return { ...base, action, kind, repeats, requestRepeats, stepRepeats };
  }

  /** What it costs extra to write `tokens` to the cache again instead of reading them. */
  private rewriteExtraUsd(context: CachedContext, tokens: number): number {
    const { price } = resolvePrice(this.config, context.model);
    const none = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheCreationTokens: 0 };
    const cacheCreation1hTokens = context.ttlMs === CACHE_TTL_1H_MS ? tokens : 0;
    return (
      computeCostUsd(price, { ...none, cacheCreationTokens: tokens, cacheCreation1hTokens }) -
      computeCostUsd(price, { ...none, cacheReadTokens: tokens })
    );
  }

  private checkIdle(features: RequestFeatures, caller: Caller, now: number): IdleCheck {
    const cfg = this.config.idleGuard;
    const none: IdleCheck = { action: 'allow', idleMs: 0, ttlMs: 0, tokens: 0, extraUsd: 0, handoffId: null };
    if (!cfg.enabled || caller.sessionId === null) return none;
    const context = this.cachedContexts.get(contextKey(caller.sessionId, caller.agentId, features.model));
    if (!context || now - context.at <= context.ttlMs) return none;

    // A compacted or cleared session no longer sends all of its old context.
    const kept = context.promptTokensEst > 0 ? Math.min(1, features.promptTokens / context.promptTokensEst) : 1;
    const tokens = Math.floor(context.tokens * kept);
    const extraUsd = this.rewriteExtraUsd(context, tokens);
    if (extraUsd < cfg.minExtraUsd) return none;
    const action = (cfg.pauseOnExpired || cfg.autoHandoff) && !context.paused ? 'block' : 'warn';
    return { action, idleMs: now - context.at, ttlMs: context.ttlMs, tokens, extraUsd, handoffId: context.handoffId };
  }

  /** Sessions the user may want to hand off before (or instead of) coming back to them. */
  private idleSessions(now: number): IdleSession[] {
    const cfg = this.config.idleGuard;
    if (!cfg.enabled) return [];
    const found: IdleSession[] = [];
    for (const context of this.cachedContexts.values()) {
      const idleMs = now - context.at;
      if (idleMs < Math.min(cfg.warnAfterMinutes * MINUTE_MS, context.ttlMs) || idleMs > IDLE_SESSION_SHOWN_MS) continue;
      const extraUsd = this.rewriteExtraUsd(context, context.tokens);
      if (extraUsd < cfg.minExtraUsd) continue;
      found.push({
        sessionId: context.sessionId,
        agentId: context.agentId,
        model: context.model,
        lastAt: new Date(context.at).toISOString(),
        ttlMinutes: context.ttlMs / MINUTE_MS,
        expiresInMinutes: Math.max(0, Math.ceil((context.ttlMs - idleMs) / MINUTE_MS)),
        tokens: context.tokens,
        extraUsd,
      });
    }
    return found.sort((a, b) => Date.parse(b.lastAt) - Date.parse(a.lastAt));
  }

  /** Remembers what the provider said is in the cache. Only Anthropic reports it with a known lifetime. */
  private trackContext(record: UsageRecord): void {
    const tokens = record.cacheReadTokens + record.cacheCreationTokens;
    if (record.sessionId === null || tokens === 0 || !record.model.toLowerCase().includes('claude')) return;
    const key = contextKey(record.sessionId, record.agentId, record.model);
    let ttlMs = this.cachedContexts.get(key)?.ttlMs ?? (record.cacheCreationTokens > 0 ? CACHE_TTL_5M_MS : CACHE_TTL_1H_MS);
    if (record.cacheCreation1hTokens > 0) ttlMs = CACHE_TTL_1H_MS;
    else if (record.cacheReadTokens === 0) ttlMs = CACHE_TTL_5M_MS;
    const { sessionId, agentId, model, promptTokensEst } = record;
    this.cachedContexts.set(key, { sessionId, agentId, model, at: Date.parse(record.ts), ttlMs, tokens, promptTokensEst, paused: false, handoffId: null });
  }

  /** Keeps the packets a new session may start from, also when they are read back from the ledger. */
  private trackHandoff(record: UsageRecord): void {
    if (record.fromHandoffId !== null) this.openHandoffs.delete(record.fromHandoffId);
    if (record.handoffId === null || record.sessionId === null || record.outcome !== 'blocked') return;
    this.openHandoffs.set(record.handoffId, record.sessionId);
    if (this.openHandoffs.size > MAX_OPEN_HANDOFFS) this.openHandoffs.delete(this.openHandoffs.keys().next().value!);
    const context = this.cachedContexts.get(contextKey(record.sessionId, record.agentId, record.model));
    if (context) context.handoffId = record.handoffId;
  }

  /** Evaluate current usage (optionally plus a projection) against the caps. */
  private evaluateBudget(now: number, projected: { tokens: number; costUsd: number } | null): BudgetCheck {
    this.rollPeriods(now);
    const caps = this.config.budgets;
    const proj = projected ?? { tokens: 0, costUsd: 0 };

    const dayTokens = this.day.tokens + proj.tokens;
    const monthTokens = this.month.tokens + proj.tokens;
    const dayUsd = this.day.costUsd + proj.costUsd;
    const monthUsd = this.month.costUsd + proj.costUsd;

    const ratios: BudgetRatios = {
      dailyTokens: ratioOf(dayTokens, caps.dailyTokens),
      monthlyTokens: ratioOf(monthTokens, caps.monthlyTokens),
      dailyUsd: ratioOf(dayUsd, caps.dailyUsd),
      monthlyUsd: ratioOf(monthUsd, caps.monthlyUsd),
    };

    const dims: Array<{
      key: keyof BudgetRatios;
      code: string;
      label: string;
      used: number;
      cap: number;
      isUsd: boolean;
    }> = [
      { key: 'dailyTokens', code: 'daily_tokens_cap', label: 'daily token', used: dayTokens, cap: caps.dailyTokens, isUsd: false },
      { key: 'monthlyTokens', code: 'monthly_tokens_cap', label: 'monthly token', used: monthTokens, cap: caps.monthlyTokens, isUsd: false },
      { key: 'dailyUsd', code: 'daily_usd_cap', label: 'daily USD', used: dayUsd, cap: caps.dailyUsd, isUsd: true },
      { key: 'monthlyUsd', code: 'monthly_usd_cap', label: 'monthly USD', used: monthUsd, cap: caps.monthlyUsd, isUsd: true },
    ];

    const reasons: DecisionReason[] = [];
    for (const dim of dims) {
      if (dim.used > dim.cap) {
        reasons.push({
          code: dim.code,
          action: 'block',
          message: `${dim.label} cap reached: ${fmtAmount(dim.isUsd, dim.used)} would exceed the ${fmtAmount(dim.isUsd, dim.cap)} cap`,
        });
      } else if (ratios[dim.key] >= caps.warnRatio) {
        reasons.push({
          code: dim.code,
          action: 'warn',
          message: `${dim.label} budget at ${(ratios[dim.key] * 100).toFixed(0)}% (${fmtAmount(dim.isUsd, dim.used)} / ${fmtAmount(dim.isUsd, dim.cap)})`,
        });
      }
    }

    const action: Action = reasons.some((r) => r.action === 'block')
      ? 'block'
      : reasons.some((r) => r.action === 'warn')
        ? 'warn'
        : 'allow';

    return {
      action,
      reasons,
      usage: {
        dayKey: this.day.key,
        monthKey: this.month.key,
        dayTokens: this.day.tokens,
        dayCostUsd: this.day.costUsd,
        dayRequests: this.day.requests,
        monthTokens: this.month.tokens,
        monthCostUsd: this.month.costUsd,
        monthRequests: this.month.requests,
      },
      projected,
      caps,
      ratios,
    };
  }

  /* ------------------------------- record ------------------------------- */

  /**
   * Record the outcome of a request that went through `preflight`, update the
   * aggregates, and append one line to the JSONL ledger.
   */
  record(decision: PreflightResult, options: RecordOptions): UsageRecord {
    const now = options.now ?? this.clock();
    this.rollPeriods(now);

    const features = decision.features;
    const { price } = resolvePrice(this.config, features.model);
    let usage = normalizeUsage(null);
    let usageEstimated = false;
    if (options.normalizedUsage && options.outcome !== 'blocked') {
      usage = options.normalizedUsage;
      usageEstimated = options.usageEstimated === true;
    } else if (options.outcome === 'completed') {
      if (isRecord(options.usage)) {
        usage = normalizeUsage(options.usage);
      } else {
        usage = { ...usage, inputTokens: features.promptTokens, outputTokens: options.outputTokensEst ?? 0 };
        usageEstimated = true;
      }
    }

    const costUsd = computeCostUsd(price, usage);
    const tokens = usage.inputTokens + usage.outputTokens + usage.cacheReadTokens + usage.cacheCreationTokens;

    const reportedPrompt = usage.inputTokens + usage.cacheReadTokens + usage.cacheCreationTokens;
    const cacheHitRatio = usage.cacheReported && reportedPrompt > 0 ? usage.cacheReadTokens / reportedPrompt : null;

    let duplicatePrefix = false;
    let prefixTokens = 0;
    if (options.outcome === 'completed' && features.prefixTokens > 0) {
      prefixTokens = features.prefixTokens;
      const seenAt = this.seenPrefixes.get(features.prefixHash);
      duplicatePrefix = seenAt !== undefined && now - seenAt <= PREFIX_TTL_MS;
      this.seenPrefixes.delete(features.prefixHash);
      this.seenPrefixes.set(features.prefixHash, now);
      while (this.seenPrefixes.size > MAX_SEEN_PREFIXES) {
        const oldest = this.seenPrefixes.keys().next();
        if (oldest.done === true) break;
        this.seenPrefixes.delete(oldest.value);
      }
    }

    const record: UsageRecord = {
      ts: new Date(now).toISOString(),
      dayKey: dayKeyOf(now),
      monthKey: monthKeyOf(now),
      model: features.model,
      sessionId: decision.caller.sessionId,
      agentId: decision.caller.agentId,
      outcome: options.outcome,
      action: decision.action,
      httpStatus: options.httpStatus,
      tokens,
      inputTokens: usage.inputTokens,
      outputTokens: usage.outputTokens,
      cacheReadTokens: usage.cacheReadTokens,
      cacheCreationTokens: usage.cacheCreationTokens,
      cacheCreation1hTokens: usage.cacheCreation1hTokens,
      cacheReported: usage.cacheReported,
      usageEstimated,
      costUsd: Number(costUsd.toFixed(10)),
      cacheHitRatio,
      loopAction: decision.loop.action,
      loopRepeats: decision.loop.repeats,
      idleAction: decision.idle.action,
      idleExtraUsd: Number(decision.idle.extraUsd.toFixed(10)),
      idleMs: decision.idle.idleMs,
      idleTokens: decision.idle.tokens,
      handoffId: decision.idle.handoffId,
      fromHandoffId: decision.fromHandoffId,
      duplicatePrefix,
      prefixTokens,
      promptTokensEst: features.promptTokens,
      requestHash: features.requestHash,
      prefixHash: features.prefixHash,
    };

    this.accumulate(record);
    if (this.persist) this.appendLedger(record);
    return record;
  }

  private accumulate(record: UsageRecord): void {
    const t = this.totals;
    t.requests += 1;
    if (record.outcome === 'blocked') t.blocked += 1;
    else if (record.outcome === 'error') t.errors += 1;
    else t.completed += 1;
    if (record.action === 'warn' && record.outcome !== 'blocked') t.warned += 1;

    t.inputTokens += record.inputTokens;
    t.outputTokens += record.outputTokens;
    t.cacheReadTokens += record.cacheReadTokens;
    t.cacheCreationTokens += record.cacheCreationTokens;
    t.tokens += record.tokens;
    t.costUsd += record.costUsd;

    if (record.cacheReported) {
      t.reportedCacheRequests += 1;
      t.reportedCacheReadTokens += record.cacheReadTokens;
      t.reportedCacheCreationTokens += record.cacheCreationTokens;
      t.reportedPromptTokens += record.inputTokens + record.cacheReadTokens + record.cacheCreationTokens;
    }

    if (record.prefixTokens > 0) {
      t.prefixTokens += record.prefixTokens;
      if (record.duplicatePrefix) {
        t.duplicateContextTokens += record.prefixTokens;
        t.repeatedPrefixRequests += 1;
        t.estimatedCacheReadTokens += record.prefixTokens;
      } else {
        t.estimatedCacheCreationTokens += record.prefixTokens;
      }
    }

    if (record.loopAction === 'warn') {
      t.loopsDetected += 1;
      t.loopsWarned += 1;
    } else if (record.loopAction === 'block') {
      t.loopsDetected += 1;
      t.loopsBlocked += 1;
    }

    if (record.outcome === 'blocked') {
      if (record.idleAction === 'block') t.idlePaused += 1;
    } else if (record.idleAction === 'warn') {
      t.idleWarned += 1;
      t.idleExtraUsd += record.idleExtraUsd;
    }
    this.trackContext(record);
    this.trackHandoff(record);

    const cappedTokens = Math.max(0, record.tokens - record.cacheReadTokens);
    if (record.dayKey === this.day.key) {
      this.day.tokens += cappedTokens;
      this.day.costUsd += record.costUsd;
      this.day.requests += 1;
    }
    if (record.monthKey === this.month.key) {
      this.month.tokens += cappedTokens;
      this.month.costUsd += record.costUsd;
      this.month.requests += 1;
    }

    const model = this.byModel[record.model] ?? { requests: 0, tokens: 0, costUsd: 0 };
    addUsage(model, record);
    this.byModel[record.model] = model;

    const sessionKey = record.sessionId ?? NO_SESSION;
    const session = this.bySession.get(sessionKey) ?? { requests: 0, tokens: 0, costUsd: 0, firstAt: record.ts, lastAt: record.ts, agents: new Map() };
    this.bySession.set(sessionKey, session);
    addUsage(session, record);
    session.lastAt = record.ts;
    const agentKey = record.agentId ?? MAIN_AGENT;
    const agent = session.agents.get(agentKey) ?? { requests: 0, tokens: 0, costUsd: 0 };
    session.agents.set(agentKey, agent);
    addUsage(agent, record);
  }

  private appendLedger(record: UsageRecord): void {
    try {
      fs.mkdirSync(path.dirname(this.ledgerPath), { recursive: true });
      fs.appendFileSync(this.ledgerPath, `${JSON.stringify(record)}\n`, 'utf8');
    } catch (error) {
      this.onError(error, `append ledger ${this.ledgerPath}`);
    }
  }

  private loadLedger(): void {
    let raw: string;
    try {
      if (!fs.existsSync(this.ledgerPath)) return;
      raw = fs.readFileSync(this.ledgerPath, 'utf8');
    } catch (error) {
      this.onError(error, `read ledger ${this.ledgerPath}`);
      return;
    }
    for (const line of raw.split('\n')) {
      const trimmed = line.trim();
      if (trimmed === '') continue;
      let parsed: unknown;
      try {
        parsed = JSON.parse(trimmed);
      } catch {
        continue; // skip a torn line rather than failing the whole engine
      }
      const record = parseUsageRecord(parsed);
      if (!record) continue;
      this.accumulate(record);
      if (record.outcome === 'completed' && record.prefixTokens > 0 && record.prefixHash !== '') {
        const tsMs = Date.parse(record.ts);
        this.seenPrefixes.delete(record.prefixHash);
        this.seenPrefixes.set(record.prefixHash, Number.isFinite(tsMs) ? tsMs : 0);
      }
    }
  }

  private rollPeriods(nowTs: number): void {
    const dayKey = dayKeyOf(nowTs);
    if (dayKey !== this.day.key) this.day = { key: dayKey, tokens: 0, costUsd: 0, requests: 0 };
    const monthKey = monthKeyOf(nowTs);
    if (monthKey !== this.month.key) this.month = { key: monthKey, tokens: 0, costUsd: 0, requests: 0 };
  }

  /* ------------------------------ snapshot ------------------------------ */

  /** Current budget verdict without any projection (what the dashboard shows). */
  budgetStatus(): BudgetCheck {
    return this.evaluateBudget(this.clock(), null);
  }

  snapshot(): FinOpsSnapshot {
    const now = this.clock();
    this.rollPeriods(now);
    const budget = this.evaluateBudget(now, null);
    const t = this.totals;

    const reportedPrompt = t.reportedPromptTokens;
    const hitRatio =
      t.reportedCacheRequests > 0 && reportedPrompt > 0 ? t.reportedCacheReadTokens / reportedPrompt : null;
    const estimatedTotal = t.estimatedCacheReadTokens + t.estimatedCacheCreationTokens;
    const estimatedHitRatio = estimatedTotal > 0 ? t.estimatedCacheReadTokens / estimatedTotal : 0;
    const duplicateRatio = t.prefixTokens > 0 ? t.duplicateContextTokens / t.prefixTokens : 0;

    const byModel: Record<string, ModelUsage> = {};
    for (const [model, usage] of Object.entries(this.byModel)) byModel[model] = { ...usage };
    const bySession = Object.fromEntries(
      Array.from(this.bySession, ([id, session]) => [
        id,
        { ...session, agents: Object.fromEntries(Array.from(session.agents, ([agent, usage]) => [agent, { ...usage }])) },
      ]),
    );

    return {
      service: 'ctxra',
      version: CTXRA_VERSION,
      now: new Date(now).toISOString(),
      requestStats: {
        total: t.requests,
        completed: t.completed,
        blocked: t.blocked,
        errors: t.errors,
        warned: t.warned,
      },
      tokens: {
        input: t.inputTokens,
        output: t.outputTokens,
        cacheRead: t.cacheReadTokens,
        cacheCreation: t.cacheCreationTokens,
        total: t.tokens,
      },
      costUsd: t.costUsd,
      cache: {
        reported: t.reportedCacheRequests > 0,
        reportedRequests: t.reportedCacheRequests,
        hitRatio,
        readTokens: t.reportedCacheReadTokens,
        creationTokens: t.reportedCacheCreationTokens,
        estimatedHitRatio,
        estimatedReadTokens: t.estimatedCacheReadTokens,
        estimatedCreationTokens: t.estimatedCacheCreationTokens,
      },
      duplicateContext: {
        prefixTokens: t.prefixTokens,
        duplicateTokens: t.duplicateContextTokens,
        duplicateRatio,
        repeatedRequests: t.repeatedPrefixRequests,
      },
      loops: { detected: t.loopsDetected, warned: t.loopsWarned, blocked: t.loopsBlocked },
      idle: { warned: t.idleWarned, paused: t.idlePaused, extraUsd: t.idleExtraUsd, sessions: this.idleSessions(now) },
      budget: {
        action: budget.action,
        reasons: budget.reasons,
        usage: budget.usage,
        caps: budget.caps,
        ratios: budget.ratios,
      },
      byModel,
      bySession,
      pricing: { note: PRICING_NOTE, models: Object.keys(this.config.prices) },
    };
  }
}
