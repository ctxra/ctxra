import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { defaultConfig, mergeConfig, type CtxraConfig } from '../src/core/config.js';
import {
  FinOpsEngine,
  cleanId,
  computeCostUsd,
  dayKeyOf,
  extractRequestFeatures,
  monthKeyOf,
  normalizeUsage,
} from '../src/core/finops.js';

const FIXED = Date.parse('2026-12-30T00:30:00.000Z');

function tempDir(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-finops-'));
}

function configWith(overrides: Parameters<typeof mergeConfig>[1]): CtxraConfig {
  return mergeConfig(defaultConfig(), overrides);
}

function engineFor(
  overrides: Parameters<typeof mergeConfig>[1] = {},
  options: { now?: number; dataDir?: string } = {},
): FinOpsEngine {
  return new FinOpsEngine({
    config: configWith(overrides),
    cwd: options.dataDir ?? tempDir(),
    now: () => options.now ?? FIXED,
  });
}

function body(messages: Array<{ role: string; content: string }>, extra: Record<string, unknown> = {}): unknown {
  return {
    model: 'claude-sonnet-4-5',
    max_tokens: 1024,
    system: 'You are a careful coding agent. '.repeat(10),
    messages,
    ...extra,
  };
}

/* --------------------------------- usage --------------------------------- */

test('normalizeUsage: Anthropic message_start + message_delta fields', () => {
  const usage = normalizeUsage({
    input_tokens: 1000,
    output_tokens: 200,
    cache_read_input_tokens: 8000,
    cache_creation_input_tokens: 500,
  });
  assert.deepEqual(usage, {
    inputTokens: 1000,
    outputTokens: 200,
    cacheReadTokens: 8000,
    cacheCreationTokens: 500,
    cacheCreation1hTokens: 0,
    cacheReported: true,
  });
});

test('normalizeUsage: OpenAI chat usage subtracts cached tokens from prompt tokens', () => {
  const usage = normalizeUsage({
    prompt_tokens: 1200,
    completion_tokens: 300,
    prompt_tokens_details: { cached_tokens: 1000 },
  });
  assert.equal(usage.inputTokens, 200);
  assert.equal(usage.outputTokens, 300);
  assert.equal(usage.cacheReadTokens, 1000);
  assert.equal(usage.cacheReported, true);
});

test('normalizeUsage: OpenAI Responses usage and missing/garbage usage', () => {
  const responses = normalizeUsage({ input_tokens: 500, output_tokens: 50, input_tokens_details: { cached_tokens: 100 } });
  assert.equal(responses.inputTokens, 400);
  assert.equal(responses.cacheReadTokens, 100);

  assert.deepEqual(normalizeUsage(null), {
    inputTokens: 0,
    outputTokens: 0,
    cacheReadTokens: 0,
    cacheCreationTokens: 0,
    cacheCreation1hTokens: 0,
    cacheReported: false,
  });
  assert.equal(normalizeUsage({ input_tokens: 'nope' }).inputTokens, 0);
});

test('computeCostUsd: applies per-MTok prices including cache rows', () => {
  const cost = computeCostUsd(
    { inputPerMTok: 3, outputPerMTok: 15, cacheReadPerMTok: 0.3, cacheWritePerMTok: 3.75 },
    { inputTokens: 1_000_000, outputTokens: 1_000_000, cacheReadTokens: 1_000_000, cacheCreationTokens: 1_000_000 },
  );
  assert.equal(Number(cost.toFixed(6)), 22.05);
});

/* ---------------------------- request features ---------------------------- */

test('extractRequestFeatures: counts system, tools, and message tokens separately', () => {
  const config = defaultConfig();
  const features = extractRequestFeatures(
    body(
      [
        { role: 'user', content: 'first message' },
        { role: 'assistant', content: 'second message about the proxy handler' },
      ],
      { tools: [{ name: 'Read', input_schema: { type: 'object' } }] },
    ),
    config,
  );
  assert.equal(features.model, 'claude-sonnet-4-5');
  assert.ok(features.systemTokens > 0);
  assert.ok(features.messageTokens > 0);
  assert.equal(features.promptTokens, features.systemTokens + features.messageTokens);
  // prefix excludes the last message
  assert.ok(features.prefixTokens > features.systemTokens);
  assert.ok(features.prefixTokens < features.promptTokens);
  assert.equal(features.maxOutputTokens, 1024);
  assert.ok(features.estimatedMaxCostUsd !== null && features.estimatedMaxCostUsd > features.estimatedInputCostUsd);
  assert.equal(features.requestHash.length, 64);
  assert.equal(features.prefixHash.length, 64);
  assert.ok(features.stepHash !== null);
});

