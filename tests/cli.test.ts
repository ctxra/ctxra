import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { spawn, spawnSync } from 'node:child_process';
import http from 'node:http';
import type { AddressInfo } from 'node:net';
import { once } from 'node:events';
import { fileURLToPath } from 'node:url';
import { runCli, type CliIO } from '../src/cli.js';
import { auditClaudeLogs } from '../src/core/claude-audit.js';
import { findClaudeLog } from '../src/core/claude-log.js';
import { defaultConfig } from '../src/core/config.js';

interface Captured {
  code: number;
  out: string;
  err: string;
}

const cli = (cwd: string, ...args: string[]): Promise<Captured> => cliWithEnv(cwd, {}, ...args);

async function cliWithEnv(cwd: string, env: Record<string, string>, ...args: string[]): Promise<Captured> {
  let out = '';
  let err = '';
  const io: Partial<CliIO> = {
    cwd,
    stdout: (text) => {
      out += text;
    },
    stderr: (text) => {
      err += text;
    },
    env: { HOME: cwd, ...env }, // never the real home folder: init and audit read the session logs in it
    now: () => Date.parse('2026-12-30T01:00:00.000Z'),
  };
  const code = await runCli(args, io);
  return { code, out, err };
}

function tempDir(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-cli-'));
}

test('version and help', async () => {
  const dir = tempDir();
  const version = await cli(dir, '--version');
  assert.equal(version.code, 0);
  assert.equal(version.out.trim(), '0.1.7');

  const help = await cli(dir);
  assert.equal(help.code, 0);
  assert.match(help.out, /ctxra <command>/);
  assert.match(help.out, /handoff/);

  const unknown = await cli(dir, 'frobnicate');
  assert.equal(unknown.code, 1);
  assert.match(unknown.err, /Unknown command/);
});

test('init: writes a default config and refuses to overwrite without --force', async () => {
  const dir = tempDir();
  const first = await cli(dir, 'init');
  assert.equal(first.code, 0);
  assert.match(first.out, /Created \.ctxra\/config\.json/);
  assert.match(first.out, /ctxra proxy/);

  const configPath = path.join(dir, '.ctxra', 'config.json');
  const config = JSON.parse(fs.readFileSync(configPath, 'utf8')) as Record<string, any>;
  assert.equal(config.proxy.port, 8787);
  assert.ok(config.budgets.dailyUsd > 0);
  assert.ok(config.prices.default);

  const second = await cli(dir, 'init');
  assert.equal(second.code, 1);
  assert.match(second.err, /already exists/);

  const forced = await cli(dir, 'init', '--force');
  assert.equal(forced.code, 0);
});

test('init: reports a broken config file instead of crashing', async () => {
  const dir = tempDir();
  fs.mkdirSync(path.join(dir, '.ctxra'), { recursive: true });
  fs.writeFileSync(path.join(dir, '.ctxra', 'config.json'), '{ broken');
  const result = await cli(dir, 'metrics');
  assert.equal(result.code, 1);
  assert.match(result.err, /Config error/);
});

test('metrics: falls back to the local ledger when no proxy is running', async () => {
  const dir = tempDir();
  const result = await cli(dir, 'metrics', '--url', 'http://127.0.0.1:1', '--timeout', '200');
  assert.equal(result.code, 0);
  assert.match(result.out, /local ledger/);
  assert.match(result.out, /Requests\s+0 total/);
  assert.match(result.out, /Budget\s+allow/);
  assert.match(result.out, /Pricing/);
});

test('metrics: --json prints a machine-readable snapshot', async () => {
  const dir = tempDir();
  const result = await cli(dir, 'metrics', '--json', '--url', 'http://127.0.0.1:1', '--timeout', '200');
  assert.equal(result.code, 0);
  const parsed = JSON.parse(result.out) as Record<string, any>;
  assert.equal(parsed.source, 'ledger');
  assert.equal(parsed.service, 'ctxra');
  assert.equal(parsed.budget.action, 'allow');
});

