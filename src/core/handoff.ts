import { randomBytes } from 'node:crypto';
import { estimateTokens, isRecord } from './tokens.js';

export const HANDOFF_VERSION = 1 as const;
export const DEFAULT_HANDOFF_TOKEN_BUDGET = 2000;

export type HandoffPriority = 'high' | 'medium' | 'low';

export interface TouchedFile {
  path: string;
  change?: string;
  why?: string;
}

export interface HandoffDecision {
  decision: string;
  rationale?: string;
  alternatives?: string[];
}

export interface FailedAttempt {
  attempt: string;
  error?: string;
  lesson?: string;
}

export interface NextStep {
  step: string;
  priority?: HandoffPriority;
}

export interface HandoffTokenBudget {
  /** Maximum tokens the receiving agent should spend reading this packet. */
  limit: number;
  /** Estimated tokens of the packet body (Markdown, excluding the budget line itself). */
  used: number;
  remaining: number;
}

export interface HandoffPacket {
  version: typeof HANDOFF_VERSION;
  id: string;
  createdAt: string;
  from: string;
  to?: string;
  project?: string;
  goal: string;
  touchedFiles: TouchedFile[];
  decisions: HandoffDecision[];
  failedAttempts: FailedAttempt[];
  nextSteps: NextStep[];
  openQuestions?: string[];
  tokenBudget: HandoffTokenBudget;
}

/** Input accepted by `createHandoffPacket` — strings are accepted where an object is expected. */
export interface HandoffInput {
  id?: string;
  from?: string;
  to?: string;
  project?: string;
  goal: string;
  touchedFiles?: Array<string | TouchedFile>;
  decisions?: Array<string | HandoffDecision>;
  failedAttempts?: Array<string | FailedAttempt>;
  nextSteps?: Array<string | NextStep>;
  openQuestions?: string[];
  tokenBudget?: number | { limit?: number };
}

export interface HandoffCreateOptions {
  now?: number;
  id?: string;
}

export interface HandoffValidation {
  valid: boolean;
  errors: string[];
  warnings: string[];
  estimatedTokens?: number;
}

function clean(value: unknown): string | undefined {
  if (typeof value !== 'string') return undefined;
  const trimmed = value.trim();
  return trimmed === '' ? undefined : trimmed;
}

function cleanList(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const out: string[] = [];
  for (const item of value) {
    const text = clean(item);
    if (text !== undefined) out.push(text);
  }
  return out;
}

function normalizeTouchedFiles(value: unknown): TouchedFile[] {
  if (!Array.isArray(value)) return [];
  const out: TouchedFile[] = [];
  for (const item of value) {
    if (typeof item === 'string') {
      const p = clean(item);
      if (p !== undefined) out.push({ path: p });
      continue;
    }
    if (!isRecord(item)) continue;
    const p = clean(item.path);
    if (p === undefined) continue;
    const file: TouchedFile = { path: p };
    const change = clean(item.change);
    if (change !== undefined) file.change = change;
    const why = clean(item.why);
    if (why !== undefined) file.why = why;
    out.push(file);
  }
  return out;
}

function normalizeDecisions(value: unknown): HandoffDecision[] {
  if (!Array.isArray(value)) return [];
  const out: HandoffDecision[] = [];
  for (const item of value) {
    if (typeof item === 'string') {
      const text = clean(item);
      if (text !== undefined) out.push({ decision: text });
      continue;
    }
    if (!isRecord(item)) continue;
    const decision = clean(item.decision);
    if (decision === undefined) continue;
    const normalized: HandoffDecision = { decision };
    const rationale = clean(item.rationale);
    if (rationale !== undefined) normalized.rationale = rationale;
    const alternatives = cleanList(item.alternatives);
    if (alternatives.length > 0) normalized.alternatives = alternatives;
    out.push(normalized);
  }
  return out;
}

function normalizeFailedAttempts(value: unknown): FailedAttempt[] {
  if (!Array.isArray(value)) return [];
  const out: FailedAttempt[] = [];
  for (const item of value) {
    if (typeof item === 'string') {
      const text = clean(item);
      if (text !== undefined) out.push({ attempt: text });
      continue;
    }
    if (!isRecord(item)) continue;
    const attempt = clean(item.attempt) ?? clean(item.error);
    if (attempt === undefined) continue;
    const normalized: FailedAttempt = { attempt };
    const error = clean(item.error);
    if (error !== undefined) normalized.error = error;
    const lesson = clean(item.lesson);
    if (lesson !== undefined) normalized.lesson = lesson;
    out.push(normalized);
  }
  return out;
}

