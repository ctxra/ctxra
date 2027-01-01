import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import {
  defaultConfig,
  defaultConfigPath,
  loadConfig,
  mergeConfig,
  resolvePrice,
} from '../src/core/config.js';

function tempDir(): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), 'ctxra-config-'));
}

test('defaultConfig: sane local defaults and a default price row', () => {
  const config = defaultConfig();
  assert.equal(config.proxy.host, '127.0.0.1');
  assert.equal(config.proxy.port, 8787);
  assert.equal(config.proxy.upstreamUrl, 'https://api.anthropic.com');
  assert.ok(config.budgets.dailyTokens > 0);
  assert.ok(config.budgets.monthlyTokens > config.budgets.dailyTokens);
  assert.ok(config.budgets.monthlyUsd > config.budgets.dailyUsd);
  assert.equal(config.loopGuard.enabled, true);
  assert.ok(config.loopGuard.blockThreshold > config.loopGuard.repeatThreshold);
  assert.ok(config.prices.default);
  assert.ok(config.prices['claude-sonnet-4-5']);
});

test('loadConfig: missing file falls back to defaults', () => {
  const dir = tempDir();
  const loaded = loadConfig({ cwd: dir, env: {} });
  assert.equal(loaded.fileExists, false);
  assert.equal(loaded.configPath, defaultConfigPath(dir));
  assert.equal(loaded.config.proxy.port, 8787);
});

test('loadConfig: file values override defaults and env overrides the file', () => {
  const dir = tempDir();
  fs.mkdirSync(path.join(dir, '.ctxra'), { recursive: true });
  fs.writeFileSync(
    path.join(dir, '.ctxra', 'config.json'),
    JSON.stringify({
      proxy: { port: 9100, upstreamUrl: 'https://api.openai.com/' },
      budgets: { dailyUsd: 1.5, warnRatio: 0.5 },
    }),
  );

  const fromFile = loadConfig({ cwd: dir, env: {} });
  assert.equal(fromFile.fileExists, true);
  assert.equal(fromFile.config.proxy.port, 9100);
  assert.equal(fromFile.config.proxy.upstreamUrl, 'https://api.openai.com');
  assert.equal(fromFile.config.budgets.dailyUsd, 1.5);
  // untouched fields keep defaults
  assert.equal(fromFile.config.proxy.host, '127.0.0.1');

  const fromEnv = loadConfig({ cwd: dir, env: { CTXRA_PORT: '9200', CTXRA_DAILY_USD: '2.25' } });
  assert.equal(fromEnv.config.proxy.port, 9200);
  assert.equal(fromEnv.config.budgets.dailyUsd, 2.25);
  assert.equal(fromEnv.config.budgets.warnRatio, 0.5);
});

test('loadConfig: CLI overrides win over env and file', () => {
  const dir = tempDir();
  const loaded = loadConfig({
    cwd: dir,
    env: { CTXRA_DAILY_USD: '9' },
    overrides: { budgets: { dailyUsd: 3 }, proxy: { port: 0 } },
  });
  assert.equal(loaded.config.budgets.dailyUsd, 3);
  assert.equal(loaded.config.proxy.port, 0);
});

test('loadConfig: lists names it does not know', () => {
  const load = (config: unknown): string[] => {
    const dir = tempDir();
    fs.writeFileSync(path.join(dir, 'config.json'), JSON.stringify(config));
    return loadConfig({ cwd: dir, configPath: 'config.json', env: {} }).unknownSettings;
  };
  assert.deepEqual(load(defaultConfig()), [], 'what `ctxra init` writes is known');
  assert.deepEqual(
    load({
      budgets: { dailyUSD: 1, dailyUsd: 1 },
      loopguard: { enabled: false },
      constructor: 1,
      prices: { 'my-model': { input: 1, longContext: { over: 1, overPromptTokens: 5 } } },
    }),
    ['budgets.dailyUSD', 'loopguard', 'constructor', 'prices.my-model.input', 'prices.my-model.longContext.over'],
  );
});

test('loadConfig: invalid values are rejected with the field name', () => {
  const dir = tempDir();
  fs.mkdirSync(path.join(dir, '.ctxra'), { recursive: true });
  fs.writeFileSync(path.join(dir, '.ctxra', 'config.json'), JSON.stringify({ proxy: { port: 'eighty' } }));
  assert.throws(() => loadConfig({ cwd: dir, env: {} }), /proxy\.port/);

  fs.writeFileSync(path.join(dir, '.ctxra', 'config.json'), JSON.stringify({ proxy: { upstreamUrl: 'ftp://x' } }));
  assert.throws(() => loadConfig({ cwd: dir, env: {} }), /http or https/);

  fs.writeFileSync(path.join(dir, '.ctxra', 'config.json'), '{ not json');
  assert.throws(() => loadConfig({ cwd: dir, env: {} }), /Invalid JSON/);
});

