import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { defaultConfig, mergeConfig, type CtxraConfig } from '../src/core/config.js';
import { FinOpsEngine } from '../src/core/finops.js';
import { HandoffStore } from '../src/core/handoff-store.js';
import { draftIdleHandoff, newSessionCommand, typedRequestOf } from '../src/core/idle-handoff.js';
import {
  extractSseUsage,
  formatLogEvent,
  renderPrometheus,
  startProxyServer,
  type ProxyLogEvent,
  type RunningProxy,
} from '../src/proxy/server.js';

interface FakeUpstream {
  url: string;
  hits: Array<{ method: string; path: string; body: string; headers: http.IncomingHttpHeaders }>;
  close(): Promise<void>;
}

const servers: Array<() => Promise<void>> = [];

after(async () => {
  for (const close of servers.reverse()) await close();
});

async function fakeUpstream(options: { stream?: boolean; usage?: Record<string, unknown> } = {}): Promise<FakeUpstream> {
  const hits: FakeUpstream['hits'] = [];
  const usage = options.usage ?? { input_tokens: 1200, output_tokens: 300, cache_read_input_tokens: 4000, cache_creation_input_tokens: 0 };

  const server = http.createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on('data', (chunk: Buffer) => chunks.push(chunk));
    req.on('end', () => {
      hits.push({ method: req.method ?? 'GET', path: req.url ?? '/', body: Buffer.concat(chunks).toString('utf8'), headers: req.headers });

      if (req.method === 'GET' && req.url === '/v1/models') {
        const payload = Buffer.from(JSON.stringify({ data: [{ id: 'claude-sonnet-4-5' }] }), 'utf8');
        res.writeHead(200, { 'content-type': 'application/json', 'content-length': String(payload.length) });
        res.end(payload);
        return;
      }

      // A test can script the stream itself: metadata.sse lists the raw chunks, and
      // metadata.hang keeps the connection open after them. With hang alone it never answers.
      const script = (JSON.parse(hits[hits.length - 1]?.body || '{}') as { metadata?: { sse?: string[]; hang?: boolean } }).metadata;
      if (script?.sse) {
        res.writeHead(200, { 'content-type': 'text/event-stream' });
        for (const chunk of script.sse) res.write(chunk);
        if (!script.hang) res.end();
        return;
      }
      if (script?.hang) return;

      if (options.stream === true) {
        res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
        res.write(
          `event: message_start\ndata: ${JSON.stringify({
            type: 'message_start',
            message: { id: 'msg_1', usage: { input_tokens: 100, cache_read_input_tokens: 900, cache_creation_input_tokens: 0 } },
          })}\n\n`,
        );
        res.write(`event: content_block_delta\ndata: ${JSON.stringify({ type: 'content_block_delta', delta: { text: 'hello' } })}\n\n`);
        res.write(
          `event: message_delta\ndata: ${JSON.stringify({ type: 'message_delta', usage: { output_tokens: 50 } })}\n\n`,
        );
        res.end('event: message_stop\ndata: {"type":"message_stop"}\n\n');
        return;
      }

      const payload = Buffer.from(
        JSON.stringify({ id: 'msg_1', type: 'message', content: [{ type: 'text', text: 'ok' }], usage }),
        'utf8',
      );
      res.writeHead(200, { 'content-type': 'application/json', 'content-length': String(payload.length) });
      res.end(payload);
    });
  });

  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const address = server.address();
  const port = typeof address === 'object' && address !== null ? address.port : 0;
  const close = async (): Promise<void> => {
    server.closeAllConnections();
    await new Promise<void>((resolve) => server.close(() => resolve()));
  };
  servers.push(close);
  return { url: `http://127.0.0.1:${port}`, hits, close };
}

interface Harness {
  proxy: RunningProxy;
  upstream: FakeUpstream;
  events: ProxyLogEvent[];
  dataDir: string;
}

async function startHarness(
  overrides: Record<string, unknown> = {},
  upstreamOptions: { stream?: boolean; usage?: Record<string, unknown> } = {},
): Promise<Harness> {
  const upstream = await fakeUpstream(upstreamOptions);
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-proxy-'));
  const config: CtxraConfig = mergeConfig(defaultConfig(), {
    ...overrides,
    proxy: { host: '127.0.0.1', port: 0, upstreamUrl: upstream.url, timeoutMs: 5000 },
  });
  const events: ProxyLogEvent[] = [];
  const proxy = await startProxyServer({
    config,
    cwd: dataDir,
    logger: (event) => events.push(event),
  });
  servers.push(() => proxy.close());
  return { proxy, upstream, events, dataDir };
}

