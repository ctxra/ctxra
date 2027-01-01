import http from 'node:http';
import https from 'node:https';
import path from 'node:path';
import { StringDecoder } from 'node:string_decoder';
import type { IncomingHttpHeaders, IncomingMessage, OutgoingHttpHeaders, ServerResponse } from 'node:http';
import { claudeConfigDir } from '../core/claude-audit.js';
import { CTXRA_VERSION, type CtxraConfig } from '../core/config.js';
import {
  FinOpsEngine,
  cleanId,
  normalizeUsage,
  type Action,
  type Caller,
  type FinOpsSnapshot,
  type NormalizedUsage,
  type PreflightResult,
  type RecordOptions,
} from '../core/finops.js';
import { HandoffStore } from '../core/handoff-store.js';
import { draftIdleHandoff, newSessionCommand, typedRequestOf } from '../core/idle-handoff.js';
import { TokenCounter, canonicalJson, estimateTokens, isRecord, shortHash } from '../core/tokens.js';
import { RequestSecretGuard, secretBlockMessage } from './request-guard.js';

/** POST endpoints whose JSON bodies/responses are metered and guarded. */
export const METERED_PATHS: ReadonlySet<string> = new Set(['/v1/messages', '/v1/chat/completions', '/v1/responses']);

const HOP_BY_HOP_HEADERS = new Set([
  'connection',
  'keep-alive',
  'proxy-authenticate',
  'proxy-authorization',
  'proxy-connection',
  'te',
  'trailer',
  'transfer-encoding',
  'upgrade',
]);

const MAX_REQUEST_BODY_BYTES = 32 * 1024 * 1024;
const MAX_RESPONSE_CAPTURE_BYTES = 32 * 1024 * 1024;
/** One stream event larger than this is passed through but not read. */
const MAX_SSE_LINE_CHARS = 4 * 1024 * 1024;

const USAGE_KEYS = [
  'input_tokens',
  'output_tokens',
  'cache_read_input_tokens',
  'cache_creation_input_tokens',
  'cache_creation',
  'prompt_tokens',
  'completion_tokens',
  'prompt_tokens_details',
  'input_tokens_details',
];

export interface ProxyRequestLog {
  type: 'request';
  method: string;
  path: string;
  status: number;
  action: Action;
  model?: string;
  tokens?: number;
  costUsd?: number;
  cacheHitRatio?: number | null;
  repeats?: number;
  /** Estimated extra cost because the session's prompt cache had expired. */
  idleExtraUsd?: number;
  /** Opens a new session instead of continuing one whose cache has expired. */
  newSessionCommand?: string;
  durationMs: number;
  blockedBy?: string[];
}

export interface ProxyErrorLog {
  type: 'error';
  path: string;
  message: string;
}

/** Credentials found in a request, reported once per session. */
export interface ProxySecretLog {
  type: 'secret';
  path: string;
  action: 'warn' | 'block';
  rules: string[];
}

export type ProxyLogEvent = ProxyRequestLog | ProxyErrorLog | ProxySecretLog;
export type ProxyLogger = (event: ProxyLogEvent) => void;

export function formatLogEvent(event: ProxyLogEvent): string {
  const ts = new Date().toISOString();
  if (event.type === 'error') return `[${ts}] upstream error ${event.path}: ${event.message}`;
  if (event.type === 'secret') return `[${ts}] secret guard ${event.path} (${event.action}): ${event.rules.join(',')}`;
  const parts: string[] = [`[${ts}] ${event.method} ${event.path} → ${event.status} (${event.action})`];
  if (event.model) parts.push(`model=${event.model}`);
  if (event.tokens !== undefined) parts.push(`tokens=${event.tokens}`);
  if (event.costUsd !== undefined) parts.push(`cost=$${event.costUsd.toFixed(6)}`);
  if (event.cacheHitRatio !== undefined && event.cacheHitRatio !== null) {
    parts.push(`cache=${(event.cacheHitRatio * 100).toFixed(0)}%`);
  }
  if (event.idleExtraUsd !== undefined && event.idleExtraUsd > 0) parts.push(`cache-expired=+$${event.idleExtraUsd.toFixed(2)}`);
  if (event.repeats !== undefined && event.repeats > 1) parts.push(`repeats=${event.repeats}`);
  parts.push(`${Math.round(event.durationMs)}ms`);
  if (event.blockedBy && event.blockedBy.length > 0) parts.push(`blocked=${event.blockedBy.join(',')}`);
  if (event.newSessionCommand) parts.push(`· new session instead: ${event.newSessionCommand}`);
  return parts.join(' ');
}

export interface ProxyServerOptions {
  config: CtxraConfig;
  engine?: FinOpsEngine;
  dataDir?: string;
  cwd?: string;
  logger?: ProxyLogger;
  now?: () => number;
  /** Where Claude Code keeps its session logs, for `idleGuard.autoHandoff`. */
  claudeDir?: string;
}

export interface RunningProxy {
  server: http.Server;
  engine: FinOpsEngine;
  host: string;
  port: number;
  url: string;
  close(): Promise<void>;
}