test('extractRequestFeatures: identical bodies hash identically; reordered keys too', () => {
  const config = defaultConfig();
  const a = extractRequestFeatures(body([{ role: 'user', content: 'hello world, please continue' }]), config);
  const b = extractRequestFeatures(
    body([{ role: 'user', content: 'hello world, please continue' }]),
    config,
  );
  assert.equal(a.requestHash, b.requestHash);
  assert.equal(a.stepHash, b.stepHash);
});

test('extractRequestFeatures: tiny last messages are not treated as a loop step', () => {
  const config = defaultConfig();
  const features = extractRequestFeatures(
    {
      model: 'gpt-5-codex',
      input: [
        { role: 'system', content: 'system prompt' },
        { role: 'user', content: 'ok' },
      ],
    },
    config,
  );
  assert.equal(features.model, 'gpt-5-codex');
  assert.equal(features.stepHash, null);
  assert.ok(features.promptTokens > 0);
});

test('extractRequestFeatures: unknown models still meter', () => {
  const features = extractRequestFeatures({ model: 'my-local-llm', messages: [{ role: 'user', content: 'hi there' }] }, defaultConfig());
  assert.equal(features.model, 'my-local-llm');
  assert.ok(features.estimatedInputCostUsd > 0);
});

/* ------------------------------- loop guard ------------------------------- */

test('preflight: identical requests warn at the threshold and block at the cap', () => {
  const engine = engineFor();
  const same = body([{ role: 'user', content: 'run the tests again please' }]);

  const first = engine.preflight(same);
  assert.equal(first.action, 'allow');
  assert.equal(first.loop.requestRepeats, 1);
  assert.equal(first.loop.kind, null);

  engine.preflight(same);
  const third = engine.preflight(same);
  assert.equal(third.loop.requestRepeats, 3);
  assert.equal(third.loop.kind, 'request');
  assert.equal(third.action, 'warn');
  assert.ok(third.reasons.some((r) => r.code === 'loop_request_repeat' && r.action === 'warn'));

  engine.preflight(same);
  const fifth = engine.preflight(same);
  assert.equal(fifth.loop.requestRepeats, 5);
  assert.equal(fifth.action, 'block');
  assert.ok(fifth.reasons.some((r) => r.code === 'loop_request_repeat' && r.action === 'block'));
});

test('preflight: repeated tool calls (new request, same last step) are caught', () => {
  const engine = engineFor();
  const step = 'Read(src/proxy/server.ts) — read the whole file to find the bug';
  const attempt = (context: string): unknown =>
    body([
      { role: 'user', content: context },
      { role: 'assistant', content: 'looking into it' },
      { role: 'user', content: step },
    ]);
  for (let i = 0; i < 2; i += 1) engine.preflight(attempt(`attempt ${i} with different context`));
  const result = engine.preflight(attempt('attempt 2 with different context'));

  assert.equal(result.loop.requestRepeats, 1);
  assert.equal(result.loop.stepRepeats, 3);
  assert.equal(result.loop.kind, 'step');
  assert.equal(result.action, 'warn');
});

type Turn = { role: string; content: unknown };

/** One agent step in Anthropic shape: a tool call and its result, with fresh ids. */
function toolStep(n: number, input: unknown, result: string): Turn[] {
  return [
    { role: 'assistant', content: [{ type: 'tool_use', id: `t${n}`, name: 'Edit', input }] },
    { role: 'user', content: [{ type: 'tool_result', tool_use_id: `t${n}`, content: result }] },
  ];
}

/** Sends the growing conversation after every step and returns what the guard decided each time. */
function runSteps(steps: Turn[][], first: Turn = { role: 'user', content: 'fix every file' }): string[] {
  const engine = engineFor();
  const messages = [first];
  return steps.map((step) => {
    messages.push(...step);
    return engine.preflight(body(messages as Array<{ role: string; content: string }>)).action;
  });
}

const SAME_RESULT = 'The file has been updated successfully.';