test('metrics: --prometheus prints exposition text', async () => {
  const dir = tempDir();
  const result = await cli(dir, 'metrics', '--prometheus', '--url', 'http://127.0.0.1:1', '--timeout', '200');
  assert.equal(result.code, 0);
  assert.match(result.out, /# TYPE ctxra_requests_total counter/);
});

test('handoff create → list → show → validate round-trip', async () => {
  const dir = tempDir();
  const inputPath = path.join(dir, 'handoff.json');
  fs.writeFileSync(
    inputPath,
    JSON.stringify({
      from: 'claude-code',
      to: 'cursor',
      goal: 'Finish the proxy budget caps and hand off to Cursor.',
      touchedFiles: [{ path: 'src/proxy/server.ts', change: 'added block path' }],
      decisions: [{ decision: 'meter at the proxy', rationale: 'works for every agent' }],
      failedAttempts: [{ attempt: 'sqlite', error: 'native build issues', lesson: 'use JSONL' }],
      nextSteps: [{ step: 'wire ANTHROPIC_BASE_URL', priority: 'high' }],
    }),
  );

  const created = await cli(dir, 'handoff', 'create', '--file', 'handoff.json', '--format', 'json');
  assert.equal(created.code, 0, created.err);
  const packet = JSON.parse(created.out) as Record<string, any>;
  assert.equal(packet.from, 'claude-code');
  assert.equal(packet.to, 'cursor');
  assert.ok(packet.id.startsWith('ho_'));
  assert.ok(packet.tokenBudget.used > 0 && packet.tokenBudget.used <= 2000);
  assert.match(created.err, /saved ho_/);

  const storePath = path.join(dir, '.ctxra', 'handoffs.jsonl');
  assert.equal(fs.existsSync(storePath), true);

  const listed = await cli(dir, 'handoff', 'list');
  assert.equal(listed.code, 0);
  assert.match(listed.out, new RegExp(packet.id));

  const listedJson = await cli(dir, 'handoff', 'list', '--json');
  const listParsed = JSON.parse(listedJson.out) as Array<Record<string, any>>;
  assert.equal(listParsed.length, 1);
  assert.equal(listParsed[0]?.id, packet.id);

  const shown = await cli(dir, 'handoff', 'show');
  assert.equal(shown.code, 0);
  assert.match(shown.out, /## Goal/);
  assert.match(shown.out, /Finish the proxy budget caps/);

  const shownJson = await cli(dir, 'handoff', 'show', packet.id, '--format', 'json');
  assert.equal((JSON.parse(shownJson.out) as Record<string, any>).id, packet.id);

  const validateFile = path.join(dir, 'packet.json');
  fs.writeFileSync(validateFile, shownJson.out);
  const validated = await cli(dir, 'handoff', 'validate', 'packet.json');
  assert.equal(validated.code, 0);
  assert.match(validated.out, /valid/);

  const outPath = path.join(dir, 'out', 'packet.md');
  const written = await cli(dir, 'handoff', 'show', '--out', outPath);
  assert.equal(written.code, 0);
  assert.ok(fs.readFileSync(outPath, 'utf8').includes('## Next steps'));
});

test('handoff create --goal: quick packet and secret masking', async () => {
  const dir = tempDir();
  const created = await cli(
    dir,
    'handoff',
    'create',
    '--goal',
    'Rotate the leaked key ghp_16CharactersLongToken1234567890abcd before the demo',
  );
  assert.equal(created.code, 0, created.err);
  assert.match(created.err, /masked 1 potential secret \(github_token\)/);
  assert.equal(created.out.includes('ghp_16CharactersLongToken1234567890abcd'), false);
  assert.match(created.out, /\[CTXRA_SECRET_1\]/);

  const stored = fs.readFileSync(path.join(dir, '.ctxra', 'handoffs.jsonl'), 'utf8');
  assert.equal(stored.includes('ghp_16CharactersLongToken1234567890abcd'), false);
});

test('handoff create: rejects a packet over budget unless allowed', async () => {
  const dir = tempDir();
  const inputPath = path.join(dir, 'big.json');
  fs.writeFileSync(
    inputPath,
    JSON.stringify({
      goal: 'A very long goal that will not fit in a small budget. '.repeat(20),
      nextSteps: [{ step: 'do the thing' }],
    }),
  );

  const rejected = await cli(dir, 'handoff', 'create', '--file', 'big.json', '--limit', '40');
  assert.equal(rejected.code, 1);
  assert.match(rejected.err, /token_budget_exceeded/);
  assert.equal(fs.existsSync(path.join(dir, '.ctxra', 'handoffs.jsonl')), false);

  const allowed = await cli(dir, 'handoff', 'create', '--file', 'big.json', '--limit', '40', '--allow-over-budget');
  assert.equal(allowed.code, 0, allowed.err);
  assert.match(allowed.err, /warning: over budget/);
});

test('handoff: missing input, bad json, and unknown packets exit non-zero', async () => {
  const dir = tempDir();
  const noInput = await cli(dir, 'handoff', 'create');
  assert.equal(noInput.code, 1);
  assert.match(noInput.err, /--file <handoff.json> or --goal/);

  fs.writeFileSync(path.join(dir, 'bad.json'), '{ nope');
  const badJson = await cli(dir, 'handoff', 'create', '--file', 'bad.json');
  assert.equal(badJson.code, 1);
  assert.match(badJson.err, /Invalid JSON/);

  fs.writeFileSync(path.join(dir, 'nogoal.json'), JSON.stringify({ touchedFiles: [] }));
  const noGoal = await cli(dir, 'handoff', 'create', '--file', 'nogoal.json');
  assert.equal(noGoal.code, 1);
  assert.match(noGoal.err, /goal/);

  const noPacket = await cli(dir, 'handoff', 'show');
  assert.equal(noPacket.code, 1);
  assert.match(noPacket.err, /No handoff packets yet/);

  const missing = await cli(dir, 'handoff', 'show', 'ho_missing');
  assert.equal(missing.code, 1);
  assert.match(missing.err, /ho_missing/);

  const validateMissing = await cli(dir, 'handoff', 'validate', 'nothing.json');
  assert.equal(validateMissing.code, 1);
  assert.match(validateMissing.err, /Cannot read/);
});

test('handoff validate: reports an invalid packet with reasons', async () => {
  const dir = tempDir();
  fs.writeFileSync(path.join(dir, 'broken.json'), JSON.stringify({ version: 1, id: 'x', goal: '' }));
  const result = await cli(dir, 'handoff', 'validate', 'broken.json');
  assert.equal(result.code, 1);
  assert.match(result.err, /invalid/);
  assert.match(result.err, /goal/);

  const asJson = await cli(dir, 'handoff', 'validate', 'broken.json', '--json');
  assert.equal(asJson.code, 1);
  const parsed = JSON.parse(asJson.out) as Record<string, any>;
  assert.equal(parsed.valid, false);
  assert.ok(parsed.errors.length > 0);
});

test('handoff: --data-dir and --config are honored', async () => {
  const dir = tempDir();
  const dataDir = path.join(dir, 'custom-data');
  const created = await cli(dir, 'handoff', 'create', '--goal', 'use a custom data dir', '--data-dir', dataDir);
  assert.equal(created.code, 0, created.err);
  assert.equal(fs.existsSync(path.join(dataDir, 'handoffs.jsonl')), true);

  const listed = await cli(dir, 'handoff', 'list', '--data-dir', dataDir);
  assert.equal(listed.code, 0);
  assert.match(listed.out, /use a custom data dir/);
});

const SESSION_LOG = fs.readFileSync(new URL('../../tests/fixtures/claude-session.jsonl', import.meta.url), 'utf8');

const userRow = (text: string): string => JSON.stringify({ type: 'user', cwd: '/work/shop', message: { role: 'user', content: text } });

test('handoff auto: drafts a packet from a session log', async () => {
  const dir = tempDir();
  fs.writeFileSync(path.join(dir, 'log.jsonl'), SESSION_LOG);
  const created = await cli(dir, 'handoff', 'auto', '--session', 'log.jsonl', '--format', 'json');
  assert.equal(created.code, 0, created.err);
  const packet = JSON.parse(created.out) as Record<string, any>;
  assert.equal(packet.goal, 'Refund endpoint');
  assert.equal(packet.project, 'shop');
  assert.deepEqual(packet.touchedFiles, [
    { path: '/etc/shop.conf', change: 'edited once' },
    { path: 'src/refund.ts', change: 'written, edited 2 times' },
    { path: 'src/routes.ts', change: 'edited once' },
  ]);
  assert.deepEqual(packet.failedAttempts, [
    { attempt: 'Bash: npm run e2e', error: 'Exit code 1 connection refused' },
    { attempt: 'Edit: /work/shop/src/never.ts', error: 'String to replace not found in file.' },
  ]);
  assert.deepEqual(packet.nextSteps.map((next: { step: string }) => next.step), [
    'Continue from the last request: 환불 한도를 10만원으로 넣어 줘',
    'The last session stopped here, in its own words: 한도 검사를 넣었습니다. e2e는 아직 실패합니다.',
    'Commands that worked last, latest first: `npm test`',
    'Check `git status` first: files changed by shell commands are not listed here.',
  ]);
  assert.match(created.err, /drafted from log\.jsonl without calling a model/);
  assert.match(created.err, /decisions are not in the log/);

  const renamed = await cli(dir, 'handoff', 'auto', '--session', 'log.jsonl', '--goal', 'Ship refunds', '--format', 'json');
  assert.equal(JSON.parse(renamed.out).goal, 'Ship refunds');
});

test('handoff auto: a long session fits the limit and a cut never exposes a secret', async () => {
  const dir = tempDir();
  // The 1,200-character cut lands inside the key.
  const secret = `sk-ant-api03-${'A1b2C3d4'.repeat(8)}`;
  fs.writeFileSync(path.join(dir, 'long.jsonl'), userRow(`${'x '.repeat(590)}${secret} ${'긴 요청 '.repeat(4000)}`));
  const created = await cli(dir, 'handoff', 'auto', '--session', 'long.jsonl', '--format', 'json');
  assert.equal(created.code, 0, created.err);
  assert.ok(JSON.parse(created.out).tokenBudget.remaining >= 0);
  assert.doesNotMatch(created.out, /sk-ant-api03/);
  assert.doesNotMatch(fs.readFileSync(path.join(dir, '.ctxra', 'handoffs.jsonl'), 'utf8'), /sk-ant-api03/);
});

test('handoff auto: masks .env lines quoted anywhere in the last request', async () => {
  const dir = tempDir();
  const lines = 'Use this file:\nPORT=1\nDB_PASSWORD=abc12345\n     3\tADMIN_TOKEN=zyx98765';
  fs.writeFileSync(path.join(dir, 'env.jsonl'), userRow(lines));
  const created = await cli(dir, 'handoff', 'auto', '--session', 'env.jsonl');
  assert.equal(created.code, 0, created.err);
  assert.match(created.err, /masked/);
  assert.doesNotMatch(created.out, /abc12345|zyx98765/);
  assert.match(created.out, /PORT=1/);
});

test('findClaudeLog: finds the newest log of a folder, or a session id in any project', () => {
  const config = tempDir();
  const project = path.join(config, 'projects', '-work-my-shop');
  fs.mkdirSync(project, { recursive: true });
  for (const [name, at] of [['new-1', 2000], ['old-1', 1000]] as const) {
    fs.writeFileSync(path.join(project, `${name}.jsonl`), '');
    fs.utimesSync(path.join(project, `${name}.jsonl`), at, at);
  }
  assert.equal(findClaudeLog('latest', config, '/work/my_shop'), path.join(project, 'new-1.jsonl'));
  assert.equal(findClaudeLog('latest', config, '/work/other'), null);
  assert.equal(findClaudeLog('old-1', config, '/work/other'), path.join(project, 'old-1.jsonl'));
  assert.equal(findClaudeLog('../-work-my-shop/old-1', config, '/work/other'), null);
});

test('handoff auto: says so when there is nothing to draft from', async () => {
  const dir = tempDir();
  const missing = await cli(dir, 'handoff', 'auto', '--session', 'missing.jsonl');
  assert.equal(missing.code, 1);
  assert.match(missing.err, /No Claude Code session log for "missing\.jsonl"/);

  fs.writeFileSync(path.join(dir, 'empty.jsonl'), '');
  const empty = await cli(dir, 'handoff', 'auto', '--session', 'empty.jsonl');
  assert.equal(empty.code, 1);
  assert.match(empty.err, /no user request to hand off/);
});

const CLAUDE_HOME = fileURLToPath(new URL('../../tests/fixtures/claude-home', import.meta.url));

/** A stand-in for the real client: tests must not depend on what is installed. */
function fakeClaude(dir: string): string {
  const bin = path.join(dir, 'bin');
  fs.mkdirSync(bin);
  fs.writeFileSync(path.join(bin, 'claude'), '#!/bin/sh\necho "2.1.358 (Claude Code)"\n', { mode: 0o755 });
  return bin;
}

test('init ends with a four-line summary of the last 30 days and changes nothing of Claude Code', async () => {
  const dir = tempDir();
  const before = fs.readdirSync(CLAUDE_HOME);
  const { code, out } = await cliWithEnv(dir, { PATH: fakeClaude(dir), CLAUDE_CONFIG_DIR: CLAUDE_HOME }, 'init');
  assert.equal(code, 0);
  assert.equal(
    out.slice(out.indexOf('Claude Code 2.1.358')),
    `Claude Code 2.1.358 · not connected to Ctxra yet

Your last 30 days (3 session logs, read on this computer only)
  Sessions / responses       3 / 6
  Cost at API list prices    $2.97
  Prompt-cache hit rate      20.1%
  Cache rebuilt after 60+ idle minutes  $2.04 extra (68.8%, 3 times)
An estimate from API list prices, not your bill. A Pro or Max plan is billed differently.

Next: ctxra connect claude
`,
  );
  assert.doesNotMatch(out, /secret plan|private|"s1"|work-a/);
  assert.deepEqual(fs.readdirSync(CLAUDE_HOME), before);
});

test('audit --json: counts each response once, also when a resumed session copied it', async () => {
  const { out } = await cliWithEnv(tempDir(), { CLAUDE_CONFIG_DIR: CLAUDE_HOME }, 'audit', '--json');
  const { claude, costUsd, cacheHitRatio, idleExtraUsd, peakDayUsd, peakDayTokens, ...counts } = JSON.parse(out) as Record<string, any>;
  assert.deepEqual(claude, { found: false, version: null, baseUrl: 'default' });
  assert.deepEqual(counts, { days: 30, logFiles: 3, sessions: 3, responses: 6, idleRewrites: 3, activeDays: 2, daysOverCap: 0, cappedTokens: 403_500, suggestedCaps: null });
  assert.deepEqual([costUsd, cacheHitRatio, idleExtraUsd].map((n: number) => n.toFixed(4)), ['2.9662', '0.2008', '2.0400']);
});

test('audit --share: four anonymous lines, no path or session id', async () => {
  const dir = tempDir();
  const { code, out } = await cliWithEnv(dir, { CLAUDE_CONFIG_DIR: CLAUDE_HOME }, 'audit', '--share');
  assert.equal(code, 0);
  assert.equal(
    out,
    `Claude Code, last 30 days · 3 sessions · $2.97 at API list prices · 20.1% prompt-cache hit rate\nCache rebuilt after 60+ idle minutes: 3 times · $2.04 extra · 68.8% of the cost\nMeasured with ctxra audit. Totals only; logs stay on this computer.\ngithub.com/ctxra/ctxra\n`,
  );
  const [first, second, third, link, ...rest] = out.trimEnd().split('\n');
  assert.deepEqual([first.includes('/'), second.includes('/'), third.includes('/')], [false, false, false]);
  assert.equal(link, 'github.com/ctxra/ctxra');
  assert.equal(rest.length, 0);
  assert.doesNotMatch(out, /secret plan|private|"s1"|work-a|\.jsonl|\.claude/);
  assert.ok(!out.includes(CLAUDE_HOME) && !out.includes(dir));
  assert.match((await cli(dir, 'audit', '--help')).out, /--share/);
});

test('audit: a later run shows less only by the responses that left the 30-day window', async () => {
  const now = Date.parse('2026-12-30T01:00:00.000Z');
  const edge = now - 30 * 86_400_000;
  const row = (id: string, at: number, output: number): string =>
    JSON.stringify({ type: 'assistant', timestamp: new Date(at).toISOString(), sessionId: 's', message: { id, model: 'claude-opus-5-5', usage: { output_tokens: output } } });
  const home = tempDir();
  const project = path.join(home, 'projects', 'p');
  fs.mkdirSync(project, { recursive: true });
  // Every response is logged twice, and a resumed session has copied both with a later time.
  const log = (shift: number): string =>
    [row('old', edge + shift, 5_500), row('old', edge + shift, 5_500), row('new', now - 1000, 1), row('new', now - 1000 + shift, 425_227_000)].join('\n');
  fs.writeFileSync(path.join(project, 'a.jsonl'), log(0));
  fs.writeFileSync(path.join(project, 'b.jsonl'), log(500));

  const at = (time: number) => auditClaudeLogs(defaultConfig(), home, time);
  assert.deepEqual(at(now), at(now));
  assert.deepEqual([at(now).responses, at(now).costUsd.toFixed(2)], [2, '8504.65']);
  assert.deepEqual([at(now + 1).responses, at(now + 1).costUsd.toFixed(2)], [1, '8504.54']);

  const { out } = await cliWithEnv(tempDir(), { CLAUDE_CONFIG_DIR: home }, 'audit', '--share');
  assert.match(out, / · \$8,504\.65 at API list prices · /);
});

test('audit --share: says there is nothing to share without logs', async () => {
  const { code, out } = await cli(tempDir(), 'audit', '--share');
  assert.equal(code, 0);
  assert.equal(out, 'No Claude Code sessions from the last 30 days on this computer, so there is nothing to share yet.\n');
});

test('audit --share: refuses --json and --apply-caps', async () => {
  for (const other of ['json', 'apply-caps']) {
    const { code, out, err } = await cliWithEnv(tempDir(), { CLAUDE_CONFIG_DIR: CLAUDE_HOME }, 'audit', '--share', `--${other}`);
    assert.equal(code, 1);
    assert.equal(out, '');
    assert.match(err, new RegExp(`--share cannot be used with --${other}`));
  }
});

test('audit: explains itself when there is no log and no client', async () => {
  const { code, out } = await cli(tempDir(), 'audit');
  assert.equal(code, 0);
  assert.match(out, /Claude Code was not found on PATH · not connected/);
  assert.match(out, /No Claude Code sessions from the last 30 days/);
  assert.match(out, /Next: ctxra proxy/);
});

test('audit: tells where Claude Code sends its requests', async () => {
  const settings = async (text: string, env: Record<string, string> = {}): Promise<string> => {
    const dir = tempDir();
    fs.mkdirSync(path.join(dir, '.claude'));
    fs.writeFileSync(path.join(dir, '.claude', 'settings.json'), text);
    return JSON.parse((await cliWithEnv(dir, env, 'audit', '--json')).out).claude.baseUrl;
  };
  const url = (value: string): string => JSON.stringify({ env: { ANTHROPIC_BASE_URL: value } });
  assert.equal(await settings('{}'), 'default');
  assert.equal(await settings(url('http://localhost:8787/')), 'proxy');
  assert.equal(await settings(url('https://gateway.example')), 'other');
  assert.equal(await settings('{}', { ANTHROPIC_BASE_URL: 'https://gateway.example' }), 'other');
  assert.equal(await settings(url('http://127.0.0.1:8787'), { ANTHROPIC_BASE_URL: 'https://gateway.example' }), 'proxy');
  assert.equal(await settings('{ broken'), 'unreadable');
});

const PROXY_URL = 'http://127.0.0.1:8787';

/** A home folder with these Claude Code settings; null for no settings file. */
function claudeHome(settings: string | null): { dir: string; file: string; files: () => string[] } {
  const dir = tempDir();
  const file = path.join(dir, '.claude', 'settings.json');
  fs.mkdirSync(path.dirname(file));
  if (settings !== null) fs.writeFileSync(file, settings, { mode: 0o600 });
  return { dir, file, files: () => fs.readdirSync(path.dirname(file)).sort() };
}

test('connect and disconnect: the settings come back byte for byte, also when run twice', async () => {
  const original = '{\n\t"model": "opus", "env": {},\n\t"hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": "true"}]}]}\n}';
  const { dir, file, files } = claudeHome(original);
  const first = await cli(dir, 'connect', 'claude');
  assert.equal(first.code, 0);
  assert.match(first.out, /Undo: ctxra disconnect claude/);
  assert.doesNotMatch(first.out, /Warning/);
  const connected = fs.readFileSync(file, 'utf8');
  const { env, hooks, model } = JSON.parse(connected);
  assert.deepEqual([model, env, hooks.UserPromptSubmit.length], ['opus', { ANTHROPIC_BASE_URL: PROXY_URL }, 2]);
  assert.equal(files().length, 2); // the settings and one backup

  assert.match((await cli(dir, 'connect', 'claude')).out, /already connected/);
  assert.equal(fs.readFileSync(file, 'utf8'), connected);
  assert.equal(files().length, 2);

  assert.match((await cli(dir, 'disconnect', 'claude')).out, /is back to what it was/);
  assert.equal(fs.readFileSync(file, 'utf8'), original);
  assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  assert.deepEqual(files(), ['settings.json']);
  const again = await cli(dir, 'disconnect', 'claude');
  assert.deepEqual([again.code, fs.readFileSync(file, 'utf8')], [0, original]);
  assert.match(again.out, /not connected to Ctxra/);
});

test('disconnect: keeps what the user changed after connecting', async () => {
  const { dir, file, files } = claudeHome('{"model": "opus"}');
  await cli(dir, 'connect', 'claude');
  const settings = JSON.parse(fs.readFileSync(file, 'utf8'));
  settings.model = 'sonnet';
  settings.env.OTHER = '1';
  settings.hooks.UserPromptSubmit[0].hooks.push({ type: 'command', command: 'mine' });
  fs.writeFileSync(file, JSON.stringify(settings));
  assert.match((await cli(dir, 'disconnect', 'claude')).out, /changed after connecting[^]*still there/);
  assert.deepEqual(JSON.parse(fs.readFileSync(file, 'utf8')), {
    model: 'sonnet',
    env: { OTHER: '1' },
    hooks: { UserPromptSubmit: [{ hooks: [{ type: 'command', command: 'mine' }] }] },
  });
  assert.equal(files().length, 2);
});

test('connect: without a settings file, disconnect removes the one it made', async () => {
  const { dir, files } = claudeHome(null);
  assert.match((await cli(dir, 'connect', 'claude')).out, /Backup: none/);
  assert.deepEqual(files(), ['settings.json']);
  await cli(dir, 'disconnect', 'claude');
  assert.deepEqual(files(), []);
});

test('connect: changes nothing when that would not be safe', async () => {
  const cases: Array<[settings: string, env: Record<string, string>, reason: RegExp]> = [
    ['{"env": {"ANTHROPIC_BASE_URL": "https://gateway.example"}}', {}, /already points to another address/],
    ['{}', { ANTHROPIC_BASE_URL: 'https://gateway.example' }, /already points to another address/],
    ['{"env": {"CLAUDE_CODE_USE_BEDROCK": 1}}', {}, /CLAUDE_CODE_USE_BEDROCK is set/],
    ['{"disableAllHooks": true}', {}, /disableAllHooks/],
    ['{"hooks": []}', {}, /unexpected structure/],
    ['[]', {}, /unexpected structure/],
    ['{ broken', {}, /not valid JSON/],
    // The config file can come with a cloned project.
    ['{}', { CTXRA_HOST: 'proxy.example' }, /not an address of this computer/],
  ];
  for (const [settings, env, reason] of cases) {
    const { dir, file, files } = claudeHome(settings);
    const { code, err } = await cliWithEnv(dir, env, 'connect', 'claude');
    assert.equal(code, 1, settings);
    assert.match(err, /^Nothing was changed\. /);
    assert.match(err, reason);
    assert.equal(fs.readFileSync(file, 'utf8'), settings);
    assert.deepEqual(files(), ['settings.json']);
  }
  assert.equal((await cli(tempDir(), 'connect')).code, 1);
});

test('connect: a linked settings file stays a link', async () => {
  const { dir, file } = claudeHome(null);
  const real = path.join(dir, 'dotfiles.json');
  fs.writeFileSync(real, '{}');
  fs.symlinkSync(real, file);
  await cli(dir, 'connect', 'claude');
  assert.match(fs.readFileSync(real, 'utf8'), /ANTHROPIC_BASE_URL/);
  await cli(dir, 'disconnect', 'claude');
  assert.ok(fs.lstatSync(file).isSymbolicLink());
  assert.equal(fs.readFileSync(real, 'utf8'), '{}');
});

test('connect: the hook stops the prompt while the proxy is off', async () => {
  const { dir, file } = claudeHome('{}');
  await cliWithEnv(dir, { CTXRA_PORT: '9' }, 'connect', 'claude');
  const { command } = JSON.parse(fs.readFileSync(file, 'utf8')).hooks.UserPromptSubmit[0].hooks[0];
  const { stdout } = spawnSync('sh', ['-c', command], { encoding: 'utf8' });
  const { decision, reason } = JSON.parse(stdout);
  assert.equal(decision, 'block');
  assert.match(reason, /\(curl exit 7\)\. .*ctxra proxy\. .*ctxra disconnect claude/);
});

test('connect: the hook lets the prompt through when the proxy answers a moment later', async () => {
  const server = http.createServer((_, res) => res.end('{}'));
  const listen = (port: number): Promise<number> =>
    new Promise((resolve) => server.listen(port, '127.0.0.1', () => resolve((server.address() as AddressInfo).port)));
  const port = await listen(0);
  await new Promise((resolve) => server.close(resolve));
  const { dir, file } = claudeHome('{}');
  await cliWithEnv(dir, { CTXRA_PORT: String(port) }, 'connect', 'claude');
  const { command } = JSON.parse(fs.readFileSync(file, 'utf8')).hooks.UserPromptSubmit[0].hooks[0];
  const hook = spawn('sh', ['-c', command], { stdio: ['ignore', 'pipe', 'inherit'] });
  let out = '';
  hook.stdout.on('data', (chunk) => (out += chunk));
  setTimeout(() => void listen(port), 600);
  const [code] = await once(hook, 'close');
  server.close();
  assert.deepEqual([code, out], [0, '']);
});

test('connect: asks to disconnect first when an older version made the hook', async () => {
  const { dir, file } = claudeHome('{"model": "opus"}');
  await cli(dir, 'connect', 'claude');
  const old = fs.readFileSync(file, 'utf8').replace('-m 1 ', '-m 2 ');
  fs.writeFileSync(file, old);
  const { code, err } = await cli(dir, 'connect', 'claude');
  assert.equal(code, 1);
  assert.match(err, /by another version\. Run this first: ctxra disconnect claude/);
  assert.equal(fs.readFileSync(file, 'utf8'), old);
  await cli(dir, 'disconnect', 'claude');
  assert.equal(fs.readFileSync(file, 'utf8'), '{"model": "opus"}');
});

test('connect: warns first when the last 30 days were above the caps', async () => {
  const { dir } = claudeHome(null);
  fs.cpSync(path.join(CLAUDE_HOME, 'projects'), path.join(dir, '.claude', 'projects'), { recursive: true });
  const { out } = await cliWithEnv(dir, { CTXRA_DAILY_USD: '0.0001', CTXRA_MONTHLY_USD: '1' }, 'connect', 'claude');
  assert.match(out, /^Warning: the proxy stops requests above a cap\n  Your caps .*\n  You were above the daily cap on (\d+) of \1 days\.\n  Your last 30 days \(\$2\.97, .*\n  Suggested caps .*\n  To use them: ctxra audit --apply-caps\n/);
});

test('audit: suggests caps and raises them only when asked', async () => {
  const dir = tempDir();
  const config = path.join(dir, '.ctxra', 'config.json');
  const before = '{"budgets": {"dailyUsd": 1, "monthlyUsd": 400}, "note": "mine"}';
  fs.mkdirSync(path.dirname(config));
  fs.writeFileSync(config, before);
  const env = { CLAUDE_CONFIG_DIR: CLAUDE_HOME };

  const audit = await cliWithEnv(dir, env, 'audit');
  assert.match(audit.out, / {2}Suggested caps {3}day \$3\.00 or 2\.00M tokens · month \$400\.00 or 40\.00M tokens\n {2}To use them: ctxra audit --apply-caps\n\nNext: /);
  assert.equal(fs.readFileSync(config, 'utf8'), before);

  const applied = await cliWithEnv(dir, env, 'audit', '--apply-caps');
  assert.equal(applied.code, 0);
  assert.match(applied.out, /now {5}day \$3\.00 or/);
  assert.deepEqual(JSON.parse(fs.readFileSync(config, 'utf8')), { budgets: { dailyUsd: 3, monthlyUsd: 400 }, note: 'mine' });
  assert.match((await cliWithEnv(dir, env, 'audit', '--apply-caps')).out, /Nothing was changed/);

  const none = await cliWithEnv(tempDir(), { ...env, CTXRA_DAILY_USD: '1' }, 'audit', '--apply-caps');
  assert.equal(none.code, 1);
  assert.match(none.err, /Run "ctxra init" first/);
});