function normalizeNextSteps(value: unknown): NextStep[] {
  if (!Array.isArray(value)) return [];
  const out: NextStep[] = [];
  for (const item of value) {
    if (typeof item === 'string') {
      const text = clean(item);
      if (text !== undefined) out.push({ step: text });
      continue;
    }
    if (!isRecord(item)) continue;
    const step = clean(item.step);
    if (step === undefined) continue;
    const normalized: NextStep = { step };
    if (item.priority === 'high' || item.priority === 'medium' || item.priority === 'low') {
      normalized.priority = item.priority;
    }
    out.push(normalized);
  }
  return out;
}

function readLimit(value: unknown): number {
  if (value === undefined || value === null) return DEFAULT_HANDOFF_TOKEN_BUDGET;
  let limit: unknown = value;
  if (isRecord(value)) limit = value.limit;
  if (typeof limit !== 'number' || !Number.isFinite(limit) || limit <= 0) {
    throw new Error('tokenBudget limit must be a positive number');
  }
  return Math.floor(limit);
}

/** `ho_YYYYMMDD_xxxxxx` (UTC date + 3 random bytes). */
export function generateHandoffId(now: number = Date.now()): string {
  const d = new Date(now);
  const date = `${d.getUTCFullYear()}${String(d.getUTCMonth() + 1).padStart(2, '0')}${String(d.getUTCDate()).padStart(2, '0')}`;
  return `ho_${date}_${randomBytes(3).toString('hex')}`;
}

/**
 * Build a standard handoff packet. The token budget is computed from the
 * Markdown body so it reflects what the receiving agent actually reads.
 */
export function createHandoffPacket(input: HandoffInput, options: HandoffCreateOptions = {}): HandoffPacket {
  const record = input as unknown as Record<string, unknown>;
  const now = options.now ?? Date.now();
  const goal = clean(record.goal);
  if (goal === undefined) throw new Error('Handoff input requires a non-empty "goal" string');

  const limit = readLimit(record.tokenBudget);
  const from = clean(record.from) ?? 'claude-code';
  const id = clean(options.id) ?? clean(record.id) ?? generateHandoffId(now);

  const packet: HandoffPacket = {
    version: HANDOFF_VERSION,
    id,
    createdAt: new Date(now).toISOString(),
    from,
    goal,
    touchedFiles: normalizeTouchedFiles(record.touchedFiles),
    decisions: normalizeDecisions(record.decisions),
    failedAttempts: normalizeFailedAttempts(record.failedAttempts),
    nextSteps: normalizeNextSteps(record.nextSteps),
    tokenBudget: { limit, used: 0, remaining: limit },
  };

  const to = clean(record.to);
  if (to !== undefined) packet.to = to;
  const project = clean(record.project);
  if (project !== undefined) packet.project = project;
  const openQuestions = cleanList(record.openQuestions);
  if (openQuestions.length > 0) packet.openQuestions = openQuestions;

  const used = estimateHandoffTokens(packet);
  packet.tokenBudget = { limit, used, remaining: limit - used };
  return packet;
}

