import fs from 'node:fs';
import path from 'node:path';
import { createHandoffPacket, type FailedAttempt, type HandoffInput, type TouchedFile } from './handoff.js';
import { canonicalJson, isRecord } from './tokens.js';

/**
 * What a Claude Code session log says about where the work stands. Every field is
 * copied from the log; nothing is summarized or guessed, and no model is called.
 */
export interface SessionDraft {
  project?: string;
  /** The session's title, or its first request. */
  goal: string;
  lastRequest: string;
  /** The last thing the agent wrote. */
  lastReply?: string;
  /** Files changed with the edit tools, latest first. Shell commands can change files the log does not name. */
  touchedFiles: TouchedFile[];
  /** Tool calls that failed and did not succeed later, latest first. */
  failedAttempts: FailedAttempt[];
  /** Shell commands whose last run succeeded, latest first. */
  recentCommands: string[];
}

/** The folder Claude Code keeps the logs of `cwd` in. */
export function claudeProjectDir(configDir: string, cwd: string): string {
  return path.join(configDir, 'projects', cwd.replace(/[^A-Za-z0-9]/g, '-'));
}

/** Finds a session by id in any project, or the newest one of `cwd` for `latest`. A path to a log works too. */
export function findClaudeLog(session: string, configDir: string, cwd: string): string | null {
  if (session.endsWith('.jsonl')) {
    const file = path.resolve(cwd, session);
    return fs.existsSync(file) ? file : null;
  }
  if (session === 'latest') {
    const dir = claudeProjectDir(configDir, cwd);
    if (!fs.existsSync(dir)) return null;
    const logs = fs.readdirSync(dir).filter((name) => name.endsWith('.jsonl')).map((name) => path.join(dir, name));
    const newest = logs.map((file) => ({ file, at: fs.statSync(file).mtimeMs })).sort((a, b) => b.at - a.at)[0];
    return newest?.file ?? null;
  }
  const projects = path.join(configDir, 'projects');
  if (!/^[A-Za-z0-9-]+$/.test(session) || !fs.existsSync(projects)) return null;
  for (const project of fs.readdirSync(projects).sort()) {
    const file = path.join(projects, project, `${session}.jsonl`);
    if (fs.existsSync(file)) return file;
  }
  return null;
}

function textOf(content: unknown): string {
  if (typeof content === 'string') return content;
  if (!Array.isArray(content)) return '';
  const texts = content.filter((block) => isRecord(block) && block.type === 'text' && typeof block.text === 'string');
  return texts.map((block) => block.text).join('\n');
}

/** What the user typed. Commands, notifications and interruptions are written as user rows too. */
function requestOf(row: Record<string, unknown>, content: unknown): string {
  if (row.isMeta === true || row.isCompactSummary === true) return '';
  const text = textOf(content).trim();
  return text.startsWith('<') || text.startsWith('[Request interrupted') ? '' : text;
}

const times = (count: number): string => (count === 1 ? 'once' : `${count} times`);