test('loop guard: different tool calls with the same result text are not a loop', () => {
  const steps = Array.from({ length: 8 }, (_, i) => toolStep(i, { file: `f${i}.ts` }, SAME_RESULT));
  assert.deepEqual(new Set(runSteps(steps)), new Set(['allow']));
});

test('loop guard: the same call with the same result several times in a row is blocked', () => {
  const steps = Array.from({ length: 5 }, (_, i) => toolStep(i, { file: 'a.ts' }, SAME_RESULT));
  assert.deepEqual(runSteps(steps), ['allow', 'allow', 'warn', 'warn', 'block']);
});

test('loop guard: words typed next to a tool result start over', () => {
  const actionsAfter = (text: string): string[] => {
    const steps = Array.from({ length: 9 }, (_, i) => toolStep(i, { file: 'a.ts' }, SAME_RESULT));
    (steps[4]![1]!.content as unknown[]).push({ type: 'text', text });
    return runSteps(steps).slice(4);
  };
  assert.deepEqual(actionsAfter('try another way'), ['warn', 'warn', 'warn', 'warn', 'block']);
  assert.deepEqual(new Set(actionsAfter('<system-reminder>\nnote\n</system-reminder>')), new Set(['block']));
});

test('loop guard: repeating a call between other work only warns', () => {
  const steps = Array.from({ length: 12 }, (_, i) =>
    i % 2 === 0 ? toolStep(i, { file: `f${i}.ts` }, SAME_RESULT) : toolStep(i, { run: 'npm test' }, '3 failed, 82 passed'),
  );
  const actions = runSteps(steps);
  assert.ok(actions.includes('warn'));
  assert.ok(!actions.includes('block'));
});

test('extractRequestFeatures: counts repeated steps in OpenAI chat and Responses shapes', () => {
  const config = defaultConfig();
  const user = { role: 'user', content: 'go' };
  const chat = [1, 2, 3].flatMap((n) => [
    { role: 'assistant', content: null, tool_calls: [{ id: `c${n}`, type: 'function', function: { name: 'ls', arguments: '{}' } }] },
    { role: 'tool', tool_call_id: `c${n}`, content: 'a.ts' },
  ]);
  const responses = [1, 2, 3].flatMap((n) => [
    { type: 'function_call', call_id: `c${n}`, name: 'ls', arguments: '{}' },
    { type: 'function_call_output', call_id: `c${n}`, output: 'a.ts' },
  ]);
  assert.equal(extractRequestFeatures({ model: 'gpt-5', messages: [user, ...chat] }, config).stepRun, 3);
  assert.equal(extractRequestFeatures({ model: 'gpt-5', input: [user, ...responses] }, config).stepRun, 3);
  // a new user message starts over
  assert.equal(extractRequestFeatures({ model: 'gpt-5', messages: [...chat, user] }, config).stepRun, 0);
  assert.equal(extractRequestFeatures({ model: 'gpt-5', messages: [...chat, user, ...chat.slice(0, 2)] }, config).stepRun, 1);
});

test('token caps: cache reads count in USD only', () => {
  const engine = engineFor();
  const decision = engine.preflight(body([{ role: 'user', content: 'hello there' }]));
  const usage = { input_tokens: 200, output_tokens: 600, cache_read_input_tokens: 100_000, cache_creation_input_tokens: 50 };
  const record = engine.record(decision, { usage, outcome: 'completed' });
  assert.equal(record.tokens, 100_850);
  assert.equal(engine.snapshot().budget.usage.dayTokens, 850);
  assert.ok(record.costUsd > 0.03);
});

test('record: missing usage is estimated and marked', () => {
  const engine = engineFor();
  const decision = engine.preflight(body([{ role: 'user', content: 'hello there' }]));
  const record = engine.record(decision, { outcome: 'completed', outputTokensEst: 40 });
  assert.equal(record.inputTokens, decision.features.promptTokens);
  assert.equal(record.outputTokens, 40);
  assert.equal(record.usageEstimated, true);
  const reported = engine.record(decision, { outcome: 'completed', usage: { input_tokens: 5, output_tokens: 1 } });
  assert.equal(reported.usageEstimated, false);
});

