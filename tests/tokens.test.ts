import assert from 'node:assert/strict';
import { test } from 'node:test';
import { canonicalJson, estimateTokens, sha256Hex, shortHash } from '../src/core/tokens.js';

test('estimateTokens: counts ASCII at ~4 chars per token', () => {
  assert.equal(estimateTokens(''), 0);
  assert.equal(estimateTokens('abcd'), 1);
  assert.equal(estimateTokens('abcde'), 2);
  assert.equal(estimateTokens('a'.repeat(400)), 100);
});

test('estimateTokens: counts non-ASCII at one token per character', () => {
  assert.equal(estimateTokens('가나다라'), 4);
  assert.equal(estimateTokens('한국어 텍스트'), 7); // 6 Hangul chars + 1 space
});

test('canonicalJson: sorts keys recursively and drops undefined', () => {
  const a = canonicalJson({ b: 1, a: { d: [3, { z: 1, y: 2 }], c: 'x' } });
  const b = canonicalJson({ a: { c: 'x', d: [3, { y: 2, z: 1 }] }, b: 1 });
  assert.equal(a, b);
  assert.equal(canonicalJson({ a: undefined, b: null }), '{"b":null}');
  assert.equal(canonicalJson({ a: Number.POSITIVE_INFINITY }), '{"a":null}');
});

test('sha256Hex / shortHash are stable', () => {
  const hash = sha256Hex('ctxra');
  assert.equal(hash.length, 64);
  assert.equal(hash, sha256Hex('ctxra'));
  assert.equal(shortHash(hash), hash.slice(0, 12));
  assert.equal(shortHash(hash, 6).length, 6);
});