test('mergeConfig: idleGuard fields are merged and checked', () => {
  const { idleGuard } = mergeConfig(defaultConfig(), { idleGuard: { pauseOnExpired: true, minExtraUsd: 2 } });
  assert.deepEqual(idleGuard, { enabled: true, warnAfterMinutes: 50, minExtraUsd: 2, pauseOnExpired: true, autoHandoff: false });
  assert.throws(() => mergeConfig(defaultConfig(), { idleGuard: { pauseOnExpired: 'yes' as never } }), /idleGuard\.pauseOnExpired must be a boolean/);
  assert.throws(() => mergeConfig(defaultConfig(), { idleGuard: { minExtraUsd: -1 } }), /idleGuard\.minExtraUsd/);
});

test('mergeConfig: block threshold is never below warn threshold', () => {
  const dir = tempDir();
  const loaded = loadConfig({
    cwd: dir,
    env: {},
    overrides: { loopGuard: { repeatThreshold: 6, blockThreshold: 2 } },
  });
  assert.equal(loaded.config.loopGuard.blockThreshold, 6);
});

test('mergeConfig: partial price rows inherit from the existing row', () => {
  const base = defaultConfig();
  const merged = mergeConfig(base, { prices: { 'my-model': { inputPerMTok: 1 } } });
  assert.equal(merged.prices['my-model']?.inputPerMTok, 1);
  assert.equal(merged.prices['my-model']?.outputPerMTok, base.prices.default?.outputPerMTok);
});

test('mergeConfig: longContext can be overridden, removed or added', () => {
  const merged = mergeConfig(defaultConfig(), {
    prices: {
      'claude-haiku-5-5': { longContext: { inputPerMTok: 0.4 } },
      'gpt-5.5': { longContext: null },
      'my-model': { inputPerMTok: 1, longContext: { overPromptTokens: 1000, outputPerMTok: 99 } },
    },
  });
  assert.equal(merged.prices['claude-haiku-5-5']?.longContext?.inputPerMTok, 0.4);
  assert.equal(merged.prices['claude-haiku-5-5']?.longContext?.overPromptTokens, 100_000);
  assert.equal(merged.prices['gpt-5.5']?.longContext, undefined);
  assert.equal(merged.prices['my-model']?.longContext?.inputPerMTok, 1);
  assert.equal(merged.prices['my-model']?.longContext?.outputPerMTok, 99);
  assert.throws(
    () => mergeConfig(defaultConfig(), { prices: { 'my-model': { longContext: { inputPerMTok: 1 } } } }),
    /longContext\.overPromptTokens/,
  );
});

test('resolvePrice: current models have their own row', () => {
  const config = defaultConfig();
  for (const model of ['claude-opus-5-6', 'claude-sonnet-5-6', 'claude-haiku-5-5', 'gpt-6.3-astra']) {
    assert.equal(resolvePrice(config, model).estimated, false, model);
  }
});

test('resolvePrice: exact, longest-prefix, and default fallback', () => {
  const config = defaultConfig();

  const exact = resolvePrice(config, 'claude-sonnet-4-5');
  assert.equal(exact.matched, 'claude-sonnet-4-5');
  assert.equal(exact.estimated, false);

  const dated = resolvePrice(config, 'claude-sonnet-4-5-20250929');
  assert.equal(dated.matched, 'claude-sonnet-4-5');
  assert.equal(dated.estimated, false);
  // longest prefix wins: claude-opus-4-5 beats claude-opus-4
  assert.equal(resolvePrice(config, 'claude-opus-4-5-20260101').matched, 'claude-opus-4-5');

  const unknown = resolvePrice(config, 'some-local-model');
  assert.equal(unknown.matched, 'default');
  assert.equal(unknown.estimated, true);
  assert.ok(unknown.price.inputPerMTok > 0);
});

test('secretGuard.mode is off by default and only takes known modes', () => {
  assert.equal(defaultConfig().secretGuard.mode, 'off');
  assert.equal(mergeConfig(defaultConfig(), { secretGuard: { mode: 'warn' } }).secretGuard.mode, 'warn');
  assert.throws(() => mergeConfig(defaultConfig(), { secretGuard: { mode: 'on' as never } }), /secretGuard\.mode must be/);
});