class HttpError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

interface HandlerContext {
  secrets: RequestSecretGuard;
  config: CtxraConfig;
  engine: FinOpsEngine;
  logger: ProxyLogger;
  now: () => number;
  startedAt: number;
  upstreamBase: string;
  upstreamDisplay: string;
  claudeDir: string;
}

function parseUpstream(upstreamUrl: string): { base: string; display: string } {
  const url = new URL(upstreamUrl);
  const display = `${url.protocol}//${url.host}${url.pathname.replace(/\/+$/, '')}`;
  return { base: upstreamUrl.replace(/\/+$/, ''), display };
}

function sendJson(
  res: ServerResponse,
  status: number,
  body: unknown,
  extraHeaders: Record<string, string> = {},
  pretty = false,
): void {
  const payload = Buffer.from(`${JSON.stringify(body, null, pretty ? 2 : undefined)}\n`, 'utf8');
  if (res.headersSent) {
    res.end(payload);
    return;
  }
  res.writeHead(status, {
    'content-type': 'application/json; charset=utf-8',
    'content-length': String(payload.length),
    ...extraHeaders,
  });
  res.end(payload);
}

function errorBody(type: string, message: string, extra: Record<string, unknown> = {}): Record<string, unknown> {
  return { type: 'error', error: { type, message, ...extra } };
}