function renderMarkdown(packet: HandoffPacket, includeBudget: boolean): string {
  const lines: string[] = [];
  lines.push(`# Ctxra handoff packet · ${packet.id}`);
  lines.push('');
  lines.push(`**From:** ${packet.to ? `${packet.from} → ${packet.to}` : packet.from}`);
  if (packet.project) lines.push(`**Project:** ${packet.project}`);
  lines.push(`**Created:** ${packet.createdAt}`);
  if (includeBudget) {
    const b = packet.tokenBudget;
    lines.push(`**Token budget:** ${b.used} / ${b.limit} tokens used (${b.remaining} left)`);
  }
  lines.push('');

  lines.push('## Goal');
  lines.push('');
  lines.push(packet.goal);
  lines.push('');

  if (packet.decisions.length > 0) {
    lines.push('## Decisions');
    lines.push('');
    packet.decisions.forEach((d, index) => {
      let line = `${index + 1}. **${d.decision}**`;
      if (d.rationale) line += ` — ${d.rationale}`;
      lines.push(line);
      if (d.alternatives && d.alternatives.length > 0) {
        lines.push(`   - Rejected: ${d.alternatives.join('; ')}`);
      }
    });
    lines.push('');
  }

  if (packet.touchedFiles.length > 0) {
    lines.push('## Touched files');
    lines.push('');
    for (const file of packet.touchedFiles) {
      let line = `- \`${file.path}\``;
      if (file.change) line += ` — ${file.change}`;
      if (file.why) line += ` *(why: ${file.why})*`;
      lines.push(line);
    }
    lines.push('');
  }

  if (packet.failedAttempts.length > 0) {
    lines.push('## Failed attempts (do not repeat)');
    lines.push('');
    for (const item of packet.failedAttempts) {
      let line = `- **${item.attempt}**`;
      if (item.error) line += ` — ${item.error}`;
      if (item.lesson) line += ` *(lesson: ${item.lesson})*`;
      lines.push(line);
    }
    lines.push('');
  }

  if (packet.nextSteps.length > 0) {
    lines.push('## Next steps');
    lines.push('');
    packet.nextSteps.forEach((item, index) => {
      const tag = item.priority ? `**[${item.priority}]** ` : '';
      lines.push(`${index + 1}. ${tag}${item.step}`);
    });
    lines.push('');
  }

  if (packet.openQuestions && packet.openQuestions.length > 0) {
    lines.push('## Open questions');
    lines.push('');
    for (const question of packet.openQuestions) lines.push(`- ${question}`);
    lines.push('');
  }

  return `${lines.join('\n').trimEnd()}\n`;
}

/** The packet as Markdown, ready to paste into the next agent's first message. */
export function handoffToMarkdown(packet: HandoffPacket): string {
  return renderMarkdown(packet, true);
}

export function handoffToJson(packet: HandoffPacket): string {
  return `${JSON.stringify(packet, null, 2)}\n`;
}

/**
 * Estimated tokens of the packet body (Markdown without the token-budget
 * line, whose digits would otherwise make the estimate self-referential).
 */
export function estimateHandoffTokens(packet: HandoffPacket): number {
  return estimateTokens(renderMarkdown(packet, false));
}

function validateTouchedFiles(value: unknown, errors: string[]): void {
  if (!Array.isArray(value)) {
    errors.push('touchedFiles must be an array');
    return;
  }
  value.forEach((item, index) => {
    if (!isRecord(item) || typeof item.path !== 'string' || item.path.trim() === '') {
      errors.push(`touchedFiles[${index}] must be an object with a non-empty path`);
      return;
    }
    if (item.change !== undefined && typeof item.change !== 'string') errors.push(`touchedFiles[${index}].change must be a string`);
    if (item.why !== undefined && typeof item.why !== 'string') errors.push(`touchedFiles[${index}].why must be a string`);
  });
}

function validateDecisions(value: unknown, errors: string[]): void {
  if (!Array.isArray(value)) {
    errors.push('decisions must be an array');
    return;
  }
  value.forEach((item, index) => {
    if (!isRecord(item) || typeof item.decision !== 'string' || item.decision.trim() === '') {
      errors.push(`decisions[${index}] must be an object with a non-empty decision`);
      return;
    }
    if (item.rationale !== undefined && typeof item.rationale !== 'string') errors.push(`decisions[${index}].rationale must be a string`);
    if (item.alternatives !== undefined && (!Array.isArray(item.alternatives) || item.alternatives.some((a) => typeof a !== 'string'))) {
      errors.push(`decisions[${index}].alternatives must be an array of strings`);
    }
  });
}

function validateFailedAttempts(value: unknown, errors: string[]): void {
  if (!Array.isArray(value)) {
    errors.push('failedAttempts must be an array');
    return;
  }
  value.forEach((item, index) => {
    if (!isRecord(item) || typeof item.attempt !== 'string' || item.attempt.trim() === '') {
      errors.push(`failedAttempts[${index}] must be an object with a non-empty attempt`);
      return;
    }
    if (item.error !== undefined && typeof item.error !== 'string') errors.push(`failedAttempts[${index}].error must be a string`);
    if (item.lesson !== undefined && typeof item.lesson !== 'string') errors.push(`failedAttempts[${index}].lesson must be a string`);
  });
}

