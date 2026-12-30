import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

const SCRIPT = path.resolve('benchmarks', 'claude-code-logs.mjs');

function run(folder: string, ...args: string[]): string {
  return execFileSync(process.execPath, [SCRIPT, ...args, folder], { encoding: 'utf8' });
}

/** A small made-up session log, shaped like the ones Claude Code writes. */
function writeLogs(scale = 1): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-bench-'));
  const at = (minute: number): string => new Date(Date.parse('2026-12-01T00:00:00Z') + minute * 60_000).toISOString();
  const usage = (read: number, write: number, output: number) => ({
    input_tokens: 0,
    output_tokens: output,
    cache_read_input_tokens: read * scale,
    cache_creation_input_tokens: write * scale,
    cache_creation: { ephemeral_5m_input_tokens: 0, ephemeral_1h_input_tokens: write * scale },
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

test('bench: the handoff simulation counts only returns that cost $1 or more extra', () => {
  assert.equal(JSON.parse(run(writeLogs(), '--json')).handoffSimulation.times, 0); // $0.858 extra

  const h = JSON.parse(run(writeLogs(10), '--json')).handoffSimulation;
  const usd = (value: number): number => Number(value.toFixed(6));
  assert.equal(h.times, 1);
  assert.equal(h.freshSessionTokens, 1_000_000);
  assert.equal(usd(h.keepGoingUsd), 8.8); // 1.1M tokens written again at $8
  assert.equal(usd(h.withoutModelAfterExpiry.costUsd), 8.016); // 1,002,000 tokens written once
  assert.equal(usd(h.withoutModelAfterExpiry.savesAtMostUsd), 0.784);
  assert.equal(usd(h.byModelBeforeExpiry.costUsd), 8.276); // plus one cached read and 2,000 output tokens
  assert.equal(usd(h.byModelAfterExpiry.savesAtMostUsd), -8.056); // the rewrite is paid before the packet exists
});

const REPLAY = path.resolve('benchmarks', 'run_replay.py');
const python = spawnSync('python3', ['--version']).status === 0;

test('replay: the scripted loop is stopped and metering matches what the provider served', { skip: !python }, () => {
  // The script itself fails when the proxy changes a response or meters a different cost.
  const text = execFileSync('python3', [REPLAY, '--proxy', path.resolve('dist', 'cli.js'), '--repeat', '1'], { encoding: 'utf8' });
  assert.match(text, /\| Requests sent to the provider \| 33 \| 22 \|/);
  assert.match(text, /\| Blocked by the loop guard \| 1 \|/);
  assert.match(text, /\*\*simulated\*\*/);
});

test('replay: no text from a session log is sent, and repeats stay repeats', { skip: !python }, () => {
  const file = path.join(fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-replay-')), 'session.jsonl');
  const tool = (id: string) => [
    { type: 'assistant', message: { id: `m-${id}`, model: 'claude-opus-5-5', usage: { output_tokens: 5 }, content: [{ type: 'thinking', thinking: 'SECRET 비밀' }, { type: 'tool_use', id, name: 'SECRET', input: { SECRET: 'SECRET' } }] } },
    { type: 'user', message: { content: [{ type: 'tool_result', tool_use_id: id, content: [{ type: 'text', text: 'SECRET 비밀' }] }, { type: 'image', source: { data: 'SECRET' } }] } },
  ];
  const rows = [{ type: 'user', message: { content: 'SECRET 비밀' } }, ...tool('t1'), ...tool('t2'), { type: 'assistant', message: { id: 'end', model: 'claude-opus-5-5', usage: { output_tokens: 7 }, content: [] } }];
  fs.writeFileSync(file, rows.map((row) => JSON.stringify(row)).join('\n'));
  const code = 'import sys; sys.path.insert(0, sys.argv[1]); import run_replay as r; q = r.load_claude_log(sys.argv[2]); print(len(q)); print(q[-1].body.decode())';
  const [count, last] = execFileSync('python3', ['-B', '-c', code, path.dirname(REPLAY), file], { encoding: 'utf8' }).split('\n');
  assert.equal(count, '3');
  assert.doesNotMatch(last ?? '', /SECRET|비밀/);
  const results = (JSON.parse(last ?? '{}').messages as Array<{ content: Array<{ type: string; content?: string }> }>)
    .flatMap((m) => m.content)
    .filter((b) => b.type === 'tool_result');
  assert.equal(results.length, 2);
  assert.equal(results[0]?.content, results[1]?.content);
  assert.equal(results[0]?.content?.length, 'SECRET 비밀'.length);
});