function messageBody(text = 'Please refactor the proxy handler and run the tests'): Record<string, unknown> {
  return {
    model: 'claude-sonnet-4-5',
    max_tokens: 512,
    messages: [{ role: 'user', content: text }],
  };
}

async function post(proxy: RunningProxy, pathname: string, body: unknown): Promise<Response> {
  return fetch(`${proxy.url}${pathname}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-api-key': 'test-key', authorization: 'Bearer test-token' },
    body: JSON.stringify(body),
  });
}

/* --------------------------------- health --------------------------------- */

test('GET /health: reports status, upstream, budget, and pricing note', async () => {
  const { proxy, upstream } = await startHarness({
    budgets: { dailyUsd: 12, monthlyUsd: 100 },
    proxy: { host: '127.0.0.1', port: 0, upstreamUrl: 'http://placeholder', timeoutMs: 5000 },
  });
  const response = await fetch(`${proxy.url}/health`);
  assert.equal(response.status, 200);
  const body = (await response.json()) as Record<string, any>;

  assert.equal(body.status, 'ok');
  assert.equal(body.service, 'ctxra');
  assert.equal(body.version, '0.1.6');
  assert.ok(body.uptimeSeconds >= 0);
  assert.equal(body.upstream, upstream.url);
  assert.equal(body.budget.action, 'allow');
  assert.deepEqual(body.budget.ratios, { dailyTokens: 0, monthlyTokens: 0, dailyUsd: 0, monthlyUsd: 0 });
  assert.match(body.pricing, /estimate/i);
});

test('GET /: shows a small service description', async () => {
  const { proxy } = await startHarness();
  const response = await fetch(`${proxy.url}/`);
  const body = (await response.json()) as Record<string, any>;
  assert.equal(body.service, 'ctxra');
  assert.ok(Array.isArray(body.endpoints));
});

/* ------------------------------ metered proxy ----------------------------- */

test('POST /v1/messages: forwards the request, meters usage, and sets Ctxra headers', async () => {
  const { proxy, upstream, events } = await startHarness();
  const response = await post(proxy, '/v1/messages', messageBody());

  assert.equal(response.status, 200);
  assert.equal(response.headers.get('x-ctxra-action'), 'allow');
  assert.ok(response.headers.get('x-ctxra-request-hash'));
  const cost = Number(response.headers.get('x-ctxra-cost-usd'));
  assert.ok(cost > 0);
  assert.equal(response.headers.get('x-ctxra-cache-hit-ratio'), '0.769');

  const payload = (await response.json()) as Record<string, any>;
  assert.equal(payload.id, 'msg_1');

  // upstream saw the same body and the client's auth headers
  assert.equal(upstream.hits.length, 1);
  assert.equal(upstream.hits[0]?.path, '/v1/messages');
  assert.equal(upstream.hits[0]?.headers['x-api-key'], 'test-key');
  assert.equal(JSON.parse(upstream.hits[0]?.body ?? '{}').model, 'claude-sonnet-4-5');

  // one request event was logged with tokens and cost
  const requestEvents = events.filter((event) => event.type === 'request');
  assert.equal(requestEvents.length, 1);

  const metrics = (await (await fetch(`${proxy.url}/metrics`)).json()) as Record<string, any>;
  assert.equal(metrics.requestStats.total, 1);
  assert.equal(metrics.requestStats.completed, 1);
  assert.equal(metrics.tokens.input, 1200);
  assert.equal(metrics.tokens.output, 300);
  assert.equal(metrics.tokens.cacheRead, 4000);
  assert.equal(metrics.tokens.total, 5500);
  assert.equal(metrics.cache.reported, true);
  assert.ok(metrics.costUsd > 0);
  assert.equal(metrics.byModel['claude-sonnet-4-5'].requests, 1);
});

test('POST /v1/messages: persists the ledger so a later run sees the spend', async () => {
  const { proxy, dataDir } = await startHarness();
  await post(proxy, '/v1/messages', messageBody());

  const ledger = path.join(dataDir, '.ctxra', 'usage.jsonl');
  assert.equal(fs.existsSync(ledger), true);
  const lines = fs.readFileSync(ledger, 'utf8').trim().split('\n');
  assert.equal(lines.length, 1);

  const offline = new FinOpsEngine({ config: defaultConfig(), cwd: dataDir, persist: false });
  assert.equal(offline.snapshot().requestStats.total, 1);
});

test('POST /v1/messages: streams SSE through and still meters the usage frames', async () => {
  const { proxy } = await startHarness({}, { stream: true });
  const response = await post(proxy, '/v1/messages', messageBody('stream this please'));

  assert.equal(response.status, 200);
  assert.match(response.headers.get('content-type') ?? '', /text\/event-stream/);
  const text = await response.text();
  assert.match(text, /event: message_start/);
  assert.match(text, /event: message_stop/);

  const metrics = (await (await fetch(`${proxy.url}/metrics`)).json()) as Record<string, any>;
  assert.equal(metrics.requestStats.completed, 1);
  assert.equal(metrics.tokens.input, 100);
  assert.equal(metrics.tokens.output, 50);
  assert.equal(metrics.tokens.cacheRead, 900);
  assert.equal(metrics.cache.hitRatio, 0.9);
});

function scriptedStream(chunks: string[], hang = false): Record<string, unknown> {
  return { ...messageBody('stream this please'), stream: true, metadata: { sse: chunks, hang } };
}

const sse = (payload: unknown): string => `data: ${JSON.stringify(payload)}\n\n`;

test('session and agent headers: split the spend and still reach upstream', async () => {
  const { proxy, upstream } = await startHarness();
  const send = async (headers: Record<string, string>): Promise<void> => {
    const init = { method: 'POST', headers: { 'content-type': 'application/json', ...headers }, body: JSON.stringify(messageBody()) };
    await (await fetch(`${proxy.url}/v1/messages`, init)).text();
  };
  await send({ 'x-claude-code-session-id': 'claude-1' });
  await send({ 'x-claude-code-session-id': 'claude-1', 'x-claude-code-agent-id': 'agent-1' });
  await send({ 'session-id': 'codex-1' });
  await send({ 'session-id': 'not an id' });

  const { bySession } = proxy.engine.snapshot();
  assert.deepEqual(Object.keys(bySession).sort(), ['claude-1', 'codex-1', 'unattributed']);
  assert.deepEqual(Object.keys(bySession['claude-1']?.agents ?? {}), ['main', 'agent-1']);
  assert.equal(upstream.hits[0]?.headers['x-claude-code-session-id'], 'claude-1');
});

test('stream without usage: charged from an estimate and marked as one', async () => {
  const { proxy, dataDir } = await startHarness();
  const chunks = [sse({ choices: [{ delta: { content: 'a'.repeat(400) } }] }), 'data: [DONE]\n\n'];
  await (await post(proxy, '/v1/chat/completions', scriptedStream(chunks))).text();

  const snapshot = proxy.engine.snapshot();
  assert.equal(snapshot.requestStats.completed, 1);
  assert.equal(snapshot.tokens.output, 100);
  assert.ok(snapshot.tokens.input > 0);
  assert.ok(snapshot.costUsd > 0);
  assert.match(fs.readFileSync(path.join(dataDir, '.ctxra', 'usage.jsonl'), 'utf8'), /"usageEstimated":true/);
});

async function snapshotAfterDisconnect(proxy: RunningProxy, chunks: string[]): Promise<ReturnType<FinOpsEngine['snapshot']>> {
  const reader = (await post(proxy, '/v1/messages', scriptedStream(chunks, true))).body!.getReader();
  let missing = chunks.join('').length;
  while (missing > 0) missing -= (await reader.read()).value?.length ?? 0;
  await reader.cancel();
  for (let i = 0; i < 200; i += 1) {
    const snapshot = proxy.engine.snapshot();
    if (snapshot.requestStats.total === 1) return snapshot;
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  throw new Error('the interrupted request was never recorded');
}

test('stream cut by the client: what was already produced is still charged', async () => {
  const { proxy } = await startHarness();
  const snapshot = await snapshotAfterDisconnect(proxy, [
    sse({ type: 'message_start', message: { usage: { input_tokens: 100_000, output_tokens: 1 } } }),
    sse({ type: 'content_block_delta', delta: { text: 'a'.repeat(400) } }),
  ]);
  assert.equal(snapshot.requestStats.errors, 1);
  assert.equal(snapshot.tokens.input, 100_000);
  assert.equal(snapshot.tokens.output, 100);
  assert.equal(snapshot.costUsd, 0.3015);
});

test('a request cancelled before the first answer is recorded without cost', async () => {
  const { proxy, upstream } = await startHarness();
  const controller = new AbortController();
  const body = JSON.stringify({ ...messageBody(), metadata: { hang: true } });
  const cancelled = fetch(`${proxy.url}/v1/messages`, { method: 'POST', body, signal: controller.signal });
  while (upstream.hits.length === 0) await new Promise((resolve) => setTimeout(resolve, 5));
  controller.abort();
  await assert.rejects(cancelled);
  for (let i = 0; i < 200 && proxy.engine.snapshot().requestStats.total === 0; i += 1) {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  const { requestStats, costUsd } = proxy.engine.snapshot();
  assert.equal(requestStats.errors, 1);
  assert.equal(costUsd, 0);
});

test('hanging up after the last event is not an interruption', async () => {
  const { proxy } = await startHarness();
  const snapshot = await snapshotAfterDisconnect(proxy, [
    sse({ type: 'message_start', message: { usage: { input_tokens: 100, output_tokens: 1 } } }),
    sse({ type: 'content_block_delta', delta: { text: 'a'.repeat(400) } }),
    sse({ type: 'message_delta', usage: { output_tokens: 50 } }),
    sse({ type: 'message_stop' }),
  ]);
  assert.equal(snapshot.requestStats.completed, 1);
  assert.equal(snapshot.tokens.output, 50);
});

test('streams over 4 MB are metered to the end', async () => {
  const { proxy } = await startHarness();
  const chunks = [sse({ type: 'message_start', message: { usage: { input_tokens: 100, output_tokens: 1 } } })];
  for (let i = 0; i < 5; i += 1) chunks.push(sse({ type: 'ping', pad: 'a'.repeat(1 << 20) }));
  chunks.push(sse({ type: 'message_delta', usage: { output_tokens: 20_000 } }));
  await (await post(proxy, '/v1/messages', scriptedStream(chunks))).text();
  assert.equal(proxy.engine.snapshot().tokens.output, 20_000);
});

test('POST /v1/chat/completions: OpenAI-shaped requests are metered too', async () => {
  const { proxy, upstream } = await startHarness({}, {
    usage: { prompt_tokens: 1000, completion_tokens: 200, prompt_tokens_details: { cached_tokens: 800 } },
  });
  const response = await post(proxy, '/v1/chat/completions', {
    model: 'gpt-5-codex',
    messages: [{ role: 'user', content: 'port the handler to OpenAI shape' }],
  });
  assert.equal(response.status, 200);
  assert.equal(upstream.hits[0]?.path, '/v1/chat/completions');

  const metrics = (await (await fetch(`${proxy.url}/metrics`)).json()) as Record<string, any>;
  assert.equal(metrics.tokens.input, 200);
  assert.equal(metrics.tokens.cacheRead, 800);
  assert.equal(metrics.tokens.output, 200);
  assert.ok(metrics.byModel['gpt-5-codex']);
});

/* ------------------------------- block paths ------------------------------ */

test('budget cap: blocks before reaching upstream with 429 and records the block', async () => {
  const { proxy, upstream, events } = await startHarness({ budgets: { dailyTokens: 5, monthlyTokens: 5 } });
  const response = await post(proxy, '/v1/messages', messageBody());

  assert.equal(response.status, 429);
  assert.equal(response.headers.get('x-ctxra-action'), 'block');
  assert.match(response.headers.get('x-ctxra-reasons') ?? '', /daily_tokens_cap/);
  const body = (await response.json()) as Record<string, any>;
  assert.equal(response.headers.get('x-should-retry'), 'false');
  assert.match(body.error.message, /restart the proxy, or wait for the cap to reset/);
  assert.equal(body.error.type, 'ctxra_blocked');
  assert.ok(Array.isArray(body.error.reasons));
  assert.equal(upstream.hits.length, 0);

  const metrics = (await (await fetch(`${proxy.url}/metrics`)).json()) as Record<string, any>;
  assert.equal(metrics.requestStats.blocked, 1);
  assert.equal(metrics.requestStats.completed, 0);
  assert.equal(metrics.tokens.total, 0);
  const blockedEvent = events.find((event) => event.type === 'request' && event.status === 429);
  assert.ok(blockedEvent);
});

test('loop guard: the same request blocks at the cap without hitting upstream', async () => {
  const { proxy, upstream } = await startHarness({
    loopGuard: { repeatThreshold: 2, blockThreshold: 3 },
    budgets: { dailyTokens: 10_000_000, monthlyTokens: 10_000_000, dailyUsd: 100, monthlyUsd: 1000 },
  });
  const body = messageBody('loop me forever and ever');

  const first = await post(proxy, '/v1/messages', body);
  assert.equal(first.status, 200);
  const second = await post(proxy, '/v1/messages', body);
  assert.equal(second.status, 200);
  assert.equal(second.headers.get('x-ctxra-action'), 'warn');

  const third = await post(proxy, '/v1/messages', body);
  assert.equal(third.status, 429);
  assert.match(third.headers.get('x-ctxra-reasons') ?? '', /loop_request_repeat/);
  assert.equal(third.headers.get('retry-after'), '10');
  assert.equal(third.headers.get('x-should-retry'), 'false');
  assert.match(await third.clone().text(), /Tell the agent to try something else/);

  assert.equal(upstream.hits.length, 2);
});

/* -------------------------------- idle guard ------------------------------ */

/** A proxy that starts with a ledger whose session last wrote 200,000 tokens to the 1-hour cache two hours ago. */
async function startWithExpiredSession(idleGuard: Record<string, unknown>, logs: Record<string, string> = {}) {
  const upstream = await fakeUpstream();
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-proxy-idle-'));
  fs.mkdirSync(path.join(dataDir, '.ctxra'));
  const record = {
    ts: new Date(Date.now() - 2 * 3_600_000).toISOString(),
    model: 'claude-opus-5-5',
    sessionId: 's1',
    outcome: 'completed',
    cacheCreationTokens: 200_000,
    cacheCreation1hTokens: 200_000,
  };
  fs.writeFileSync(path.join(dataDir, '.ctxra', 'usage.jsonl'), `${JSON.stringify(record)}\n`);
  const claudeDir = path.join(dataDir, 'claude');
  fs.mkdirSync(path.join(claudeDir, 'projects', 'p'), { recursive: true });
  for (const [session, log] of Object.entries(logs)) fs.writeFileSync(path.join(claudeDir, 'projects', 'p', `${session}.jsonl`), log);
  const events: string[] = [];
  const proxy = await startProxyServer({
    config: mergeConfig(defaultConfig(), {
      proxy: { host: '127.0.0.1', port: 0, upstreamUrl: upstream.url, timeoutMs: 5000 },
      budgets: { dailyTokens: 1e9, monthlyTokens: 1e9 },
      idleGuard,
    }),
    cwd: dataDir,
    claudeDir,
    logger: (event) => events.push(formatLogEvent(event)),
  });
  servers.push(() => proxy.close());
  const send = (text: string): Promise<Response> =>
    fetch(`${proxy.url}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-claude-code-session-id': 's1' },
      body: JSON.stringify({ ...messageBody(text + 'word'.repeat(210_000)), model: 'claude-opus-5-5' }),
    });
  const packets = (): Array<Record<string, any>> => new HandoffStore(path.join(dataDir, '.ctxra', 'handoffs.jsonl')).all();
  const ledger = (): Array<Record<string, any>> =>
    fs.readFileSync(path.join(dataDir, '.ctxra', 'usage.jsonl'), 'utf8').trim().split('\n').slice(1).map((line) => JSON.parse(line));
  return { proxy, upstream, send, events, packets, ledger, dataDir };
}

