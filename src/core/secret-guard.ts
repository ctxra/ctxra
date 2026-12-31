/**
 * Layer B — Secret guard (open-core seam).
 *
 * v0.1 ships `RegexSecretGuard`: dependency-free pattern matching for the most
 * common credential shapes, with an in-memory vault so `redact()` output can
 * be `restore()`d in the same process (used before text is persisted or handed
 * to another agent). The Scale plan swaps in a guard that adds entropy
 * scoring, org-specific policies, and a managed vault so raw secrets never
 * live in process memory.
 */

export interface SecretPattern {
  id: string;
  label: string;
  regex: RegExp;
  /**
   * When the regex has a named group `secret`, only that group is replaced
   * (the rest of the match is kept). Otherwise the whole match is replaced.
   */
}

export interface SecretFinding {
  patternId: string;
  label: string;
  index: number;
  length: number;
  /** A short, partially masked preview — never the full secret. */
  preview: string;
  placeholder?: string;
}

export interface RedactionResult {
  text: string;
  findings: SecretFinding[];
}

export interface SecretGuard {
  readonly name: string;
  /** Report matches without modifying the text or the vault. */
  scan(text: string): SecretFinding[];
  /** Replace matches with placeholders and keep the originals in memory. */
  redact(text: string): RedactionResult;
  /** Put the original values back for placeholders created by this guard. */
  restore(text: string): string;
}

const PLACEHOLDER_PREFIX = '[CTXRA_SECRET_';
const PLACEHOLDER_RE = /\[CTXRA_SECRET_\d+\]/g;

export const DEFAULT_PATTERNS: readonly SecretPattern[] = [
  {
    id: 'private_key_block',
    label: 'PEM private key',
    regex: /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----/,
  },
  {
    id: 'anthropic_key',
    label: 'Anthropic API key',
    regex: /\bsk-ant-[A-Za-z0-9_-]{20,}/,
  },
  {
    id: 'openai_key',
    label: 'OpenAI API key',
    regex: /\bsk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,}/,
  },
  {
    id: 'github_token',
    label: 'GitHub token',
    regex: /\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})/,
  },
  {
    id: 'aws_access_key',
    label: 'AWS access key ID',
    regex: /\b(?:AKIA|ASIA)[0-9A-Z]{16}\b/,
  },
  {
    id: 'google_api_key',
    label: 'Google API key',
    regex: /\bAIza[0-9A-Za-z_-]{35}\b/,
  },
  {
    id: 'slack_token',
    label: 'Slack token',
    regex: /\bxox[abprs]-[A-Za-z0-9-]{10,}\b/,
  },
  {
    id: 'jwt',
    label: 'JWT',
    regex: /\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b/,
  },
  {
    id: 'bearer_token',
    label: 'Bearer token',
    regex: /\bBearer\s+[A-Za-z0-9._~+/-]{16,}=*/,
  },
  {
    id: 'url_credentials',
    label: 'URL with embedded password',
    regex: /(?<prefix>\b[a-z][a-z0-9+.-]*:\/\/[^/\s:@]+:)(?<secret>[^/\s@]+)(?=@)/,
  },
  {
    id: 'env_assignment',
    label: '.env secret assignment',
    regex:
      /(?<prefix>^[ \t]*(?:\d+[\t→])?[ \t]*(?:export[ \t]+)?[A-Z][A-Z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|API_KEY|APIKEY|ACCESS_KEY|ACCESSKEY|PRIVATE_KEY|CREDENTIAL)[A-Z0-9_]*[ \t]*=[ \t]*)(?<secret>"[^"\n]*"|'[^'\n]*'|[^\s#\n]+)/m,
  },
];