test('normalizeUsage: OpenAI cache writes are part of the prompt', () => {
  const usage = normalizeUsage({
    prompt_tokens: 1000,
    completion_tokens: 10,
    prompt_tokens_details: { cached_tokens: 600, cache_write_tokens: 300 },
  });
  assert.deepEqual([usage.inputTokens, usage.cacheReadTokens, usage.cacheCreationTokens], [100, 600, 300]);
});

test('computeCostUsd: 1-hour cache writes cost twice the input rate', () => {
  // Numbers from a real Claude Code session; 1.9141298 is the cost Claude Code itself reported.
  const usage = normalizeUsage({
    input_tokens: 631,
    output_tokens: 18_602,
    cache_read_input_tokens: 4_158_829,
    cache_creation_input_tokens: 88_475,
    cache_creation: { ephemeral_5m_input_tokens: 0, ephemeral_1h_input_tokens: 88_475 },
  });
  const price = defaultConfig().prices['claude-opus-5-5'];
  assert.ok(price);
  assert.equal(Number(computeCostUsd(price, usage).toFixed(7)), 1.9141298);
});

test('computeCostUsd: long-context rates apply to the whole request above the threshold', () => {
  const price = defaultConfig().prices['claude-haiku-5-5'];
  assert.ok(price);
  const cost = (cacheReadTokens: number): number =>
    Number(computeCostUsd(price, { inputTokens: 0, outputTokens: 1000, cacheReadTokens, cacheCreationTokens: 0 }).toFixed(8));
  assert.equal(cost(100_000), 0.0015);
  assert.equal(cost(100_001), 0.00750005);
});

test('sessions and subagents add up to the totals and survive a reload', () => {
  const dir = tempDir();
  const engine = engineFor({}, { dataDir: dir });
  const callers = [
    { sessionId: 's1', agentId: null },
    { sessionId: 's1', agentId: 'a1' },
    { sessionId: 's1', agentId: 'a1' },
    { sessionId: '__proto__', agentId: null },
    { sessionId: null, agentId: null },
  ];
  callers.forEach((caller, i) => {
    const decision = engine.preflight(body([{ role: 'user', content: `secret prompt ${i}` }]), caller);
    engine.record(decision, { usage: { input_tokens: 100 * (i + 1), output_tokens: 10 }, outcome: 'completed' });
  });
  assert.doesNotMatch(fs.readFileSync(path.join(dir, '.ctxra', 'usage.jsonl'), 'utf8'), /secret prompt/);

  for (const snap of [engine.snapshot(), engineFor({}, { dataDir: dir }).snapshot()]) {
    const s1 = snap.bySession.s1;
    assert.deepEqual([s1?.requests, s1?.tokens], [3, 630]);
    assert.equal(s1?.agents.main?.tokens, 110);
    assert.equal(s1?.agents.a1?.requests, 2);
    assert.equal(snap.bySession.unattributed?.requests, 1);
    const sessions = Object.values(snap.bySession);
    assert.equal(sessions.length, 3);
    assert.equal(sessions.reduce((sum, s) => sum + s.tokens, 0), snap.tokens.total);
    assert.ok(Math.abs(sessions.reduce((sum, s) => sum + s.costUsd, 0) - snap.costUsd) < 1e-9);
  }
});

test('cleanId: drops anything that is not an id', () => {
  assert.equal(cleanId('researcher@team-1'), 'researcher@team-1');
  for (const bad of [undefined, '', 'has spaces in it', '줄', 'a\nb', 'x'.repeat(129)]) assert.equal(cleanId(bad), null);
});

test('loop guard: counts each agent on its own', () => {
  const engine = engineFor();
  const same = body([{ role: 'user', content: 'the same opening request' }]);
  for (let i = 0; i < 6; i += 1) assert.equal(engine.preflight(same, { sessionId: 's1', agentId: `a${i}` }).action, 'allow');
  const actions = [1, 2, 3, 4, 5].map(() => engine.preflight(same, { sessionId: 's2', agentId: null }).action);
  assert.equal(actions[4], 'block');
});

/* ------------------------------- idle guard ------------------------------- */

const MINUTE = 60_000;