const pausedMessage = async (response: Response): Promise<string> => ((await response.json()) as { error: { message: string } }).error.message;

test('idle guard: warns in a header and forwards the request unchanged by default', async () => {
  const { upstream, send } = await startWithExpiredSession({});
  const response = await send('hello again ');
  assert.equal(response.status, 200);
  assert.equal(
    response.headers.get('x-ctxra-cache-ttl-warn'),
    'expired; idle-minutes=120; ttl-minutes=60; tokens=200000; extra-usd=1.56',
  );
  assert.equal(JSON.parse(upstream.hits[0]!.body).messages[0].content, `hello again ${'word'.repeat(210_000)}`);
  assert.equal((await send('next ')).headers.get('x-ctxra-cache-ttl-warn'), null);
});

test('idle guard: pauses once with a status agents do not retry, then lets the next request through', async () => {
  const { proxy, upstream, send } = await startWithExpiredSession({ pauseOnExpired: true });
  const paused = await send('hello again ');
  assert.equal(paused.status, 403);
  assert.equal(paused.headers.get('x-should-retry'), 'false');
  assert.equal(paused.headers.get('x-ctxra-reasons'), 'cache_expired');
  const { error } = (await paused.json()) as { error: { type: string; message: string } };
  assert.equal(error.type, 'ctxra_paused');
  assert.match(error.message, /about \$1\.56 extra\. Send it again to continue/);
  assert.equal(upstream.hits.length, 0);

  assert.equal((await send('yes, continue ')).status, 200);
  assert.equal(upstream.hits.length, 1);
  const text = await (await fetch(`${proxy.url}/metrics?format=prometheus`)).text();
  assert.match(text, /ctxra_cache_expired_paused_total 1/);
  assert.match(text, /ctxra_cache_expired_warned_total 1/);
});

