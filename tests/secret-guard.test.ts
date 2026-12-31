import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  DEFAULT_PATTERNS,
  RegexSecretGuard,
  createSecretGuard,
  redactDeep,
  type SecretGuard,
} from '../src/core/secret-guard.js';

const OPENAI_KEY = 'sk-proj-AbCdEfGhIjKlMnOpQrStUvWx';
const ANTHROPIC_KEY = 'sk-ant-api03-ZZZZyyyyXXXXwwwwVVVVuuuuTTTT';
const GITHUB_TOKEN = 'ghp_16CharactersLongToken1234567890abcd';
const AWS_KEY = 'AKIAIOSFODNN7EXAMPLE';
// Dummy fixture assembled from parts so secret scanners don't flag the test file.
const SLACK_TOKEN = ['xoxb', '123456789012', 'abcdefghijklmnop'].join('-');
const JWT =
  'eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U';

function guard(): RegexSecretGuard {
  return createSecretGuard();
}

test('scan: finds API keys, cloud credentials, and tokens', () => {
  const text = [
    `openai: ${OPENAI_KEY}`,
    `anthropic: ${ANTHROPIC_KEY}`,
    `github: ${GITHUB_TOKEN}`,
    `aws: ${AWS_KEY}`,
    `slack: ${SLACK_TOKEN}`,
    `jwt: ${JWT}`,
  ].join('\n');

  const findings = guard().scan(text);
  const ids = new Set(findings.map((f) => f.patternId));
  assert.ok(ids.has('openai_key'));
  assert.ok(ids.has('anthropic_key'));
  assert.ok(ids.has('github_token'));
  assert.ok(ids.has('aws_access_key'));
  assert.ok(ids.has('slack_token'));
  assert.ok(ids.has('jwt'));
  for (const finding of findings) {
    assert.ok(finding.preview.length < 40);
    assert.equal(finding.preview.includes(OPENAI_KEY), false);
  }
});

test('names that start like a key are left alone', () => {
  const g = guard();
  for (const name of [
    '.sk-circle-fade-dot-animation { color: red }',
    'npm i sk-learn-pipeline-helpers-extended',
    '<sk-ant-design-table-cell-wrapper>',
  ]) {
    assert.deepEqual(g.scan(name), [], name);
    assert.equal(g.redact(name).text, name);
  }
  const mixed = `.sk-circle-fade-dot-animation ${OPENAI_KEY}`;
  assert.equal(g.scan(mixed).length, 1);
  assert.equal(g.redact(mixed).text, '.sk-circle-fade-dot-animation [CTXRA_SECRET_1]');
});

test('scan: does not modify state — restore is a no-op', () => {
  const g = guard();
  const text = `token=${OPENAI_KEY}`;
  assert.ok(g.scan(text).length > 0);
  assert.equal(g.restore(text), text);
});

test('redact: replaces every match and keeps ordering of findings', () => {
  const g = guard();
  const text = `first ${AWS_KEY} then ${GITHUB_TOKEN}`;
  const result = g.redact(text);

  assert.equal(result.text.includes(AWS_KEY), false);
  assert.equal(result.text.includes(GITHUB_TOKEN), false);
  assert.match(result.text, /\[CTXRA_SECRET_1\]/);
  assert.match(result.text, /\[CTXRA_SECRET_2\]/);
  assert.ok(result.findings[0]!.index < result.findings[1]!.index);
  assert.deepEqual(
    result.findings.map((f) => f.patternId),
    ['aws_access_key', 'github_token'],
  );
});

test('redact + restore: round-trips the original text exactly', () => {
  const g = guard();
  const text = `OPENAI=${OPENAI_KEY}\nAWS=${AWS_KEY}`;
  const redacted = g.redact(text);
  assert.notEqual(redacted.text, text);
  assert.equal(g.restore(redacted.text), text);
});

test('redact: reuses one placeholder for the same secret', () => {
  const g = guard();
  const result = g.redact(`${AWS_KEY} and again ${AWS_KEY}`);
  const placeholders = result.text.match(/\[CTXRA_SECRET_\d+\]/g) ?? [];
  assert.equal(placeholders.length, 2);
  assert.equal(placeholders[0], placeholders[1]);
  assert.equal(result.findings.length, 2);
  // restoring duplicates resolves both back to the original value
  assert.equal(g.restore(result.text), `${AWS_KEY} and again ${AWS_KEY}`);
});