/** A value that was already masked, for example in a pasted handoff packet. */
export const isPlaceholder = (value: string): boolean => value.replace(/^["']/, '').startsWith(PLACEHOLDER_PREFIX);

/** Real keys are long random text. Without a digit or capital it is a name, such as the CSS class `sk-circle-fade-dot-animation`. */
const isPlainName = ({ id }: SecretPattern, match: string): boolean =>
  (id === 'anthropic_key' || id === 'openai_key') && !/[A-Z0-9]/.test(match);

function maskPreview(value: string): string {
  const trimmed = value.trim();
  if (trimmed.length <= 8) return `${trimmed.slice(0, 1)}…(${value.length} chars)`;
  return `${trimmed.slice(0, 4)}…${trimmed.slice(-2)} (${value.length} chars)`;
}

function withGlobal(regex: RegExp): RegExp {
  const flags = regex.flags.includes('g') ? regex.flags : `${regex.flags}g`;
  return new RegExp(regex.source, flags);
}

interface ReplaceCallbackArgs {
  match: string;
  offset: number;
  groups?: Record<string, string | undefined>;
}

/** Works out the callback arguments of String.prototype.replace for both plain and named-group regexes. */
function readReplaceArgs(args: unknown[]): ReplaceCallbackArgs {
  const last = args[args.length - 1];
  if (typeof last === 'object' && last !== null) {
    return {
      match: String(args[0]),
      offset: Number(args[args.length - 3]),
      groups: last as Record<string, string | undefined>,
    };
  }
  return { match: String(args[0]), offset: Number(args[args.length - 2]) };
}

export class RegexSecretGuard implements SecretGuard {
  readonly name = 'regex-secret-guard';
  private readonly patterns: readonly SecretPattern[];
  private readonly placeholderByValue = new Map<string, string>();
  private readonly valueByPlaceholder = new Map<string, string>();
  private counter = 0;

  constructor(patterns: readonly SecretPattern[] = DEFAULT_PATTERNS) {
    this.patterns = patterns;
  }

  private placeholderFor(value: string): string {
    const existing = this.placeholderByValue.get(value);
    if (existing !== undefined) return existing;
    this.counter += 1;
    const placeholder = `${PLACEHOLDER_PREFIX}${this.counter}]`;
    this.placeholderByValue.set(value, placeholder);
    this.valueByPlaceholder.set(placeholder, value);
    return placeholder;
  }

  scan(text: string): SecretFinding[] {
    const findings: SecretFinding[] = [];
    if (text === '') return findings;
    for (const pattern of this.patterns) {
      const re = withGlobal(pattern.regex);
      text.replace(re, (...rawArgs: unknown[]): string => {
        const { match, offset, groups } = readReplaceArgs(rawArgs);
        if (isPlainName(pattern, match)) return match;
        const secret = groups?.secret;
        if (secret !== undefined && secret !== '') {
          const rel = match.indexOf(secret);
          findings.push({
            patternId: pattern.id,
            label: pattern.label,
            index: offset + (rel >= 0 ? rel : 0),
            length: secret.length,
            preview: maskPreview(secret),
          });
        } else {
          findings.push({
            patternId: pattern.id,
            label: pattern.label,
            index: offset,
            length: match.length,
            preview: maskPreview(match),
          });
        }
        return match;
      });
    }
    return findings.sort((a, b) => a.index - b.index);
  }

  redact(text: string): RedactionResult {
    const findings: SecretFinding[] = [];
    if (text === '') return { text, findings };
    let out = text;

    for (const pattern of this.patterns) {
      const re = withGlobal(pattern.regex);
      out = out.replace(re, (...rawArgs: unknown[]): string => {
        const { match, offset, groups } = readReplaceArgs(rawArgs);
        if (isPlainName(pattern, match)) return match;
        const secret = groups?.secret;
        if (secret !== undefined && secret !== '') {
          const placeholder = this.placeholderFor(secret);
          const rel = match.indexOf(secret);
          const at = rel >= 0 ? rel : 0;
          findings.push({
            patternId: pattern.id,
            label: pattern.label,
            index: offset + at,
            length: secret.length,
            preview: maskPreview(secret),
            placeholder,
          });
          return `${match.slice(0, at)}${placeholder}${match.slice(at + secret.length)}`;
        }
        const placeholder = this.placeholderFor(match);
        findings.push({
          patternId: pattern.id,
          label: pattern.label,
          index: offset,
          length: match.length,
          preview: maskPreview(match),
          placeholder,
        });
        return placeholder;
      });
    }

    return { text: out, findings: findings.sort((a, b) => a.index - b.index) };
  }

  restore(text: string): string {
    return text.replace(PLACEHOLDER_RE, (whole) => this.valueByPlaceholder.get(whole) ?? whole);
  }

  /** Forget every stored original (e.g. at the end of a short-lived CLI run). */
  clear(): void {
    this.placeholderByValue.clear();
    this.valueByPlaceholder.clear();
    this.counter = 0;
  }
}

export interface SecretGuardOptions {
  patterns?: readonly SecretPattern[];
}

export function createSecretGuard(options: SecretGuardOptions = {}): RegexSecretGuard {
  return new RegexSecretGuard(options.patterns ?? DEFAULT_PATTERNS);
}

/**
 * Apply `guard.redact` to every string inside a JSON-like value (object keys
 * are left untouched). Used before handoff packets are persisted.
 */
export function redactDeep<T>(value: T, guard: SecretGuard): { value: T; findings: SecretFinding[] } {
  const findings: SecretFinding[] = [];

  const walk = (node: unknown): unknown => {
    if (typeof node === 'string') {
      const result = guard.redact(node);
      if (result.findings.length > 0) findings.push(...result.findings);
      return result.text;
    }
    if (Array.isArray(node)) return node.map((item) => walk(item));
    if (typeof node === 'object' && node !== null) {
      const out: Record<string, unknown> = {};
      for (const [key, item] of Object.entries(node as Record<string, unknown>)) out[key] = walk(item);
      return out;
    }
    return node;
  };

  return { value: walk(value) as T, findings };
}
