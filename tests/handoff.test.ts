import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import {
  DEFAULT_HANDOFF_TOKEN_BUDGET,
  createHandoffPacket,
  estimateHandoffTokens,
  generateHandoffId,
  handoffToJson,
  handoffToMarkdown,
  validateHandoffPacket,
  type HandoffInput,
} from '../src/core/handoff.js';
import { HandoffStore } from '../src/core/handoff-store.js';

const NOW = Date.parse('2026-12-30T01:00:00.000Z');

function tempDir(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-handoff-'));
}

const input: HandoffInput = {
  from: 'claude-code',
  to: 'cursor',
  project: 'ctxra',
  goal: 'Ship the v0.1 proxy with budget caps and a handoff packet format.',
  touchedFiles: [
    { path: 'src/proxy/server.ts', change: 'added /metrics and block path' },
    'src/core/finops.ts',
  ],
  decisions: [
    { decision: 'Use JSONL instead of SQLite', rationale: 'no native build step', alternatives: ['better-sqlite3', 'node:sqlite'] },
    'Keep the proxy dependency-free',
  ],
  failedAttempts: [
    { attempt: 'sqlite WAL on Node 20', error: 'node:sqlite is experimental', lesson: 'ship JSONL first' },
    'Tried a streaming JSON parser',
  ],
  nextSteps: [
    { step: 'Add Claude Code integration test', priority: 'high' },
    'Write the 60s demo script',
  ],
  openQuestions: ['Do we mirror handoffs into Markdown?'],
};

test('generateHandoffId: date-stamped and unique', () => {
  const a = generateHandoffId(NOW);
  const b = generateHandoffId(NOW);
  assert.match(a, /^ho_20261230_[0-9a-f]{6}$/);
  assert.notEqual(a, b);
});

test('createHandoffPacket: normalizes strings, computes token budget, keeps defaults', () => {
  const packet = createHandoffPacket(input, { now: NOW });
  assert.equal(packet.version, 1);
  assert.equal(packet.createdAt, '2026-12-30T01:00:00.000Z');
  assert.equal(packet.from, 'claude-code');
  assert.equal(packet.to, 'cursor');
  assert.equal(packet.project, 'ctxra');
  assert.equal(packet.touchedFiles.length, 2);
  assert.equal(packet.touchedFiles[1]?.path, 'src/core/finops.ts');
  assert.equal(packet.decisions[1]?.decision, 'Keep the proxy dependency-free');
  assert.equal(packet.failedAttempts[0]?.lesson, 'ship JSONL first');
  assert.equal(packet.nextSteps[0]?.priority, 'high');
  assert.equal(packet.tokenBudget.limit, DEFAULT_HANDOFF_TOKEN_BUDGET);
  assert.equal(packet.tokenBudget.used, estimateHandoffTokens(packet));
  assert.equal(packet.tokenBudget.remaining, packet.tokenBudget.limit - packet.tokenBudget.used);
  assert.ok(packet.tokenBudget.used > 50 && packet.tokenBudget.used < DEFAULT_HANDOFF_TOKEN_BUDGET);
  assert.equal(validateHandoffPacket(packet).valid, true);
});

test('createHandoffPacket: requires a goal and validates the budget', () => {
  assert.throws(() => createHandoffPacket({ goal: '   ' }), /goal/);
  assert.throws(() => createHandoffPacket({ goal: 'x', tokenBudget: 0 }), /positive/);
  assert.throws(() => createHandoffPacket({ goal: 'x', tokenBudget: -5 }), /positive/);
});

test('createHandoffPacket: minimal input produces an empty-but-valid packet', () => {
  const packet = createHandoffPacket({ goal: 'Continue the refactor' }, { now: NOW });
  assert.deepEqual(packet.touchedFiles, []);
  assert.equal(packet.from, 'claude-code');
  assert.equal(packet.to, undefined);
  const result = validateHandoffPacket(packet);
  assert.equal(result.valid, true);
  assert.ok(result.warnings.some((warning) => warning.includes('nextSteps')));
});

