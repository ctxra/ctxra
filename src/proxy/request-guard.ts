import fs from 'node:fs';
import path from 'node:path';
import { randomBytes } from 'node:crypto';
import { createSecretGuard, DEFAULT_PATTERNS, isPlaceholder } from '../core/secret-guard.js';
import { sha256Hex } from '../core/tokens.js';
import type { SecretGuardMode } from '../core/config.js';

/** Rules precise enough to stop a request. The others also match harmless text, so they only warn. */
const BLOCKING_RULES: ReadonlySet<string> = new Set([
  'private_key_block',
  'anthropic_key',
  'openai_key',
  'github_token',
  'aws_access_key',
  'google_api_key',
  'slack_token',
]);

export interface RequestSecrets {
  action: 'warn' | 'block';
  /** Rule ids, in the order of the rule table. */
  rules: string[];
  /** Different values found. */
  count: number;
  /** False when this session's findings were already reported. */
  isNew: boolean;
}

/** One line of security-audit.jsonl. It never holds the value itself. */
export interface SecurityAuditRecord {
  ts: string;
  action: 'warn' | 'block';
  rule: string;
  /** First 8 hex digits of SHA-256 over a random value of this computer and the secret. */
  hash: string;
  sessionId: string | null;
}

function eachString(node: unknown, visit: (text: string) => void): void {
  if (typeof node === 'string') visit(node);
  else if (typeof node === 'object' && node !== null) for (const item of Object.values(node)) eachString(item, visit);
}

/** Looks for credentials in a request before it leaves this computer. */
export class RequestSecretGuard {
  warned = 0;
  blocked = 0;
  readonly auditPath: string;
  private readonly saltPath: string;
  private readonly guard = createSecretGuard();
  private readonly reported = new Set<string>();
  private salt = '';

  constructor(
    readonly mode: SecretGuardMode,
    dataDir: string,
    private readonly onError: (error: unknown, context: string) => void,
  ) {
    this.auditPath = path.join(dataDir, 'security-audit.jsonl');
    this.saltPath = path.join(dataDir, 'secret-guard.salt');
  }

  /** `body` is parsed JSON, or the raw text of any other body. */
  check(body: unknown, sessionId: string | null, now: number): RequestSecrets | null {
    if (this.mode === 'off') return null;
    const found = new Map<string, string>(); // value -> rule
    eachString(body, (text) => {
      for (const { patternId, index, length } of this.guard.scan(text)) {
        const value = text.slice(index, index + length);
        if (!found.has(value) && !isPlaceholder(value)) found.set(value, patternId);
      }
    });
    if (found.size === 0) return null;

    const seen = new Set(found.values());
    const rules = DEFAULT_PATTERNS.map((pattern) => pattern.id).filter((id) => seen.has(id));
    const action = this.mode === 'block' && rules.some((rule) => BLOCKING_RULES.has(rule)) ? 'block' : 'warn';
    if (action === 'block') this.blocked += 1;
    else this.warned += 1;
    return { action, rules, count: found.size, isNew: this.audit(found, action, sessionId, now) };
  }

  /** The conversation is sent again with every request, so each finding is written once per session. */
  private audit(found: Map<string, string>, action: 'warn' | 'block', sessionId: string | null, now: number): boolean {
    const lines: string[] = [];
    for (const [value, rule] of found) {
      const hash = sha256Hex(this.loadSalt() + value).slice(0, 8);
      const key = JSON.stringify([sessionId, action, hash]);
      if (this.reported.has(key)) continue;
      this.reported.add(key);
      const record: SecurityAuditRecord = { ts: new Date(now).toISOString(), action, rule, hash, sessionId };
      lines.push(`${JSON.stringify(record)}\n`);
    }
    if (lines.length === 0) return false;
    try {
      fs.appendFileSync(this.auditPath, lines.join(''), { mode: 0o600 });
    } catch (error) {
      this.onError(error, 'security audit');
    }
    return true;
  }

  /** Without it, a short password could be guessed from its hash. */
  private loadSalt(): string {
    if (this.salt !== '') return this.salt;
    this.salt = randomBytes(32).toString('hex');
    try {
      fs.mkdirSync(path.dirname(this.saltPath), { recursive: true });
      if (fs.existsSync(this.saltPath)) this.salt = fs.readFileSync(this.saltPath, 'utf8');
      else fs.writeFileSync(this.saltPath, this.salt, { mode: 0o600, flag: 'wx' });
    } catch (error) {
      this.onError(error, 'secret guard salt');
    }
    return this.salt;
  }
}

export function secretBlockMessage(rules: string[]): string {
  const labels = DEFAULT_PATTERNS.filter(({ id }) => rules.includes(id) && BLOCKING_RULES.has(id)).map(({ label }) => label);
  return `Ctxra stopped this request before it left this computer. It contains what looks like: ${labels.join(', ')}. The text is part of this conversation, so later requests are stopped too: go back to before it with /rewind, or start a new session. If it is not a real secret, set secretGuard.mode to "warn" in .ctxra/config.json and restart the proxy.`;
}