function validateNextSteps(value: unknown, errors: string[]): void {
  if (!Array.isArray(value)) {
    errors.push('nextSteps must be an array');
    return;
  }
  value.forEach((item, index) => {
    if (!isRecord(item) || typeof item.step !== 'string' || item.step.trim() === '') {
      errors.push(`nextSteps[${index}] must be an object with a non-empty step`);
      return;
    }
    if (item.priority !== undefined && item.priority !== 'high' && item.priority !== 'medium' && item.priority !== 'low') {
      errors.push(`nextSteps[${index}].priority must be "high", "medium", or "low"`);
    }
  });
}

/** Validate a handoff packet JSON value against the v0.1 schema and token budget. */
export function validateHandoffPacket(input: unknown): HandoffValidation {
  const errors: string[] = [];
  const warnings: string[] = [];

  if (!isRecord(input)) {
    return { valid: false, errors: ['packet must be a JSON object'], warnings };
  }

  if (input.version !== HANDOFF_VERSION) errors.push(`version must be ${HANDOFF_VERSION}`);
  if (typeof input.id !== 'string' || input.id.trim() === '') errors.push('id must be a non-empty string');
  if (typeof input.createdAt !== 'string' || !Number.isFinite(Date.parse(input.createdAt))) {
    errors.push('createdAt must be an ISO timestamp');
  }
  if (typeof input.from !== 'string' || input.from.trim() === '') errors.push('from must be a non-empty string');
  if (input.to !== undefined && (typeof input.to !== 'string' || input.to.trim() === '')) {
    errors.push('to must be a non-empty string when present');
  }
  if (input.project !== undefined && typeof input.project !== 'string') errors.push('project must be a string');

  if (typeof input.goal !== 'string' || input.goal.trim() === '') {
    errors.push('goal must be a non-empty string');
  } else if (input.goal.length > 400) {
    warnings.push('goal is long — keep it to 1–3 sentences so the packet fits its token budget');
  }

  validateTouchedFiles(input.touchedFiles, errors);
  validateDecisions(input.decisions, errors);
  validateFailedAttempts(input.failedAttempts, errors);
  validateNextSteps(input.nextSteps, errors);

  if (input.openQuestions !== undefined) {
    if (!Array.isArray(input.openQuestions) || input.openQuestions.some((q) => typeof q !== 'string' || q.trim() === '')) {
      errors.push('openQuestions must be an array of non-empty strings');
    }
  }

  if (Array.isArray(input.nextSteps) && input.nextSteps.length === 0) {
    warnings.push('nextSteps is empty — tell the next agent what to do first');
  }

  const budget = input.tokenBudget;
  let limit: number | null = null;
  let storedUsed: number | null = null;
  let storedRemaining: number | null = null;
  if (!isRecord(budget)) {
    errors.push('tokenBudget must be an object like { "limit": 2000, "used": 0, "remaining": 2000 }');
  } else {
    if (typeof budget.limit === 'number' && Number.isFinite(budget.limit) && budget.limit > 0) limit = budget.limit;
    else errors.push('tokenBudget.limit must be a positive number');
    if (typeof budget.used === 'number' && Number.isFinite(budget.used) && budget.used >= 0) storedUsed = budget.used;
    else errors.push('tokenBudget.used must be a non-negative number');
    if (typeof budget.remaining === 'number' && Number.isFinite(budget.remaining)) storedRemaining = budget.remaining;
    else errors.push('tokenBudget.remaining must be a number');
  }

  let estimatedTokens: number | undefined;
  if (errors.length === 0 && limit !== null) {
    estimatedTokens = estimateHandoffTokens(input as unknown as HandoffPacket);
    if (estimatedTokens > limit) {
      errors.push(`token_budget_exceeded: packet needs ~${estimatedTokens} tokens but the limit is ${limit}`);
    }
    if (storedUsed !== null && storedUsed !== estimatedTokens) {
      warnings.push(`tokenBudget.used (${storedUsed}) is stale — the packet now estimates at ~${estimatedTokens} tokens`);
    }
    if (storedRemaining !== null && storedUsed !== null && storedRemaining !== limit - storedUsed) {
      warnings.push('tokenBudget.remaining does not equal limit - used');
    }
  }

  return { valid: errors.length === 0, errors, warnings, estimatedTokens };
}