export function readClaudeLog(log: string): SessionDraft | null {
  let cwd = '';
  let title = '';
  let firstRequest = '';
  let lastRequest = '';
  let lastReply = '';
  const calls = new Map<string, { name: string; input: Record<string, unknown> }>();
  const files = new Map<string, { written: boolean; edits: number }>();
  const failures = new Map<string, FailedAttempt>();
  const commands = new Set<string>();

  for (const line of log.split('\n')) {
    let row: unknown;
    try {
      row = JSON.parse(line);
    } catch {
      continue; // an empty or torn line
    }
    if (!isRecord(row) || row.isSidechain === true) continue;
    if (cwd === '' && typeof row.cwd === 'string') cwd = row.cwd;
    if (row.type === 'ai-title' && typeof row.aiTitle === 'string') title = row.aiTitle;
    if (!isRecord(row.message)) continue;
    const { content, model } = row.message;
    const blocks = Array.isArray(content) ? content.filter(isRecord) : [];

    if (row.type === 'assistant' && model !== '<synthetic>') {
      lastReply = textOf(content).trim() || lastReply;
      for (const block of blocks) {
        if (block.type !== 'tool_use' || typeof block.id !== 'string') continue;
        calls.set(block.id, { name: String(block.name), input: isRecord(block.input) ? block.input : {} });
      }
    }
    if (row.type !== 'user') continue;
    const request = requestOf(row, content);
    if (request !== '') {
      firstRequest = firstRequest || request;
      lastRequest = request;
    }
    for (const block of blocks) {
      const call = block.type === 'tool_result' ? calls.get(String(block.tool_use_id)) : undefined;
      if (!call) continue;
      const key = canonicalJson([call.name, call.input]);
      failures.delete(key);
      const command = call.name === 'Bash' && typeof call.input.command === 'string' ? call.input.command : undefined;
      if (command !== undefined) commands.delete(command);
      if (block.is_error === true) {
        if (row.toolDenialKind !== undefined) continue; // the user said no; nothing failed
        const what = [call.input.command, call.input.file_path, call.input.pattern, call.input.url].find((v) => typeof v === 'string');
        const error = textOf(block.content).replace(/<\/?tool_use_error>/g, '').trim();
        failures.set(key, { attempt: what === undefined ? call.name : `${call.name}: ${what}`, ...(error === '' ? {} : { error }) });
        continue;
      }
      if (command !== undefined) commands.add(command); // latest last
      const file = call.input.file_path ?? call.input.notebook_path;
      if (typeof file !== 'string' || !['Write', 'Edit', 'MultiEdit', 'NotebookEdit'].includes(call.name)) continue;
      const seen = files.get(file) ?? { written: false, edits: 0 };
      if (call.name === 'Write') seen.written = true;
      else seen.edits += 1;
      files.delete(file); // latest last
      files.set(file, seen);
    }
  }
  if (lastRequest === '') return null;

  const draft: SessionDraft = {
    goal: title || firstRequest,
    lastRequest,
    touchedFiles: [...files].reverse().map(([file, { written, edits }]) => ({
      path: cwd !== '' && file.startsWith(`${cwd}/`) ? file.slice(cwd.length + 1) : file,
      change: [written ? 'written' : '', edits > 0 ? `edited ${times(edits)}` : ''].filter(Boolean).join(', '),
    })),
    failedAttempts: [...failures.values()].reverse(),
    recentCommands: [...commands].reverse(),
  };
  const project = cwd.split('/').pop();
  if (project) draft.project = project;
  if (lastReply !== '') draft.lastReply = lastReply;
  return draft;
}

function clip(text: string, max: number): string {
  const chars = Array.from(text.replace(/\s+/g, ' ').trim());
  return chars.length <= max ? chars.join('') : `${chars.slice(0, max).join('')}…`;
}

/**
 * Shortens a draft until its packet fits the token budget. Mask secrets first: a key
 * that was cut in half no longer looks like a key.
 */
export function fitSessionDraft(draft: SessionDraft, base: Pick<HandoffInput, 'from' | 'to' | 'tokenBudget'> = {}): HandoffInput {
  let input: HandoffInput = { goal: draft.goal };
  for (const share of [1, 0.5, 0.25, 0.1]) {
    const files = draft.touchedFiles.slice(0, 40 * share);
    const omitted = draft.touchedFiles.length - files.length;
    const nextSteps = [`Continue from the last request: ${clip(draft.lastRequest, 1200 * share)}`];
    if (draft.lastReply !== undefined) {
      nextSteps.push(`The last session stopped here, in its own words: ${clip(draft.lastReply, 2000 * share)}`);
    }
    if (draft.recentCommands.length > 0) {
      const shown = draft.recentCommands.slice(0, Math.ceil(5 * share)).map((command) => `\`${clip(command, 120)}\``);
      nextSteps.push(`Commands that worked last, latest first: ${shown.join(', ')}`);
    }
    nextSteps.push(
      `Check \`git status\` first: ${omitted > 0 ? `${omitted} more edited files and ` : ''}files changed by shell commands are not listed here.`,
    );
    input = {
      ...base,
      goal: clip(draft.goal, 400 * share),
      project: draft.project,
      touchedFiles: files,
      failedAttempts: draft.failedAttempts.slice(0, Math.ceil(5 * share)).map(({ attempt, error }) => ({
        attempt: clip(attempt, 160),
        ...(error === undefined ? {} : { error: clip(error, 200) }),
      })),
      nextSteps,
    };
    if (createHandoffPacket(input).tokenBudget.remaining >= 0) break;
  }
  return input;
}