const SESSION_LOG = [
  { type: 'user', cwd: '/work/shop', message: { role: 'user', content: `fix the login, key ${['sk', 'ant', 'api03', 'A1b2C3d4'.repeat(4)].join('-')}` } },
  { type: 'assistant', message: { role: 'assistant', model: 'claude-opus-5-5', content: [{ type: 'text', text: 'Login works, tests are left.' }] } },
]
  .map((row) => JSON.stringify(row))
  .join('\n');

test('auto handoff: has a packet ready when it pauses, and continuing keeps the session as it was', async () => {
  const { upstream, send, packets, ledger, events, dataDir } = await startWithExpiredSession({ autoHandoff: true }, { s1: SESSION_LOG });
  const paused = await send('hello again ');
  assert.equal(paused.status, 403);
  const message = await pausedMessage(paused);
  const [packet, ...others] = packets();
  assert.equal(others.length, 0);
  assert.ok(message.includes(`claude "$(ctxra handoff show ${packet!.id} --data-dir '${path.join(dataDir, '.ctxra')}')"`), message);
  assert.match(events[0]!, /new session instead: claude "\$\(ctxra handoff show ho_/);
  assert.equal(upstream.hits.length, 0); // no model was called for the packet
  assert.match(JSON.stringify(packet), /"goal":"fix the login.*last request: hello again .*Login works, tests are left/);
  assert.doesNotMatch(JSON.stringify(packet), /A1b2C3d4/);

  // Cancelled: the user sends again. The request passes unchanged and no second packet is drafted.
  assert.equal((await send('yes, continue ')).status, 200);
  assert.equal(JSON.parse(upstream.hits[0]!.body).messages[0].content, `yes, continue ${'word'.repeat(210_000)}`);
  assert.equal(packets().length, 1);
  assert.deepEqual(ledger().map((row) => [row.outcome, row.handoffId]), [['blocked', packet!.id], ['completed', packet!.id]]);
});

test('auto handoff: still pauses, with the command to run by hand, when there is no log or no usable one', async () => {
  for (const logs of [{}, { s1: 'not json' }] as Array<Record<string, string>>) {
    const { send, packets } = await startWithExpiredSession({ autoHandoff: true }, logs);
    const paused = await send('hello again ');
    assert.equal(paused.status, 403);
    assert.match(await pausedMessage(paused), /claude "\$\(ctxra handoff auto --session s1\)"/);
    assert.equal(packets().length, 0);
    assert.equal((await send('continue ')).status, 200);
  }
});

test('auto handoff: a packet that cannot be saved does not break the request', async () => {
  const { send, events, dataDir } = await startWithExpiredSession({ autoHandoff: true }, { s1: SESSION_LOG });
  fs.mkdirSync(path.join(dataDir, '.ctxra', 'handoffs.jsonl')); // a folder where the file should be
  assert.match(await pausedMessage(await send('hello again ')), /ctxra handoff auto --session s1/);
  assert.match(events.join('\n'), /no handoff packet: /);
  assert.equal((await send('continue ')).status, 200);
});

test('auto handoff: off by default, and off with the guard', async () => {
  for (const idleGuard of [{}, { pauseOnExpired: true }, { enabled: false, autoHandoff: true }]) {
    const { send, packets, events } = await startWithExpiredSession(idleGuard, { s1: SESSION_LOG });
    assert.equal((await send('hello again ')).status, 'pauseOnExpired' in idleGuard ? 403 : 200);
    assert.equal(packets().length, 0);
    assert.equal(events.some((event) => event.includes('ctxra handoff auto --session s1')), !('enabled' in idleGuard));
  }
});

test('typedRequestOf: takes what the user typed, not the blocks Claude Code adds', () => {
  const of = (content: unknown, role = 'user') => typedRequestOf({ messages: [{ role: 'user', content: 'older' }, { role, content }] });
  assert.equal(of('add tests'), 'add tests');
  assert.equal(of([{ type: 'text', text: '<system-reminder>x</system-reminder>' }, { type: 'text', text: ' add tests ' }]), 'add tests');
  assert.equal(of([{ type: 'tool_result', tool_use_id: 't', content: 'output' }]), '');
  assert.equal(of('add tests', 'assistant'), '');
  for (const body of [null, {}, { messages: 'x' }, { messages: [] }]) assert.equal(typedRequestOf(body), '');
});

test('newSessionCommand: quotes the data folder', () => {
  assert.equal(newSessionCommand('s1'), 'claude "$(ctxra handoff auto --session s1)"');
  assert.equal(newSessionCommand('s1', { id: 'ho_1', dataDir: "/it's here" }), `claude "$(ctxra handoff show ho_1 --data-dir '/it'\\''s here')"`);
});

test('draftIdleHandoff: an id from a header never becomes a path or the newest session', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-idle-id-'));
  const store = new HandoffStore(path.join(dir, 'handoffs.jsonl'));
  fs.writeFileSync(path.join(dir, 'x.jsonl'), SESSION_LOG);
  for (const id of ['x.jsonl', '../x', 'latest', '']) assert.equal(draftIdleHandoff(id, '', dir, store, Date.now()), null);
});

/* -------------------------------- secret guard ---------------------------- */

const FAKE_KEY = ['sk', 'ant', 'api03', 'A1b2C3d4'.repeat(4)].join('-');
const GUARDED_BODIES: Record<string, (text: string) => unknown> = {
  '/v1/messages': (text) => messageBody(text),
  '/v1/chat/completions': (text) => ({ model: 'gpt-6', messages: [{ role: 'user', content: text }] }),
  '/v1/responses': (text) => ({ model: 'gpt-6', input: text }),
  '/v1/messages/count_tokens': (text) => messageBody(text), // not metered, but it carries the whole conversation
};

for (const mode of ['off', 'warn', 'block'] as const) {
  test(`secret guard: mode ${mode} on every path that carries a conversation`, async () => {
    const { proxy, upstream, dataDir } = await startHarness({ secretGuard: { mode } });
    for (const [pathname, body] of Object.entries(GUARDED_BODIES)) {
      const before = upstream.hits.length;
      const response = await post(proxy, pathname, body(`deploy with ${FAKE_KEY}`));
      const blocked = mode === 'block';
      assert.equal(upstream.hits.length - before, blocked ? 0 : 1, pathname);
      assert.equal(response.status === 403, blocked, pathname);
      assert.equal(response.headers.get('x-ctxra-secret-guard'), mode === 'off' ? null : `${mode}; count=1; rules=anthropic_key`);
      if (!blocked) {
        assert.ok(upstream.hits.at(-1)!.body.includes(FAKE_KEY), 'the request is forwarded unchanged');
        continue;
      }
      assert.equal(response.headers.get('x-should-retry'), 'false');
      const text = await response.text();
      assert.match(text, /ctxra_secret_blocked.*Anthropic API key.*\/rewind/);
      assert.ok(!text.includes(FAKE_KEY));
    }
    const { secretGuard } = (await (await fetch(`${proxy.url}/metrics`)).json()) as Record<string, any>;
    assert.deepEqual(secretGuard, { mode, warned: mode === 'warn' ? 4 : 0, blocked: mode === 'block' ? 4 : 0 });
    assert.equal(fs.existsSync(path.join(dataDir, '.ctxra', 'security-audit.jsonl')), mode !== 'off');
  });
}

test('secret guard: the audit log names the rule once per session and never holds the secret', async () => {
  const { proxy, dataDir } = await startHarness({ secretGuard: { mode: 'block' } });
  fs.mkdirSync(path.join(dataDir, '.ctxra'), { recursive: true });
  fs.writeFileSync(path.join(dataDir, '.ctxra', 'secret-guard.salt'), 'a'.repeat(64));
  const send = (session: string): Promise<Response> =>
    fetch(`${proxy.url}/v1/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-claude-code-session-id': session },
      body: JSON.stringify(messageBody(`PORT=1\nDB_PASSWORD=hunter2hunter2\nkey ${FAKE_KEY}`)),
    });
  for (const session of ['s1', 's1', 's2']) assert.equal((await send(session)).status, 403);
  const log = fs.readFileSync(path.join(dataDir, '.ctxra', 'security-audit.jsonl'), 'utf8');
  assert.doesNotMatch(log, /hunter2|sk-ant/);
  const rows = log.trim().split('\n').map((line) => JSON.parse(line) as Record<string, string>);
  assert.deepEqual(rows.map(({ ts, ...row }) => [typeof ts, ...Object.values(row)]), [
    ['string', 'block', 'env_assignment', '731577ca', 's1'],
    ['string', 'block', 'anthropic_key', '1e774eb6', 's1'],
    ['string', 'block', 'env_assignment', '731577ca', 's2'],
    ['string', 'block', 'anthropic_key', '1e774eb6', 's2'],
  ]);
});

test('secret guard: block mode only warns about rules that also match harmless text, and ignores masked values', async () => {
  const { proxy, upstream } = await startHarness({ secretGuard: { mode: 'block' } });
  const warned = await post(proxy, '/v1/messages', messageBody('API_TOKEN=change-me'));
  assert.equal(warned.headers.get('x-ctxra-secret-guard'), 'warn; count=1; rules=env_assignment');
  const masked = await post(proxy, '/v1/messages', messageBody('API_TOKEN=[CTXRA_SECRET_1]\nDB_PASSWORD="[CTXRA_SECRET_2]"'));
  assert.equal(masked.headers.get('x-ctxra-secret-guard'), null);
  assert.equal(upstream.hits.length, 2);
});

/* -------------------------------- passthrough ----------------------------- */

test('GET passthrough: non-metered paths are forwarded transparently', async () => {
  const { proxy, upstream } = await startHarness();
  const response = await fetch(`${proxy.url}/v1/models`);
  assert.equal(response.status, 200);
  assert.equal(response.headers.get('x-ctxra'), 'passthrough');
  const body = (await response.json()) as Record<string, any>;
  assert.equal(body.data[0].id, 'claude-sonnet-4-5');
  assert.equal(upstream.hits[0]?.method, 'GET');
});

test('bad json: returns 400 without calling upstream', async () => {
  const { proxy, upstream } = await startHarness();
  const response = await fetch(`${proxy.url}/v1/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: '{ not json',
  });
  assert.equal(response.status, 400);
  assert.equal(upstream.hits.length, 0);
});