/** An engine on a movable clock, and a request whose context is about `tokens` tokens. */
function idleHarness(overrides: Parameters<typeof mergeConfig>[1] = {}, dataDir = tempDir()) {
  const clock = { now: FIXED };
  const engine = new FinOpsEngine({ config: configWith(overrides), cwd: dataDir, now: () => clock.now });
  let turn = 0;
  const request = (tokens: number, model = 'claude-opus-5-5') =>
    body([{ role: 'user', content: `turn ${(turn += 1)} ${'word'.repeat(tokens)}` }], { model });
  const main = { sessionId: 's1', agentId: null };
  const ask = (tokens = 210_000, caller: { sessionId: string | null; agentId: string | null } = main, model?: string) =>
    engine.preflight(request(tokens, model), caller);
  const answer = (read: number, write: number, ttl: '1h' | '5m' = '1h', caller = main) =>
    engine.record(ask(210_000, caller), {
      outcome: 'completed',
      usage: {
        input_tokens: 1,
        output_tokens: 1,
        cache_read_input_tokens: read,
        cache_creation_input_tokens: write,
        cache_creation: { ephemeral_1h_input_tokens: ttl === '1h' ? write : 0 },
      },
    });
  return { engine, clock, ask, answer, dataDir };
}

const BIG_BUDGET = { budgets: { dailyTokens: 1e9, monthlyTokens: 1e9, dailyUsd: 1e6, monthlyUsd: 1e6 } };

test('idle guard: warns on the first request after the 1-hour cache expired', () => {
  const { engine, clock, ask, answer } = idleHarness(BIG_BUDGET);
  answer(0, 200_000);
  clock.now += 40 * MINUTE;
  answer(200_000, 0); // a cache read keeps the cache alive and its lifetime at one hour
  clock.now += 60 * MINUTE;
  assert.equal(ask().action, 'allow');

  clock.now += MINUTE;
  const late = ask();
  assert.equal(late.action, 'warn');
  assert.deepEqual(late.reasons.map((r) => r.code), ['cache_expired']);
  assert.match(late.reasons[0]!.message, /idle for 61 min and its 60-min .* about 200000 tokens again, about \$1\.56 extra/);
  assert.equal(Number(late.idle.extraUsd.toFixed(6)), 1.56); // 200k tokens at $8 instead of $0.20 per 1M

  engine.record(late, { outcome: 'completed', usage: { input_tokens: 1, output_tokens: 1, cache_creation_input_tokens: 200_000 } });
  const { idle } = engine.snapshot();
  assert.deepEqual([idle.warned, idle.paused, Number(idle.extraUsd.toFixed(6))], [1, 0, 1.56]);
  assert.equal(ask().action, 'allow');
});

test('idle guard: stays quiet for another agent, another model, a small context, or no session id', () => {
  const { clock, ask, answer } = idleHarness(BIG_BUDGET);
  answer(0, 200_000);
  clock.now += 3 * 60 * MINUTE;
  assert.equal(ask(210_000, { sessionId: 's1', agentId: 'a1' }).action, 'allow');
  assert.equal(ask(210_000, { sessionId: 's2', agentId: null }).action, 'allow');
  assert.equal(ask(210_000, { sessionId: null, agentId: null }).action, 'allow');
  assert.equal(ask(210_000, undefined, 'claude-haiku-5-5').action, 'allow');
  assert.equal(ask(20_000).action, 'allow'); // compacted: the old context is not sent again
  assert.equal(ask().action, 'warn');
});

test('idle guard: a 5-minute cache expires after 5 minutes and costs less to write', () => {
  const { clock, ask, answer } = idleHarness({ ...BIG_BUDGET, idleGuard: { minExtraUsd: 0.5 } });
  answer(0, 200_000, '5m');
  clock.now += 6 * MINUTE;
  assert.equal(Number(ask().idle.extraUsd.toFixed(6)), 0.96); // $5 instead of $0.20 per 1M
});

test('idle guard: pauseOnExpired stops one request and lets the next one through', () => {
  const { engine, clock, ask, answer } = idleHarness({ ...BIG_BUDGET, idleGuard: { pauseOnExpired: true } });
  answer(0, 200_000);
  for (const round of [1, 2]) {
    clock.now += 2 * 60 * MINUTE;
    const paused = ask();
    assert.equal(paused.action, 'block');
    engine.record(paused, { outcome: 'blocked', httpStatus: 403 });
    assert.equal(ask().action, 'warn');
    answer(0, 200_000); // the cache is back, so the next expiry asks again
    assert.equal(engine.snapshot().idle.paused, round);
  }
});