test('handoffToMarkdown: renders every section the next agent needs', () => {
  const packet = createHandoffPacket(input, { now: NOW });
  const md = handoffToMarkdown(packet);

  assert.match(md, /^# Ctxra handoff packet · ho_/);
  assert.match(md, /\*\*From:\*\* claude-code → cursor/);
  assert.match(md, /## Goal/);
  assert.match(md, /## Decisions/);
  assert.match(md, /Rejected: better-sqlite3; node:sqlite/);
  assert.match(md, /## Touched files/);
  assert.match(md, /`src\/proxy\/server\.ts`/);
  assert.match(md, /## Failed attempts \(do not repeat\)/);
  assert.match(md, /lesson: ship JSONL first/);
  assert.match(md, /## Next steps/);
  assert.match(md, /\*\*\[high\]\*\*/);
  assert.match(md, /## Open questions/);
  assert.match(md, /\*\*Token budget:\*\* \d+ \/ 2000 tokens used/);
});

test('handoffToJson: round-trips through JSON.parse', () => {
  const packet = createHandoffPacket(input, { now: NOW });
  const parsed = JSON.parse(handoffToJson(packet)) as typeof packet;
  assert.deepEqual(parsed, packet);
});

test('validateHandoffPacket: reports structural errors', () => {
  assert.equal(validateHandoffPacket(null).valid, false);
  assert.equal(validateHandoffPacket([]).valid, false);

  const packet = createHandoffPacket(input, { now: NOW });
  const broken = { ...packet, version: 2, goal: '', from: '', createdAt: 'not-a-date' };
  const result = validateHandoffPacket(broken);
  assert.equal(result.valid, false);
  assert.ok(result.errors.some((e) => e.includes('version')));
  assert.ok(result.errors.some((e) => e.includes('goal')));
  assert.ok(result.errors.some((e) => e.includes('from')));
  assert.ok(result.errors.some((e) => e.includes('createdAt')));
});

test('validateHandoffPacket: rejects a packet over its token budget', () => {
  const packet = createHandoffPacket({ ...input, tokenBudget: 60 }, { now: NOW });
  const result = validateHandoffPacket(packet);
  assert.equal(result.valid, false);
  assert.ok(result.errors[0]?.startsWith('token_budget_exceeded'));
});

test('validateHandoffPacket: warns when the stored budget is stale', () => {
  const packet = createHandoffPacket(input, { now: NOW });
  const stale = { ...packet, tokenBudget: { ...packet.tokenBudget, used: 1 } };
  const result = validateHandoffPacket(stale);
  assert.equal(result.valid, true);
  assert.ok(result.warnings.some((w) => w.includes('stale')));
});

test('validateHandoffPacket: catches bad entry shapes', () => {
  const packet = createHandoffPacket(input, { now: NOW });
  const result = validateHandoffPacket({
    ...packet,
    touchedFiles: [{ change: 'no path' }],
    nextSteps: [{ step: 'ok', priority: 'urgent' }],
    decisions: [{ rationale: 'no decision' }],
    failedAttempts: [{ error: 'no attempt' }],
  });
  assert.equal(result.valid, false);
  assert.ok(result.errors.some((e) => e.includes('touchedFiles[0]')));
  assert.ok(result.errors.some((e) => e.includes('nextSteps[0].priority')));
  assert.ok(result.errors.some((e) => e.includes('decisions[0]')));
  assert.ok(result.errors.some((e) => e.includes('failedAttempts[0]')));
});

test('HandoffStore: save, get, latest, list, and duplicate rejection', () => {
  const dir = tempDir();
  const store = new HandoffStore(path.join(dir, 'handoffs.jsonl'));

  assert.deepEqual(store.all(), []);
  assert.equal(store.latest(), undefined);
  assert.equal(store.get('nope'), undefined);

  const first = createHandoffPacket({ goal: 'first goal' }, { now: NOW, id: 'ho_1' });
  const second = createHandoffPacket({ goal: 'second goal' }, { now: NOW + 1000, id: 'ho_2' });
  store.save(first);
  store.save(second);

  assert.equal(store.get('ho_1')?.goal, 'first goal');
  assert.equal(store.latest()?.id, 'ho_2');
  const listed = store.list(10);
  assert.equal(listed.length, 2);
  assert.equal(listed[0]?.id, 'ho_2');

  assert.throws(() => store.save(first), /already exists/);

  // survives a reload
  const reopened = new HandoffStore(path.join(dir, 'handoffs.jsonl'));
  assert.equal(reopened.all().length, 2);
});

test('HandoffStore: skips torn lines and handles a missing file', () => {
  const dir = tempDir();
  const file = path.join(dir, 'handoffs.jsonl');
  assert.deepEqual(new HandoffStore(file).all(), []);

  const packet = createHandoffPacket({ goal: 'survives' }, { now: NOW, id: 'ho_ok' });
  fs.writeFileSync(file, `${JSON.stringify(packet)}\n{ torn\n\n{"id":5}\n`);
  const store = new HandoffStore(file);
  assert.equal(store.all().length, 1);
  assert.equal(store.get('ho_ok')?.goal, 'survives');
});
