import { createHash } from 'node:crypto';

/**
 * Cheap, deterministic token estimate used for budgeting and metrics.
 *
 * - ASCII text: ~4 characters per token (a common BPE rule of thumb).
 * - Non-ASCII text (CJK etc.): ~1 token per character (conservative).
 *
 * It is intentionally not a real tokenizer: Ctxra must run with zero runtime
 * dependencies, and provider-reported usage is always preferred whenever it
 * is available.
 */
export function estimateTokens(text: string): number {
  const counter = new TokenCounter();
  counter.add(text);
  return counter.tokens;
}

/** Same estimate for text that arrives in pieces (a stream), without keeping the text. */
export class TokenCounter {
  private ascii = 0;
  private nonAscii = 0;

  add(text: string): void {
    for (const ch of text) {
      const cp = ch.codePointAt(0);
      if (cp !== undefined && cp <= 0x7f) this.ascii += 1;
      else this.nonAscii += 1;
    }
  }

  get tokens(): number {
    return Math.ceil(this.ascii / 4 + this.nonAscii);
  }
}

function normalizeForJson(value: unknown): unknown {
  if (value === null || typeof value !== 'object') {
    if (typeof value === 'number' && !Number.isFinite(value)) return null;
    if (typeof value === 'bigint') return value.toString();
    return value;
  }
  if (Array.isArray(value)) return value.map((item) => normalizeForJson(item));
  const source = value as Record<string, unknown>;
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(source).sort()) {
    const v = source[key];
    if (v === undefined) continue;
    out[key] = normalizeForJson(v);
  }
  return out;
}

/**
 * JSON with object keys sorted recursively, so equal values always produce
 * byte-identical strings (used for hashing requests, prefixes, and steps).
 */
export function canonicalJson(value: unknown): string {
  const normalized = normalizeForJson(value);
  return normalized === undefined ? 'null' : JSON.stringify(normalized);
}

export function sha256Hex(input: string): string {
  return createHash('sha256').update(input, 'utf8').digest('hex');
}

/** Short, log-friendly hash prefix. */
export function shortHash(hash: string, length = 12): string {
  return hash.slice(0, length);
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}
