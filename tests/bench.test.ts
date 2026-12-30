import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

const SCRIPT = path.resolve('bench', 'claude-code-logs.mjs');

function run(folder: string, ...args: string[]): string {
  return execFileSync(process.execPath, [SCRIPT, ...args, folder], { encoding: 'utf8' });
}

/** A small made-up session log, shaped like the ones Claude Code writes. */
function writeLogs(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-bench-'));
  const at = (minute: number): string => new Date(Date.parse('2026-12-01T00:00:00Z') + minute * 60_000).toISOString();
  const usage = (read: number, write: number, output: number) => ({
    input_tokens: 0,
    output_tokens: output,
    cache_read_input_tokens: read,
    cache_creation_input_tokens: write,
    cache_creation: { ephemeral_5m_input_tokens: 0, ephemeral_1h_input_tokens: write },
  });
  const response = (id: string, minute: number, u: unknown, content: unknown[] = []) => ({
    type: 'assistant',
    sessionId: 'SESSION',
    timestamp: at(minute),
    message: { id, model: 'claude-opus-5-5', usage: u, content },
  });
  const call = (id: string) => ({ type: 'tool_use', id, name: 'Read', input: { file: 'PRIVATE' } });
  const result = (id: string, minute: number) => ({
    type: 'user',
    sessionId: 'SESSION',
    timestamp: at(minute),
    message: { content: [{ type: 'tool_result', tool_use_id: id, content: 'PRIVATE '.repeat(1250) }] },
  });
  const rows = [
    response('m1', 0, usage(0, 100_000, 1), [call('t1')]),
    response('m1', 0, usage(0, 100_000, 50)), // same response, final output count
    result('t1', 1),
    response('m2', 2, usage(100_000, 5_000, 50), [call('t2')]),
    result('t2', 3),
    response('m3', 4, usage(105_000, 5_000, 50), [call('t3')]),
    result('t3', 5),
    response('m4', 120, usage(0, 115_000, 50)), // two hours later the cache is gone
    {
      type: 'cost-state',
      sessionId: 'SESSION',
      modelUsage: {
        'claude-opus-5-5': {
          inputTokens: 631,
          outputTokens: 18_602,
          cacheReadInputTokens: 4_158_829,
          cacheCreationInputTokens: 88_475,
          cacheCreationEphemeral1hInputTokens: 88_475,
          webSearchRequests: 0,
          costUSD: 1.9141298,
        },
      },
    },
  ];
  const text = rows.map((row) => JSON.stringify(row)).join('\n');
  fs.writeFileSync(path.join(dir, 'a.jsonl'), text);
  fs.writeFileSync(path.join(dir, 'b.jsonl'), text); // a resumed session copies its history
  return dir;
}

test('bench: counts each response once and finds the expensive patterns', () => {
  const report = JSON.parse(run(writeLogs(), '--json'));
  assert.equal(report.conditions.responses, 4);
  assert.equal(report.tokens.output, 200);
  assert.equal(report.tokens.cacheWrite, 225_000);
  assert.equal(Number(report.costUsd.cacheWrite.toFixed(6)), 1.8);
  assert.equal(report.idleRewrites.times, 1);
  assert.equal(report.idleRewrites.tokens, 110_000);
  assert.equal(Number(report.idleRewrites.extraUsd.toFixed(6)), 0.858);
  assert.equal(report.toolResults.count, 3);
  assert.equal(report.toolResults.oversizedShare['8000'], 0.2);
  assert.deepEqual(report.toolResults.sameStepInARow, { atLeast3: 1, atLeast5: 0 });
  // 500 tokens over the limit, each written once and then read by 2, 1 and 0 later responses
  assert.equal(Number(report.toolResults.oversizedCostUsdEst['8000'].toFixed(6)), 0.0123);
  assert.equal(report.priceCheck.compared, 1);
  assert.ok(report.priceCheck.largestDifference < 1e-9);
});

test('bench: prints totals only, and the same input gives the same numbers', () => {
  const dir = writeLogs();
  const text = run(dir);
  assert.equal(run(dir), text);
  assert.doesNotMatch(text, /PRIVATE|SESSION|ctxra-bench/);
});

test('bench: --until leaves later responses out', () => {
  const report = JSON.parse(run(writeLogs(), '--json', '--until', '2026-12-01T01:00:00Z'));
  assert.equal(report.conditions.responses, 3);
  assert.equal(report.idleRewrites.times, 0);
});