test('redact: .env style assignments keep the key name and mask the value', () => {
  const g = guard();
  const result = g.redact('DATABASE_PASSWORD="hunter2-not-a-known-pattern-kind-of-long"\nDEBUG=true');
  assert.match(result.text, /DATABASE_PASSWORD=\[CTXRA_SECRET_1\]/);
  assert.equal(result.text.includes('hunter2'), false);
  assert.match(result.text, /DEBUG=true/);
  assert.equal(g.restore(result.text), 'DATABASE_PASSWORD="hunter2-not-a-known-pattern-kind-of-long"\nDEBUG=true');
});

test('redact: URL-embedded passwords keep the scheme and user', () => {
  const g = guard();
  const result = g.redact('postgres://app:sup3rs3cret@db.internal:5432/ctxra');
  assert.equal(result.text.includes('sup3rs3cret'), false);
  assert.match(result.text, /^postgres:\/\/app:\[CTXRA_SECRET_1\]@db\.internal:5432\/ctxra$/);
});

test('redact: Bearer tokens and PEM private keys', () => {
  const header = guard().redact('Authorization: Bearer abcdefghijklmnopqrstuvwxyz012345');
  assert.equal(header.text.includes('abcdefghijklmnopqrstuvwxyz012345'), false);
  assert.match(header.text, /Authorization: \[CTXRA_SECRET_1\]/);

  const pem = [
    '-----BEGIN RSA PRIVATE KEY-----',
    'MIIEowIBAAKCAQEA1234567890abcdefghijklmnopqrstuvwxyz',
    '-----END RSA PRIVATE KEY-----',
  ].join('\n');
  const result = guard().redact(`key:\n${pem}\ndone`);
  assert.equal(result.text.includes('MIIEowIBAAKCAQEA'), false);
  assert.match(result.text, /\[CTXRA_SECRET_1\]/);
  assert.match(result.text, /done/);
  assert.equal(result.findings[0]?.patternId, 'private_key_block');
});

test('redact: leaves ordinary text untouched', () => {
  const g = guard();
  const text = 'Refactor src/core/finops.ts and run pnpm test. No secrets here.';
  const result = g.redact(text);
  assert.deepEqual(result.findings, []);
  assert.equal(result.text, text);
  assert.equal(g.redact('').text, '');
});

test('restore: unknown placeholders are left as-is; clear() forgets the vault', () => {
  const g = guard();
  const result = g.redact(AWS_KEY);
  assert.match(result.text, /CTXRA_SECRET/);
  assert.equal(g.restore('[CTXRA_SECRET_99]'), '[CTXRA_SECRET_99]');
  g.clear();
  assert.equal(g.restore(result.text), result.text);
});

test('redactDeep: masks strings inside objects and arrays but not keys', () => {
  const g = guard();
  const payload = {
    goal: `rotate ${AWS_KEY}`,
    decisions: [{ decision: 'keep', rationale: `leaked ${GITHUB_TOKEN}` }],
    nested: { list: ['clean', `bad ${OPENAI_KEY}`] },
    count: 3,
    ok: true,
  };
  const { value, findings } = redactDeep(payload, g);
  const serialized = JSON.stringify(value);

  assert.equal(serialized.includes(AWS_KEY), false);
  assert.equal(serialized.includes(GITHUB_TOKEN), false);
  assert.equal(serialized.includes(OPENAI_KEY), false);
  assert.equal(findings.length, 3);
  assert.equal(value.count, 3);
  assert.equal(value.ok, true);
  assert.equal('goal' in value, true);
});

test('custom patterns: a guard can be built from its own rules', () => {
  const custom: SecretGuard = new RegexSecretGuard([
    { id: 'internal_ticket', label: 'internal ticket', regex: /\bMETA-\d{4,}\b/ },
  ]);
  const result = custom.redact('see META-1234 for context');
  assert.equal(result.text.includes('META-1234'), false);
  assert.equal(result.findings[0]?.patternId, 'internal_ticket');
  assert.equal(custom.restore(result.text), 'see META-1234 for context');
});

test('default patterns cover the documented credential families', () => {
  const ids = DEFAULT_PATTERNS.map((p) => p.id);
  for (const required of [
    'private_key_block',
    'anthropic_key',
    'openai_key',
    'github_token',
    'aws_access_key',
    'bearer_token',
    'env_assignment',
  ]) {
    assert.ok(ids.includes(required), `missing ${required}`);
  }
  for (const pattern of DEFAULT_PATTERNS) {
    assert.match(pattern.regex.source, /./);
    assert.equal(pattern.regex.test(''), false);
  }
});
