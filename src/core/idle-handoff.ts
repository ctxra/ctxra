import fs from 'node:fs';
import { findClaudeLog, fitSessionDraft, readClaudeLog } from './claude-log.js';
import { createHandoffPacket, validateHandoffPacket, type HandoffPacket } from './handoff.js';
import type { HandoffStore } from './handoff-store.js';
import { createSecretGuard, redactDeep } from './secret-guard.js';
import { isRecord } from './tokens.js';

/** What the user typed last in a request, or an empty string. Claude Code adds blocks of its own, which start with a tag. */
export function typedRequestOf(body: unknown): string {
  const messages = isRecord(body) && Array.isArray(body.messages) ? (body.messages as unknown[]) : [];
  const last = messages[messages.length - 1];
  if (!isRecord(last) || last.role !== 'user') return '';
  const blocks: unknown[] = Array.isArray(last.content) ? last.content : [{ type: 'text', text: last.content }];
  const texts = blocks.map((block) => (isRecord(block) && block.type === 'text' && typeof block.text === 'string' ? block.text.trim() : ''));
  return texts.filter((text) => text !== '' && !text.startsWith('<')).join('\n');
}

/**
 * Saves a handoff packet drafted from a session's Claude Code log, like `ctxra handoff auto --session <id>`.
 * Calls no model and leaves the session alone. Returns null when its log is not on this computer.
 * `request` is what the user just typed: Claude Code writes it to the log a moment after sending it.
 */
export function draftIdleHandoff(sessionId: string, request: string, claudeDir: string, store: HandoffStore, now: number): HandoffPacket | null {
  // The id comes from a request header, so it must not become a path or the word `latest`.
  if (!/^[A-Za-z0-9-]+$/.test(sessionId) || sessionId === 'latest') return null;
  const file = findClaudeLog(sessionId, claudeDir, claudeDir);
  const draft = file === null ? null : readClaudeLog(fs.readFileSync(file, 'utf8'));
  if (draft === null) return null;
  if (request !== '') draft.lastRequest = request;
  // Mask before shortening: a key that was cut in half no longer looks like a key.
  const guard = createSecretGuard();
  const { value: masked } = redactDeep(draft, guard);
  guard.clear();
  const packet = createHandoffPacket(fitSessionDraft(masked), { now });
  const { valid, errors } = validateHandoffPacket(packet);
  if (!valid) throw new Error(errors.join('; '));
  store.save(packet);
  return packet;
}

/** One shell command that opens a new Claude Code session with a packet: the saved one, or one drafted on the spot. */
export function newSessionCommand(sessionId: string, saved?: { id: string; dataDir: string }): string {
  const packet = saved
    ? `show ${saved.id} --data-dir '${saved.dataDir.replace(/'/g, `'\\''`)}'`
    : `auto --session ${sessionId}`;
  return `claude "$(ctxra handoff ${packet})"`;
}