test('upstream failure: returns 502 and records an error', async () => {
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-proxy-down-'));
  const config = mergeConfig(defaultConfig(), {
    proxy: { host: '127.0.0.1', port: 0, upstreamUrl: 'http://127.0.0.1:1', timeoutMs: 2000 },
  });
  const proxy = await startProxyServer({ config, cwd: dataDir });
  servers.push(() => proxy.close());

  const response = await post(proxy, '/v1/messages', messageBody());
  assert.equal(response.status, 502);
  const body = (await response.json()) as Record<string, any>;
  assert.equal(body.error.type, 'ctxra_upstream_error');

  const metrics = (await (await fetch(`${proxy.url}/metrics`)).json()) as Record<string, any>;
  assert.equal(metrics.requestStats.errors, 1);
});

/* --------------------------------- formats -------------------------------- */

test('GET /metrics?format=prometheus: exposes counters and budget gauges', async () => {
  const { proxy } = await startHarness();
  await post(proxy, '/v1/messages', messageBody());

  const response = await fetch(`${proxy.url}/metrics?format=prometheus`);
  assert.equal(response.status, 200);
  assert.match(response.headers.get('content-type') ?? '', /text\/plain/);
  const text = await response.text();
  assert.match(text, /# TYPE ctxra_requests_total counter/);
  assert.match(text, /ctxra_requests_total 1/);
  assert.match(text, /ctxra_tokens_total\{kind="input"\} 1200/);
  assert.match(text, /ctxra_budget_action\{action="allow"\} 1/);
  assert.match(text, /ctxra_prompt_cache_hit_ratio 0\.7/);
});

test('renderPrometheus: omits the reported cache gauge until a provider reports it', () => {
  const engine = new FinOpsEngine({
    config: defaultConfig(),
    cwd: fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-prom-')),
    persist: false,
  });
  const text = renderPrometheus(engine.snapshot());
  assert.match(text, /ctxra_requests_total 0/);
  assert.doesNotMatch(text, /ctxra_prompt_cache_hit_ratio /);
  assert.match(text, /ctxra_prompt_cache_hit_ratio_estimated 0/);
});

test('extractSseUsage: merges message_start and message_delta usage', () => {
  const text = [
    'event: message_start',
    'data: {"type":"message_start","message":{"usage":{"input_tokens":10,"cache_read_input_tokens":90}}}',
    '',
    'event: message_delta',
    'data: {"type":"message_delta","usage":{"output_tokens":7}}',
    '',
    'data: [DONE]',
    'data: not-json',
  ].join('\n');
  const usage = extractSseUsage(text);
  assert.deepEqual(usage, {
    inputTokens: 10,
    outputTokens: 7,
    cacheReadTokens: 90,
    cacheCreationTokens: 0,
    cacheCreation1hTokens: 0,
    cacheReported: true,
  });
  assert.equal(extractSseUsage('event: ping\ndata: {"type":"ping"}'), null);
});

test('port conflict: a second proxy on the same port fails with a helpful error', async () => {
  const { proxy } = await startHarness();
  const config = mergeConfig(defaultConfig(), {
    proxy: { host: proxy.host, port: proxy.port, upstreamUrl: 'http://127.0.0.1:1', timeoutMs: 1000 },
  });
  await assert.rejects(() => startProxyServer({ config }), /EADDRINUSE/);
});