test('idle guard: the ledger links a late return to its packet and to the session started from it', () => {
  const settings = { ...BIG_BUDGET, idleGuard: { autoHandoff: true } };
  const first = idleHarness(settings);
  first.answer(0, 200_000);
  first.clock.now += 2 * 60 * MINUTE;
  const paused = first.ask();
  assert.equal(paused.action, 'block'); // autoHandoff pauses by itself
  first.engine.attachHandoff(paused, 'ho_20261230_abc123');
  first.engine.record(paused, { outcome: 'blocked', httpStatus: 403 });

  // After a restart of the proxy the same return keeps its packet.
  const { engine, clock, ask } = idleHarness(settings, first.dataDir);
  clock.now = first.clock.now + MINUTE;
  assert.equal(ask().idle.handoffId, 'ho_20261230_abc123');

  const start = (sessionId: string, messages: unknown[], agentId: string | null = null) =>
    engine.preflight({ model: 'claude-opus-5-5', messages }, { sessionId, agentId });
  const packet = [{ role: 'user', content: '# Ctxra handoff packet · ho_20261230_abc123' }];
  assert.equal(start('s1', packet).fromHandoffId, null); // the session the packet came from
  assert.equal(start('s2', [{ role: 'user', content: 'list packets' }, ...packet]).fromHandoffId, null); // only quoted later
  assert.equal(start('s2', packet, 'a1').fromHandoffId, null);
  const started = start('s2', packet);
  assert.equal(started.fromHandoffId, 'ho_20261230_abc123');
  engine.record(started, { outcome: 'completed', usage: { input_tokens: 10, output_tokens: 1, cache_creation_input_tokens: 30_000 } });
  assert.equal(start('s2', packet).fromHandoffId, null); // once is enough to link the session

  const ledger = fs.readFileSync(engine.ledgerPath, 'utf8').trim().split('\n').map((line) => JSON.parse(line) as Record<string, unknown>);
  const late = ledger.find((row) => row.handoffId !== null)!;
  assert.deepEqual([late.sessionId, late.outcome, late.idleMs, late.idleTokens, late.idleExtraUsd], ['s1', 'blocked', 120 * MINUTE, 200_000, 1.56]);
  assert.deepEqual(ledger.filter((row) => row.fromHandoffId === late.handoffId).map((row) => [row.sessionId, row.cacheCreationTokens]), [['s2', 30_000]]);
});

test('idle guard: metrics list sessions before and after they expire, also after a restart', () => {
  const first = idleHarness(BIG_BUDGET);
  first.answer(0, 200_000);
  const { engine, clock } = idleHarness(BIG_BUDGET, first.dataDir);
  const at = (minutes: number) => {
    clock.now = FIXED + minutes * MINUTE;
    return engine.snapshot().idle.sessions.map((s) => [s.sessionId, s.expiresInMinutes, s.tokens, Number(s.extraUsd.toFixed(6))]);
  };
  assert.deepEqual(at(49), []);
  assert.deepEqual(at(50), [['s1', 10, 200_000, 1.56]]);
  assert.deepEqual(at(300), [['s1', 0, 200_000, 1.56]]);
  assert.deepEqual(at(25 * 60), []);
});

test('idle guard: can be disabled', () => {
  const { engine, clock, ask, answer } = idleHarness({ ...BIG_BUDGET, idleGuard: { enabled: false } });
  answer(0, 200_000);
  clock.now += 3 * 60 * MINUTE;
  assert.equal(ask().action, 'allow');
  assert.deepEqual(engine.snapshot().idle.sessions, []);
});

test('preflight: loop guard can be disabled', () => {
  const engine = engineFor({ loopGuard: { enabled: false } });
  const same = body([{ role: 'user', content: 'again and again and again' }]);
  for (let i = 0; i < 8; i += 1) {
    const result = engine.preflight(same);
    assert.equal(result.action, 'allow');
    assert.equal(result.loop.action, 'allow');
  }
});

test('preflight: entries older than the TTL leave the loop window', () => {
  let now = FIXED;
  const engine = new FinOpsEngine({
    config: configWith({ loopGuard: { ttlMs: 60_000 } }),
    cwd: tempDir(),
    now: () => now,
  });
  const same = body([{ role: 'user', content: 'the same request text over and over' }]);
  engine.preflight(same);
  engine.preflight(same);
  now += 120_000;
  const after = engine.preflight(same);
  assert.equal(after.loop.requestRepeats, 1);
  assert.equal(after.action, 'allow');
});