function readBody(req: IncomingMessage, maxBytes: number): Promise<Buffer> {
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = [];
    let size = 0;
    let tooLarge = false;
    req.on('data', (chunk: Buffer) => {
      if (tooLarge) return;
      size += chunk.length;
      if (size > maxBytes) {
        tooLarge = true;
        reject(new HttpError(413, `request body exceeds ${maxBytes} bytes`));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on('end', () => {
      if (!tooLarge) resolve(Buffer.concat(chunks));
    });
    req.on('error', (error) => reject(error));
  });
}

function forwardableRequestHeaders(req: IncomingMessage, bodyLength: number): OutgoingHttpHeaders {
  const headers: OutgoingHttpHeaders = {};
  for (const [name, value] of Object.entries(req.headers)) {
    if (value === undefined) continue;
    const lower = name.toLowerCase();
    if (lower === 'host' || lower === 'content-length' || lower === 'accept-encoding' || HOP_BY_HOP_HEADERS.has(lower)) {
      continue;
    }
    headers[lower] = value;
  }
  headers['content-length'] = String(bodyLength);
  // Ask for an uncompressed body so usage can be read for metering.
  headers['accept-encoding'] = 'identity';
  return headers;
}

function copyResponseHeaders(headers: IncomingHttpHeaders, drop: Set<string>): OutgoingHttpHeaders {
  const out: OutgoingHttpHeaders = {};
  for (const [name, value] of Object.entries(headers)) {
    if (value === undefined) continue;
    const lower = name.toLowerCase();
    if (HOP_BY_HOP_HEADERS.has(lower) || drop.has(lower)) continue;
    out[lower] = value;
  }
  return out;
}

/** Text the model produced in one stream event, for the shapes Ctxra meters. */
function outputTextOf(payload: Record<string, unknown>): string {
  if (typeof payload.delta === 'string') return payload.delta; // OpenAI Responses `*.delta`
  const parts: unknown[] = [];
  if (isRecord(payload.delta)) parts.push(payload.delta.text, payload.delta.thinking, payload.delta.partial_json);
  if (Array.isArray(payload.choices)) {
    for (const choice of payload.choices) {
      if (!isRecord(choice) || !isRecord(choice.delta)) continue;
      parts.push(choice.delta.content, choice.delta.reasoning_content);
      if (!Array.isArray(choice.delta.tool_calls)) continue;
      for (const call of choice.delta.tool_calls) {
        if (isRecord(call) && isRecord(call.function)) parts.push(call.function.name, call.function.arguments);
      }
    }
  }
  return parts.filter((part) => typeof part === 'string').join('');
}

/**
 * Reads usage out of an SSE stream line by line, so streams of any length are
 * metered. Understands Anthropic `message_start` / `message_delta`, OpenAI chat
 * final chunks, and OpenAI Responses `response.completed` events, and counts the
 * streamed text for when the provider's final numbers never arrive.
 */
export class SseUsageMeter {
  private readonly decoder = new StringDecoder('utf8');
  private readonly merged: Record<string, unknown> = {};
  private readonly output = new TokenCounter();
  private line = '';
  private skipping = false;
  private found = false;
  private ended = false;

  push(chunk: Buffer): void {
    const parts = this.decoder.write(chunk).split('\n');
    const last = parts.pop() ?? '';
    for (const part of parts) {
      if (!this.skipping) this.consumeLine(this.line + part);
      this.line = '';
      this.skipping = false;
    }
    if (!this.skipping) this.line += last;
    if (this.line.length > MAX_SSE_LINE_CHARS) {
      this.line = '';
      this.skipping = true;
    }
  }

  private flush(): void {
    this.consumeLine(this.line);
    this.line = '';
  }

  /** The provider sent its last event, so nothing is missing even if the client hangs up now. */
  hasEnded(): boolean {
    this.flush();
    return this.ended;
  }

  /** Usage the provider reported so far, or null. */
  reported(): NormalizedUsage | null {
    this.flush();
    return this.found ? normalizeUsage(this.merged) : null;
  }

  /** What to charge: the reported numbers, completed with estimates where the stream left gaps. */
  settle(promptTokens: number, interrupted: boolean): { normalizedUsage: NormalizedUsage; usageEstimated: boolean } {
    const reported = this.reported();
    const outputTokens = this.output.tokens;
    if (reported === null) {
      return { normalizedUsage: { ...normalizeUsage(null), inputTokens: promptTokens, outputTokens }, usageEstimated: true };
    }
    // The final output count comes last, so a cut stream only has the placeholder from its start.
    if (interrupted && outputTokens > reported.outputTokens) {
      return { normalizedUsage: { ...reported, outputTokens }, usageEstimated: true };
    }
    return { normalizedUsage: reported, usageEstimated: false };
  }

  private consumeLine(line: string): void {
    const trimmed = line.trim();
    if (!trimmed.startsWith('data:')) return;
    const data = trimmed.slice(5).trim();
    if (data === '[DONE]') this.ended = true;
    let payload: unknown;
    try {
      payload = JSON.parse(data);
    } catch {
      return; // Non-JSON event payload — ignore.
    }
    if (!isRecord(payload)) return;
    if (payload.type === 'message_stop' || payload.type === 'response.completed') this.ended = true;
    this.output.add(outputTextOf(payload));
    const candidates: unknown[] = [
      payload.usage,
      isRecord(payload.message) ? payload.message.usage : undefined,
      isRecord(payload.response) ? payload.response.usage : undefined,
    ];
    for (const candidate of candidates) {
      if (!isRecord(candidate)) continue;
      this.found = true;
      for (const key of USAGE_KEYS) {
        if (candidate[key] !== undefined) this.merged[key] = candidate[key];
      }
    }
  }
}

/** Usage reported in a complete SSE text, or null. */
export function extractSseUsage(text: string): NormalizedUsage | null {
  const meter = new SseUsageMeter();
  meter.push(Buffer.from(text, 'utf8'));
  return meter.reported();
}

interface PromSample {
  labels?: Record<string, string>;
  value: number;
}

function promLabels(labels?: Record<string, string>): string {
  if (!labels) return '';
  const inner = Object.entries(labels)
    .map(([k, v]) => `${k}="${String(v).replace(/\\/g, '\\\\').replace(/"/g, '\\"')}"`)
    .join(',');
  return inner === '' ? '' : `{${inner}}`;
}

function promNumber(value: number): string {
  return Number.isFinite(value) ? String(value) : '0';
}

/** Prometheus text exposition (version 0.0.4) for a FinOps snapshot. */
export function renderPrometheus(snap: FinOpsSnapshot): string {
  const lines: string[] = [];
  const family = (name: string, help: string, type: 'counter' | 'gauge', samples: PromSample[]): void => {
    lines.push(`# HELP ${name} ${help}`);
    lines.push(`# TYPE ${name} ${type}`);
    for (const sample of samples) lines.push(`${name}${promLabels(sample.labels)} ${promNumber(sample.value)}`);
  };

  family('ctxra_requests_total', 'Total requests seen by the proxy (metered and blocked).', 'counter', [
    { value: snap.requestStats.total },
  ]);
  family('ctxra_requests_completed_total', 'Requests forwarded upstream that completed.', 'counter', [
    { value: snap.requestStats.completed },
  ]);
  family('ctxra_requests_blocked_total', 'Requests blocked by Ctxra before reaching upstream.', 'counter', [
    { value: snap.requestStats.blocked },
  ]);
  family('ctxra_requests_errors_total', 'Requests that failed while talking to upstream.', 'counter', [
    { value: snap.requestStats.errors },
  ]);
  family('ctxra_requests_warned_total', 'Requests forwarded with at least one warning.', 'counter', [
    { value: snap.requestStats.warned },
  ]);
  family('ctxra_tokens_total', 'Estimated/observed tokens by kind.', 'counter', [
    { labels: { kind: 'input' }, value: snap.tokens.input },
    { labels: { kind: 'output' }, value: snap.tokens.output },
    { labels: { kind: 'cache_read' }, value: snap.tokens.cacheRead },
    { labels: { kind: 'cache_creation' }, value: snap.tokens.cacheCreation },
  ]);
  family('ctxra_cost_usd_total', 'Estimated spend in USD using the configured price table.', 'counter', [
    { value: snap.costUsd },
  ]);
  if (snap.cache.hitRatio !== null) {
    family('ctxra_prompt_cache_hit_ratio', 'Provider-reported prompt-cache hit ratio (cache_read / prompt tokens).', 'gauge', [
      { value: snap.cache.hitRatio },
    ]);
  }
  family('ctxra_prompt_cache_hit_ratio_estimated', 'Estimated cache hit ratio from repeated prefixes.', 'gauge', [
    { value: snap.cache.estimatedHitRatio },
  ]);
  family('ctxra_duplicate_context_tokens_total', 'Prefix tokens resent after being seen in the last 30 minutes.', 'counter', [
    { value: snap.duplicateContext.duplicateTokens },
  ]);
  family('ctxra_duplicate_context_ratio', 'Duplicate prefix tokens / all prefix tokens.', 'gauge', [
    { value: snap.duplicateContext.duplicateRatio },
  ]);
  family('ctxra_loops_detected_total', 'Loop-guard hits (warn + block).', 'counter', [{ value: snap.loops.detected }]);
  family('ctxra_loops_warned_total', 'Loop-guard warnings.', 'counter', [{ value: snap.loops.warned }]);
  family('ctxra_loops_blocked_total', 'Loop-guard blocks.', 'counter', [{ value: snap.loops.blocked }]);
  family('ctxra_cache_expired_warned_total', 'Requests that continued a session after its prompt cache expired.', 'counter', [{ value: snap.idle.warned }]);
  family('ctxra_cache_expired_paused_total', 'Requests paused once because the prompt cache had expired.', 'counter', [{ value: snap.idle.paused }]);
  family('ctxra_cache_expired_extra_usd_total', 'Estimated extra USD for writing expired context to the cache again.', 'counter', [{ value: snap.idle.extraUsd }]);
  family('ctxra_budget_ratio', 'Current usage as a fraction of each cap (1 = cap reached).', 'gauge', [
    { labels: { window: 'daily_tokens' }, value: snap.budget.ratios.dailyTokens },
    { labels: { window: 'monthly_tokens' }, value: snap.budget.ratios.monthlyTokens },
    { labels: { window: 'daily_usd' }, value: snap.budget.ratios.dailyUsd },
    { labels: { window: 'monthly_usd' }, value: snap.budget.ratios.monthlyUsd },
  ]);
  family('ctxra_budget_action', 'Current budget verdict as a one-hot gauge.', 'gauge', [
    { labels: { action: 'allow' }, value: snap.budget.action === 'allow' ? 1 : 0 },
    { labels: { action: 'warn' }, value: snap.budget.action === 'warn' ? 1 : 0 },
    { labels: { action: 'block' }, value: snap.budget.action === 'block' ? 1 : 0 },
  ]);
  family('ctxra_build_info', 'Ctxra build information.', 'gauge', [
    { labels: { version: snap.version }, value: 1 },
  ]);

  return `${lines.join('\n')}\n`;
}

function renderSecretCounts(secrets: RequestSecretGuard): string {
  const name = 'ctxra_secret_requests_total';
  return `# HELP ${name} Requests in which a credential was found.\n# TYPE ${name} counter\n${name}{action="warn"} ${secrets.warned}\n${name}{action="block"} ${secrets.blocked}\n`;
}

export function buildProxyHandler(options: ProxyServerOptions): {
  handler: http.RequestListener;
  engine: FinOpsEngine;
  startedAt: number;
} {
  const engine =
    options.engine ??
    new FinOpsEngine({
      config: options.config,
      cwd: options.cwd,
      dataDir: options.dataDir,
      now: options.now,
      onError: (error, context) => {
        options.logger?.({ type: 'error', path: context, message: error instanceof Error ? error.message : String(error) });
      },
    });
  const config = engine.config;
  const logger: ProxyLogger = options.logger ?? (() => {});
  const now = options.now ?? Date.now;
  const startedAt = now();
  const upstream = parseUpstream(config.proxy.upstreamUrl);

  const ctx: HandlerContext = {
    config,
    engine,
    logger,
    now,
    startedAt,
    secrets: new RequestSecretGuard(config.secretGuard.mode, engine.dataDir, (error, context) => {
      logger({ type: 'error', path: context, message: error instanceof Error ? error.message : String(error) });
    }),
    upstreamBase: upstream.base,
    upstreamDisplay: upstream.display,
    claudeDir: options.claudeDir ?? claudeConfigDir(process.env),
  };

  const handler = (req: IncomingMessage, res: ServerResponse): void => {
    const method = req.method ?? 'GET';
    let parsed: URL;
    try {
      parsed = new URL(req.url ?? '/', 'http://ctxra.local');
    } catch {
      sendJson(res, 400, errorBody('ctxra_bad_request', 'Malformed request URL'));
      return;
    }

    if (method === 'GET' && parsed.pathname === '/health') {
      handleHealth(res, ctx);
      return;
    }
    if (method === 'GET' && parsed.pathname === '/metrics') {
      handleMetrics(res, parsed, ctx);
      return;
    }
    if (method === 'GET' && parsed.pathname === '/') {
      sendJson(
        res,
        200,
        {
          service: 'ctxra',
          version: CTXRA_VERSION,
          description: 'Local token FinOps, loop guard, and handoff control plane for coding agents',
          endpoints: ['GET /health', 'GET /metrics', 'GET /metrics?format=prometheus', 'POST /v1/messages', 'POST /v1/chat/completions', 'POST /v1/responses'],
        },
        {},
        true,
      );
      return;
    }
    if (method === 'POST' && METERED_PATHS.has(parsed.pathname)) {
      handleMetered(req, res, parsed, ctx).catch((error: unknown) => {
        logger({ type: 'error', path: parsed.pathname, message: error instanceof Error ? error.message : String(error) });
        if (!res.headersSent) sendJson(res, 500, errorBody('ctxra_internal_error', 'Ctxra proxy failed to handle the request'));
        else res.destroy();
      });
      return;
    }
    handlePassthrough(req, res, parsed, ctx).catch((error: unknown) => {
      logger({ type: 'error', path: parsed.pathname, message: error instanceof Error ? error.message : String(error) });
      if (!res.headersSent) sendJson(res, 502, errorBody('ctxra_upstream_error', 'Ctxra proxy failed to reach upstream'));
      else res.destroy();
    });
  };

  return { handler, engine, startedAt };
}

function handleHealth(res: ServerResponse, ctx: HandlerContext): void {
  const snap = ctx.engine.snapshot();
  sendJson(
    res,
    200,
    {
      status: 'ok',
      service: 'ctxra',
      role: 'proxy',
      version: CTXRA_VERSION,
      uptimeSeconds: Math.round(((ctx.now() - ctx.startedAt) / 1000) * 10) / 10,
      now: new Date(ctx.now()).toISOString(),
      upstream: ctx.upstreamDisplay,
      dataDir: ctx.engine.dataDir,
      ledger: ctx.engine.ledgerPath,
      budget: {
        action: snap.budget.action,
        dayKey: snap.budget.usage.dayKey,
        monthKey: snap.budget.usage.monthKey,
        ratios: snap.budget.ratios,
      },
      pricing: snap.pricing.note,
    },
    {},
    true,
  );
}

function handleMetrics(res: ServerResponse, parsed: URL, ctx: HandlerContext): void {
  const format = parsed.searchParams.get('format') ?? 'json';
  const snap = ctx.engine.snapshot();
  if (format === 'prometheus' || format === 'prom') {
    const text = renderPrometheus(snap) + renderSecretCounts(ctx.secrets);
    res.writeHead(200, {
      'content-type': 'text/plain; version=0.0.4; charset=utf-8',
      'content-length': String(Buffer.byteLength(text)),
    });
    res.end(text);
    return;
  }
  sendJson(
    res,
    200,
    {
      ...snap,
      secretGuard: { mode: ctx.secrets.mode, warned: ctx.secrets.warned, blocked: ctx.secrets.blocked },
      proxy: {
        uptimeSeconds: Math.round(((ctx.now() - ctx.startedAt) / 1000) * 10) / 10,
        upstream: ctx.upstreamDisplay,
        ledger: ctx.engine.ledgerPath,
      },
    },
    {},
    true,
  );
}

/** Claude Code sends the first two headers; Codex sends `session-id`. */
function callerOf(headers: IncomingHttpHeaders): Caller {
  return {
    sessionId: cleanId(headers['x-claude-code-session-id']) ?? cleanId(headers['session-id']),
    agentId: cleanId(headers['x-claude-code-agent-id']),
  };
}

/**
 * Checks a request for credentials. Returns true when the request was answered here
 * and must not reach the provider. A warning goes into a header of the answer.
 */
function stopForSecrets(req: IncomingMessage, res: ServerResponse, parsed: URL, body: unknown, ctx: HandlerContext): boolean {
  const secrets = ctx.secrets.check(body, callerOf(req.headers).sessionId, ctx.now());
  if (secrets === null) return false;
  const { action, rules, count } = secrets;
  if (secrets.isNew) ctx.logger({ type: 'secret', path: parsed.pathname, action, rules });
  res.setHeader('x-ctxra-secret-guard', `${action}; count=${count}; rules=${rules.join(',')}`);
  if (action === 'warn') return false;
  // Agents do not retry a 403 with this header, so the message reaches the user at once.
  sendJson(res, 403, errorBody('ctxra_secret_blocked', secretBlockMessage(rules)), {
    'x-ctxra-action': 'block',
    'x-ctxra-reasons': 'secret_detected',
    'x-should-retry': 'false',
  });
  return true;
}

async function handleMetered(
  req: IncomingMessage,
  res: ServerResponse,
  parsed: URL,
  ctx: HandlerContext,
): Promise<void> {
  const started = ctx.now();
  let raw: Buffer;
  try {
    raw = await readBody(req, MAX_REQUEST_BODY_BYTES);
  } catch (error) {
    if (error instanceof HttpError) {
      sendJson(res, error.status, errorBody('ctxra_bad_request', error.message));
      return;
    }
    throw error;
  }

  let body: unknown;
  try {
    body = JSON.parse(raw.toString('utf8'));
  } catch {
    sendJson(res, 400, errorBody('invalid_request_error', 'Ctxra proxy expects a JSON request body'));
    return;
  }

  if (stopForSecrets(req, res, parsed, body, ctx)) return;
  const decision = ctx.engine.preflight(body, callerOf(req.headers));

  if (decision.action === 'block') {
    const blocking = decision.reasons.filter((reason) => reason.action === 'block');
    const blockedBy = blocking.map((reason) => reason.code);
    // Agents retry a 429 on their own, which would skip past the pause before the user sees it.
    const paused = blockedBy.every((code) => code === 'cache_expired');
    const status = paused ? 403 : 429;
    if (paused && ctx.config.idleGuard.autoHandoff) autoHandoff(decision, body, ctx, parsed.pathname);
    ctx.engine.record(decision, { outcome: 'blocked', httpStatus: status });
    ctx.logger({
      type: 'request',
      method: req.method ?? 'POST',
      path: parsed.pathname,
      status,
      action: 'block',
      model: decision.features.model,
      tokens: 0,
      costUsd: 0,
      cacheHitRatio: null,
      repeats: decision.loop.repeats,
      idleExtraUsd: decision.idle.extraUsd,
      newSessionCommand: newSessionCommandOf(decision, ctx),
      durationMs: ctx.now() - started,
      blockedBy,
    });

    const isLoop = blockedBy.some((code) => code.startsWith('loop_'));
    if (paused) {
      const packet = decision.idle.handoffId === null ? 'a handoff packet' : 'the handoff packet that is ready';
      const message = `Ctxra paused this request once: ${blocking[0]!.message}. Send it again to continue, or start a new session from ${packet}, made on this computer without a model. In the project folder: ${newSessionCommandOf(decision, ctx)} — Asking this session to write the packet costs the same as continuing.`;
      sendJson(res, status, errorBody('ctxra_paused', message, { reasons: decision.reasons }), {
        ...actionHeadersOf(decision),
        'x-should-retry': 'false',
      });
      return;
    }
    const advice = isLoop
      ? 'Tell the agent to try something else, or change loopGuard in .ctxra/config.json and restart the proxy.'
      : 'Raise the cap in .ctxra/config.json and restart the proxy, or wait for the cap to reset.';
    const message = `Ctxra blocked this request: ${blocking.map((reason) => reason.message).join('; ')}. ${advice}`;
    sendJson(res, status, errorBody('ctxra_blocked', message, { reasons: decision.reasons }), {
      'x-ctxra-action': 'block',
      'x-ctxra-reasons': decision.reasons.map((reason) => reason.code).join(','),
      'x-ctxra-request-hash': shortHash(decision.features.requestHash),
      'retry-after': isLoop ? '10' : '60',
      // Without this Claude Code waits and retries for minutes, and never shows the message.
      'x-should-retry': 'false',
    });
    return;
  }

  await forwardMetered(req, res, parsed, raw, decision, ctx, started);
}

/** Has a packet ready for a paused session. The pause works without one, so a failure is only logged. */
function autoHandoff(decision: PreflightResult, body: unknown, ctx: HandlerContext, pathname: string): void {
  if (decision.idle.handoffId !== null) return; // drafted before a restart of the proxy
  const { sessionId, agentId } = decision.caller;
  try {
    const store = new HandoffStore(path.join(ctx.engine.dataDir, 'handoffs.jsonl'));
    const packet = draftIdleHandoff(sessionId!, agentId === null ? typedRequestOf(body) : '', ctx.claudeDir, store, ctx.now());
    if (packet) ctx.engine.attachHandoff(decision, packet.id);
  } catch (error) {
    ctx.logger({ type: 'error', path: pathname, message: `no handoff packet: ${error instanceof Error ? error.message : String(error)}` });
  }
}

function newSessionCommandOf({ caller, idle }: PreflightResult, ctx: HandlerContext): string | undefined {
  if (idle.extraUsd === 0 || caller.sessionId === null) return undefined;
  return newSessionCommand(caller.sessionId, idle.handoffId === null ? undefined : { id: idle.handoffId, dataDir: ctx.engine.dataDir });
}

function actionHeadersOf(decision: PreflightResult): Record<string, string> {
  const headers: Record<string, string> = {
    'x-ctxra-action': decision.action,
    'x-ctxra-request-hash': shortHash(decision.features.requestHash),
    'x-ctxra-est-input-tokens': String(decision.features.promptTokens),
  };
  if (decision.reasons.length > 0) headers['x-ctxra-reasons'] = decision.reasons.map((reason) => reason.code).join(',');
  const { idle } = decision;
  if (idle.extraUsd > 0) {
    const minutes = (ms: number): number => Math.floor(ms / 60_000);
    headers['x-ctxra-cache-ttl-warn'] =
      `expired; idle-minutes=${minutes(idle.idleMs)}; ttl-minutes=${minutes(idle.ttlMs)}; tokens=${idle.tokens}; extra-usd=${idle.extraUsd.toFixed(2)}`;
  }
  return headers;
}

function forwardMetered(
  req: IncomingMessage,
  res: ServerResponse,
  parsed: URL,
  raw: Buffer,
  decision: PreflightResult,
  ctx: HandlerContext,
  started: number,
): Promise<void> {
  const target = new URL(`${ctx.upstreamBase}${parsed.pathname}${parsed.search}`);
  const transport = target.protocol === 'https:' ? https : http;
  const headers = forwardableRequestHeaders(req, raw.length);

  const actionHeaders = actionHeadersOf(decision);

  return new Promise<void>((resolve) => {
    let settled = false;
    const finish = (): void => {
      if (settled) return;
      settled = true;
      resolve();
    };

    const upstreamReq = transport.request(target, { method: req.method ?? 'POST', headers }, (upRes) => {
      const status = upRes.statusCode ?? 502;
      const contentType = String(upRes.headers['content-type'] ?? '');
      const isSse = contentType.includes('text/event-stream');

      const outHeaders = copyResponseHeaders(upRes.headers, new Set(['content-length']));
      Object.assign(outHeaders, actionHeaders);

      const recordAndLog = (outcome: 'completed' | 'error', usage: Partial<RecordOptions> = {}): void => {
        const rec = ctx.engine.record(decision, { ...usage, outcome, httpStatus: status });
        ctx.logger({
          type: 'request',
          method: req.method ?? 'POST',
          path: parsed.pathname,
          status,
          action: decision.action,
          model: decision.features.model,
          tokens: rec.tokens,
          costUsd: rec.costUsd,
          cacheHitRatio: rec.cacheHitRatio,
          repeats: decision.loop.repeats,
          idleExtraUsd: decision.idle.extraUsd,
      newSessionCommand: newSessionCommandOf(decision, ctx),
          durationMs: ctx.now() - started,
        });
      };

      if (isSse) {
        res.writeHead(status, outHeaders);
        const meter = new SseUsageMeter();
        upRes.on('data', (chunk: Buffer) => {
          if (!res.writableEnded) res.write(chunk);
          meter.push(chunk);
        });
        upRes.on('end', () => {
          if (status >= 400) recordAndLog('error');
          else recordAndLog('completed', meter.settle(decision.features.promptTokens, false));
          if (!res.writableEnded) res.end();
          finish();
        });
        upRes.on('error', (error: Error) => {
          if (!res.writableEnded) res.destroy();
          ctx.logger({ type: 'error', path: parsed.pathname, message: error.message });
          // The provider bills what it already produced, also when the client stops listening.
          const interrupted = !meter.hasEnded();
          if (status >= 400) recordAndLog('error');
          else recordAndLog(interrupted ? 'error' : 'completed', meter.settle(decision.features.promptTokens, interrupted));
          finish();
        });
        return;
      }

      const chunks: Buffer[] = [];
      let captured = 0;
      let overflowed = false;
      upRes.on('data', (chunk: Buffer) => {
        if (captured < MAX_RESPONSE_CAPTURE_BYTES) {
          chunks.push(chunk);
          captured += chunk.length;
        } else {
          overflowed = true;
        }
      });
      upRes.on('end', () => {
        const buf = Buffer.concat(chunks);
        let usage: unknown = null;
        let outputTokensEst = 0;
        if (!overflowed && contentType.includes('json')) {
          try {
            const parsedBody: unknown = JSON.parse(buf.toString('utf8'));
            if (isRecord(parsedBody)) {
              usage = parsedBody.usage;
              const output = parsedBody.content ?? parsedBody.choices ?? parsedBody.output;
              if (!isRecord(usage) && output !== undefined) outputTokensEst = estimateTokens(canonicalJson(output));
            }
          } catch {
            usage = null;
          }
        }
        const outcome = status >= 400 ? 'error' : 'completed';
        const rec = ctx.engine.record(decision, { usage, outputTokensEst, outcome, httpStatus: status });
        ctx.logger({
          type: 'request',
          method: req.method ?? 'POST',
          path: parsed.pathname,
          status,
          action: decision.action,
          model: decision.features.model,
          tokens: rec.tokens,
          costUsd: rec.costUsd,
          cacheHitRatio: rec.cacheHitRatio,
          repeats: decision.loop.repeats,
          idleExtraUsd: decision.idle.extraUsd,
      newSessionCommand: newSessionCommandOf(decision, ctx),
          durationMs: ctx.now() - started,
        });
        outHeaders['content-length'] = String(buf.length);
        outHeaders['x-ctxra-cost-usd'] = rec.costUsd.toFixed(6);
        if (rec.cacheHitRatio !== null) outHeaders['x-ctxra-cache-hit-ratio'] = rec.cacheHitRatio.toFixed(3);
        outHeaders['x-ctxra-budget-action'] = ctx.engine.budgetStatus().action;
        if (res.headersSent) {
          res.end(buf);
        } else {
          res.writeHead(status, outHeaders);
          res.end(buf);
        }
        finish();
      });
      upRes.on('error', (error: Error) => {
        ctx.logger({ type: 'error', path: parsed.pathname, message: error.message });
        if (!settled) recordAndLog('error');
        if (!res.headersSent) {
          sendJson(res, 502, errorBody('ctxra_upstream_error', `Upstream stream failed: ${error.message}`), actionHeaders);
        } else if (!res.writableEnded) {
          res.destroy();
        }
        finish();
      });
    });

    upstreamReq.setTimeout(ctx.config.proxy.timeoutMs, () => {
      upstreamReq.destroy(new Error(`upstream timeout after ${ctx.config.proxy.timeoutMs}ms`));
    });

    upstreamReq.on('error', (error: Error) => {
      if (settled) return;
      ctx.logger({ type: 'error', path: parsed.pathname, message: error.message });
      if (!res.headersSent) {
        ctx.engine.record(decision, { usage: null, outcome: 'error', httpStatus: 502 });
        sendJson(
          res,
          502,
          errorBody('ctxra_upstream_error', `Ctxra could not reach upstream ${ctx.upstreamDisplay}: ${error.message}`),
          actionHeaders,
        );
      } else if (!res.writableEnded) {
        res.destroy();
      }
      finish();
    });

    res.on('close', () => {
      if (!res.writableFinished && !settled) {
        upstreamReq.destroy(new Error('client disconnected'));
      }
    });

    upstreamReq.end(raw);
  });
}

async function handlePassthrough(
  req: IncomingMessage,
  res: ServerResponse,
  parsed: URL,
  ctx: HandlerContext,
): Promise<void> {
  let raw: Buffer;
  try {
    raw = await readBody(req, MAX_REQUEST_BODY_BYTES);
  } catch (error) {
    if (error instanceof HttpError) {
      sendJson(res, error.status, errorBody('ctxra_bad_request', error.message));
      return;
    }
    throw error;
  }

  if (ctx.secrets.mode !== 'off' && raw.length > 0) {
    let body: unknown = raw.toString('utf8');
    try {
      body = JSON.parse(body as string);
    } catch {
      // not JSON: check the text as it is
    }
    if (stopForSecrets(req, res, parsed, body, ctx)) return;
  }

  const target = new URL(`${ctx.upstreamBase}${parsed.pathname}${parsed.search}`);
  const transport = target.protocol === 'https:' ? https : http;
  const headers = forwardableRequestHeaders(req, raw.length);

  await new Promise<void>((resolve) => {
    let settled = false;
    const finish = (): void => {
      if (settled) return;
      settled = true;
      resolve();
    };

    const upstreamReq = transport.request(target, { method: req.method ?? 'GET', headers }, (upRes) => {
      const status = upRes.statusCode ?? 502;
      const outHeaders = copyResponseHeaders(upRes.headers, new Set());
      outHeaders['x-ctxra'] = 'passthrough';
      res.writeHead(status, outHeaders);
      upRes.pipe(res);
      upRes.on('end', finish);
      upRes.on('error', finish);
    });

    upstreamReq.setTimeout(ctx.config.proxy.timeoutMs, () => {
      upstreamReq.destroy(new Error(`upstream timeout after ${ctx.config.proxy.timeoutMs}ms`));
    });

    upstreamReq.on('error', (error: Error) => {
      ctx.logger({ type: 'error', path: parsed.pathname, message: error.message });
      if (!res.headersSent) {
        sendJson(res, 502, errorBody('ctxra_upstream_error', `Ctxra could not reach upstream ${ctx.upstreamDisplay}: ${error.message}`));
      } else if (!res.writableEnded) {
        res.destroy();
      }
      finish();
    });

    res.on('close', () => {
      if (!res.writableFinished) upstreamReq.destroy(new Error('client disconnected'));
    });

    if (raw.length > 0) upstreamReq.end(raw);
    else upstreamReq.end();
  });
}

/**
 * Start the local proxy. Pass `port: 0` in tests to bind an ephemeral port.
 */
export async function startProxyServer(
  options: ProxyServerOptions & { port?: number; host?: string },
): Promise<RunningProxy> {
  const { handler, engine } = buildProxyHandler(options);
  const config = engine.config;
  const host = options.host ?? config.proxy.host;
  const port = options.port ?? config.proxy.port;

  const server = http.createServer(handler);
  await new Promise<void>((resolve, reject) => {
    const onError = (error: Error): void => {
      server.off('listening', onListening);
      reject(error);
    };
    const onListening = (): void => {
      server.off('error', onError);
      resolve();
    };
    server.once('error', onError);
    server.once('listening', onListening);
    server.listen(port, host);
  });

  const address = server.address();
  const actualPort = typeof address === 'object' && address !== null ? address.port : port;
  const displayHost = host === '0.0.0.0' || host === '::' ? '127.0.0.1' : host;

  return {
    server,
    engine,
    host,
    port: actualPort,
    url: `http://${displayHost}:${actualPort}`,
    close: () =>
      new Promise<void>((resolve, reject) => {
        server.close((error) => (error ? reject(error) : resolve()));
        server.closeAllConnections();
      }),
  };
}