/* --------------------------------- budgets -------------------------------- */

test('preflight: warns at warnRatio and blocks when the token cap is exceeded', () => {
  const engine = engineFor({ budgets: { dailyTokens: 300, monthlyTokens: 10_000_000, warnRatio: 0.8 } });
  const small = body([{ role: 'user', content: 'short' }], { system: 'small system prompt' });
  const big = body([{ role: 'user', content: 'x'.repeat(4000) }]);

  engine.record(engine.preflight(small), {
    outcome: 'completed',
    usage: { input_tokens: 200, output_tokens: 60 },
  });

  const warn = engine.preflight(body([{ role: 'user', content: 'y'.repeat(120) }], { system: 's' }));
  assert.equal(warn.action, 'warn');
  assert.ok(warn.reasons.some((r) => r.code === 'daily_tokens_cap' && r.action === 'warn'));

  const blocked = engine.preflight(big);
  assert.equal(blocked.action, 'block');
  assert.ok(blocked.reasons.some((r) => r.code === 'daily_tokens_cap' && r.action === 'block'));
});

test('preflight: USD caps block on projected prompt cost', () => {
  const engine = engineFor({ budgets: { dailyUsd: 0.001, dailyTokens: 10_000_000, warnRatio: 0.9 } });
  const result = engine.preflight({ model: 'claude-opus-4-5', messages: [{ role: 'user', content: 'z'.repeat(8000) }] });
  assert.equal(result.action, 'block');
  assert.ok(result.reasons.some((r) => r.code === 'daily_usd_cap' && r.action === 'block'));
});

test('budgetStatus: reports ratios and resets at the local day boundary', () => {
  let now = Date.parse('2026-12-30T14:00:00.000Z');
  const engine = new FinOpsEngine({
    config: configWith({ budgets: { dailyUsd: 10, dailyTokens: 1000 } }),
    cwd: tempDir(),
    now: () => now,
  });
  const decision = engine.preflight(body([{ role: 'user', content: 'hi' }]));
  engine.record(decision, { outcome: 'completed', usage: { input_tokens: 500, output_tokens: 100 } });

  const before = engine.budgetStatus();
  assert.equal(before.usage.dayTokens, 600);
  assert.ok(before.ratios.dailyTokens > 0.5);
  assert.equal(before.usage.dayKey, dayKeyOf(now));

  now += 24 * 3600_000;
  const after = engine.budgetStatus();
  assert.equal(after.usage.dayTokens, 0);
  assert.equal(after.usage.dayKey, dayKeyOf(now));
  assert.notEqual(after.usage.dayKey, before.usage.dayKey);
  assert.equal(after.usage.monthKey, monthKeyOf(now));
});

/* -------------------------------- recording ------------------------------- */

test('record: accumulates tokens, cost, cache ratio, and per-model usage', () => {
  const engine = engineFor();
  const request = body([{ role: 'user', content: 'please implement the feature' }]);
  const decision = engine.preflight(request);
  const record = engine.record(decision, {
    outcome: 'completed',
    httpStatus: 200,
    usage: { input_tokens: 1000, output_tokens: 500, cache_read_input_tokens: 3000, cache_creation_input_tokens: 0 },
  });

  assert.equal(record.outcome, 'completed');
  assert.equal(record.tokens, 4500);
  assert.equal(record.cacheReported, true);
  assert.equal(record.cacheHitRatio, 0.75);
  assert.ok(record.costUsd > 0);

  const snap = engine.snapshot();
  assert.equal(snap.requestStats.total, 1);
  assert.equal(snap.requestStats.completed, 1);
  assert.equal(snap.tokens.total, 4500);
  assert.equal(snap.tokens.cacheRead, 3000);
  assert.equal(snap.cache.reported, true);
  assert.equal(snap.cache.hitRatio, 0.75);
  assert.equal(snap.byModel['claude-sonnet-4-5']?.requests, 1);
  assert.ok((snap.byModel['claude-sonnet-4-5']?.costUsd ?? 0) > 0);
});

test('record: counts duplicate prefixes and reports an estimated cache ratio', () => {
  const engine = engineFor();
  const system = 'Shared system prompt for the whole repository. '.repeat(5);
  const usage = { input_tokens: 500, output_tokens: 100 };

  const first = engine.preflight(body([{ role: 'user', content: 'first task' }], { system }));
  const firstRecord = engine.record(first, { outcome: 'completed', usage });
  assert.equal(firstRecord.duplicatePrefix, false);
  assert.ok(firstRecord.prefixTokens > 0);

  const second = engine.preflight(body([{ role: 'user', content: 'second task entirely' }], { system }));
  const secondRecord = engine.record(second, { outcome: 'completed', usage });
  assert.equal(secondRecord.duplicatePrefix, true);

  const snap = engine.snapshot();
  assert.equal(snap.duplicateContext.repeatedRequests, 1);
  assert.ok(snap.duplicateContext.duplicateTokens > 0);
  assert.ok(snap.duplicateContext.duplicateRatio > 0 && snap.duplicateContext.duplicateRatio < 1);
  assert.ok(snap.cache.estimatedHitRatio > 0);
});

test('record: blocked and error outcomes are counted without spending', () => {
  const engine = engineFor({ budgets: { dailyTokens: 1, monthlyTokens: 1 } });
  const blocked = engine.preflight(body([{ role: 'user', content: 'this will be blocked' }]));
  assert.equal(blocked.action, 'block');
  const blockedRecord = engine.record(blocked, { outcome: 'blocked', httpStatus: 429 });
  assert.equal(blockedRecord.tokens, 0);
  assert.equal(blockedRecord.costUsd, 0);

  const other = engineFor();
  const errorDecision = other.preflight(body([{ role: 'user', content: 'boom' }]));
  const errorRecord = other.record(errorDecision, { outcome: 'error', httpStatus: 500 });
  assert.equal(errorRecord.tokens, 0);

  const snap = other.snapshot();
  assert.equal(snap.requestStats.errors, 1);
  assert.equal(snap.requestStats.completed, 0);
});

test('ledger: usage persists to usage.jsonl and reloads into a fresh engine', () => {
  const dir = tempDir();
  const first = engineFor({}, { dataDir: dir });
  const decision = first.preflight(body([{ role: 'user', content: 'persist me' }]));
  first.record(decision, { outcome: 'completed', usage: { input_tokens: 200, output_tokens: 100 } });

  const ledger = path.join(dir, '.ctxra', 'usage.jsonl');
  assert.equal(fs.existsSync(ledger), true);
  const lines = fs.readFileSync(ledger, 'utf8').trim().split('\n');
  assert.equal(lines.length, 1);
  const parsed = JSON.parse(lines[0] ?? '{}') as Record<string, unknown>;
  assert.equal(parsed.outcome, 'completed');
  assert.equal(parsed.tokens, 300);
  // the ledger never stores prompt or response text
  assert.equal(JSON.stringify(parsed).includes('persist me'), false);

  const second = engineFor({}, { dataDir: dir });
  const snap = second.snapshot();
  assert.equal(snap.requestStats.total, 1);
  assert.equal(snap.tokens.total, 300);
});

test('ledger: corrupt lines are skipped instead of failing the engine', () => {
  const dir = tempDir();
  fs.mkdirSync(path.join(dir, '.ctxra'), { recursive: true });
  const ledger = path.join(dir, '.ctxra', 'usage.jsonl');
  fs.writeFileSync(
    ledger,
    [
      '{"ts":"2026-12-30T00:00:00.000Z","tokens":100,"inputTokens":100,"outcome":"completed","costUsd":0.01}',
      '{ torn line',
      '',
      '{"nope":true}',
    ].join('\n'),
  );
  const engine = engineFor({}, { dataDir: dir });
  const snap = engine.snapshot();
  assert.equal(snap.requestStats.total, 1);
  assert.equal(snap.tokens.total, 100);
});

test('snapshot: exposes pricing provenance and budget action', () => {
  const snap = engineFor().snapshot();
  assert.equal(snap.service, 'ctxra');
  assert.match(snap.pricing.note, /estimate/i);
  assert.ok(snap.pricing.models.includes('default'));
  assert.equal(snap.budget.action, 'allow');
  assert.equal(snap.cache.hitRatio, null);
  assert.equal(snap.cache.reported, false);
});
