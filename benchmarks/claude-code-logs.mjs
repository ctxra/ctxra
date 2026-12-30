#!/usr/bin/env node
// Measures what real Claude Code sessions cost, from the session logs Claude Code
// keeps on this computer. Reads the folders you name, calls no API, and prints
// totals only: no prompt, file name, path or session id leaves this script.
//
//   npm run build
//   node benchmarks/claude-code-logs.mjs [--until 2026-12-30T00:00:00Z] [--json] ~/.claude/projects/<folder>...
import fs from 'node:fs';
import path from 'node:path';
import readline from 'node:readline';
import { parseArgs } from 'node:util';
import { canonicalJson, computeCostUsd, defaultConfig, estimateTokens, normalizeUsage, resolvePrice, sha256Hex } from '../dist/index.js';

const OVERSIZED_CHARS = [8_000, 20_000];
const MIN_DUPLICATE_CHARS = 200;
const CACHE_TTL_MS = 60 * 60_000; // the longest prompt-cache lifetime
const MIN_REWRITE_TOKENS = 2_000; // smaller gaps are ordinary cache-block rounding
const KINDS = ['input', 'output', 'cacheRead', 'cacheWrite'];

const { values, positionals } = parseArgs({
  allowPositionals: true,
  options: { until: { type: 'string' }, json: { type: 'boolean' } },
});
const until = values.until === undefined ? Number.POSITIVE_INFINITY : Date.parse(values.until);
if (positionals.length === 0 || Number.isNaN(until)) {
  console.error('Usage: node benchmarks/claude-code-logs.mjs [--until <ISO time>] [--json] <log folder>...');
  process.exit(1);
}

const config = defaultConfig();
const responses = new Map(); // message id -> one billed response (the log repeats it per content block)
const toolResults = new Set(); // tool call ids already counted (resumed sessions copy their history)
const sessionTexts = new Map(); // session -> hashes of the tool results it already sent
const timelines = []; // per log file: responses, new tool results and compactions, in order
const costStates = new Map(); // session -> the totals Claude Code reported itself
const tools = { results: 0, chars: 0, duplicateChars: 0, overChars: OVERSIZED_CHARS.map(() => 0), runsOf3: 0, runsOf5: 0 };

function logFiles(folder) {
  return fs
    .readdirSync(folder, { recursive: true, withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith('.jsonl'))
    .map((entry) => path.join(entry.parentPath ?? entry.path, entry.name));
}

function textOf(content) {
  if (typeof content === 'string') return content;
  if (!Array.isArray(content)) return '';
  return content.map((block) => (block?.type === 'text' ? String(block.text) : '')).join('');
}

function addResponse(row) {
  const { id, model, usage } = row.message;
  if (!usage || model === '<synthetic>') return;
  const known = responses.get(id);
  // Later copies of a response carry the final output count.
  if (known && (known.usage.output_tokens ?? 0) >= (usage.output_tokens ?? 0)) return;
  responses.set(id, {
    model,
    usage,
    at: known?.at ?? Date.parse(row.timestamp),
    session: known?.session ?? row.sessionId,
    subagent: known?.subagent ?? row.isSidechain === true,
  });
}

/** Counts one tool result; returns its text, or null when it was already counted. */
function addToolResult(row, block, calls, run) {
  if (toolResults.has(block.tool_use_id)) return null;
  toolResults.add(block.tool_use_id);
  const text = textOf(block.content);
  tools.results += 1;
  tools.chars += text.length;
  OVERSIZED_CHARS.forEach((limit, i) => (tools.overChars[i] += Math.max(0, text.length - limit)));

  const hash = sha256Hex(text);
  const seen = sessionTexts.get(row.sessionId) ?? new Set();
  sessionTexts.set(row.sessionId, seen);
  if (text.length >= MIN_DUPLICATE_CHARS && seen.has(hash)) tools.duplicateChars += text.length;
  seen.add(hash);

  // The loop guard's rule: the same call with the same result, several times in a row.
  const step = `${calls.get(block.tool_use_id)}:${hash}`;
  run.length = step === run.step ? run.length + 1 : 1;
  run.step = step;
  if (run.length === 3) tools.runsOf3 += 1;
  if (run.length === 5) tools.runsOf5 += 1;
  return text;
}

async function readLog(file) {
  const calls = new Map();
  const run = { step: '', length: 0 };
  const timeline = [];
  const inThisLog = new Set();
  timelines.push(timeline);
  for await (const line of readline.createInterface({ input: fs.createReadStream(file), crlfDelay: Infinity })) {
    let row;
    try {
      row = JSON.parse(line);
    } catch {
      continue;
    }
    if (row?.type === 'cost-state') costStates.set(row.sessionId, row.modelUsage ?? {});
    if (row?.type === 'system' && row.subtype === 'compact_boundary') timeline.push({ compacted: true });
    if (!row?.message || !(Date.parse(row.timestamp) <= until)) continue;
    const blocks = Array.isArray(row.message.content) ? row.message.content : [];
    if (row.type === 'assistant') {
      const { id } = row.message;
      const copied = responses.has(id) && !inThisLog.has(id); // already counted from another log
      addResponse(row);
      if (responses.has(id) && !inThisLog.has(id)) {
        inThisLog.add(id);
        timeline.push({ id, copied });
      }
      for (const b of blocks) if (b.type === 'tool_use') calls.set(b.id, sha256Hex(canonicalJson([b.name, b.input])));
    } else if (row.type === 'user') {
      const results = blocks.filter((b) => b.type === 'tool_result');
      if (results.length === 0) run.length = 0;
      for (const b of results) {
        const text = addToolResult(row, b, calls, run);
        if (text !== null) timeline.push({ text });
      }
    }
  }
}

const promptOf = (u) => u.inputTokens + u.cacheReadTokens + u.cacheCreationTokens;

/** What it cost to write context into the cache again because the session sat idle longer than the cache lives. */
function idleRewrites() {
  const found = { times: 0, tokens: 0, extraUsd: 0 };
  for (const timeline of timelines) {
    let previous = null;
    for (const { id, copied, compacted } of timeline) {
      if (compacted) previous = null; // a compacted context is new, not rewritten
      if (id === undefined) continue;
      const { model, usage, at } = responses.get(id);
      const u = normalizeUsage(usage);
      if (previous && !copied && at - previous.at > CACHE_TTL_MS) {
        const tokens = Math.min(u.cacheCreationTokens, Math.max(0, previous.prompt - u.cacheReadTokens));
        if (tokens >= MIN_REWRITE_TOKENS) {
          const { price } = resolvePrice(config, model);
          const none = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheCreationTokens: 0 };
          const written1h = (tokens * u.cacheCreation1hTokens) / u.cacheCreationTokens;
          found.times += 1;
          found.tokens += tokens;
          found.extraUsd +=
            computeCostUsd(price, { ...none, cacheCreationTokens: tokens, cacheCreation1hTokens: written1h }) -
            computeCostUsd(price, { ...none, cacheReadTokens: tokens });
        }
      }
      previous = { at, prompt: promptOf(u) };
    }
  }
  return found;
}

/**
 * Estimated cost of the tool-result text beyond `limit` characters: written to the
 * 1-hour cache once, then read by every later response until the next compaction.
 */
function oversizedCost(limit) {
  let usd = 0;
  for (const timeline of timelines) {
    let laterResponses = 0;
    let model = null;
    for (const event of [...timeline].reverse()) {
      if (event.compacted) laterResponses = 0;
      if (event.id !== undefined) {
        laterResponses += 1;
        model = responses.get(event.id).model;
      }
      if (event.text === undefined || event.text.length <= limit || laterResponses === 0) continue;
      const tokens = estimateTokens(event.text.slice(limit));
      const { price } = resolvePrice(config, model);
      usd += computeCostUsd(price, {
        inputTokens: 0,
        outputTokens: 0,
        cacheReadTokens: tokens * (laterResponses - 1),
        cacheCreationTokens: tokens,
        cacheCreation1hTokens: tokens,
      });
    }
  }
  return usd;
}

/** Compares our price table with the cost Claude Code reported for the same token counts. */
function checkPrices() {
  let compared = 0;
  let ours = 0;
  let theirs = 0;
  let worst = 0;
  for (const models of costStates.values()) {
    for (const [model, u] of Object.entries(models)) {
      const { price, estimated } = resolvePrice(config, model);
      // Totals hide which requests were over a long-context threshold, and older logs lack the 1-hour split.
      if (estimated || price.longContext || u.cacheCreationEphemeral1hInputTokens === undefined || u.webSearchRequests > 0) continue;
      if (!(u.costUSD > 0)) continue;
      const cost = computeCostUsd(price, {
        inputTokens: u.inputTokens,
        outputTokens: u.outputTokens,
        cacheReadTokens: u.cacheReadInputTokens,
        cacheCreationTokens: u.cacheCreationInputTokens,
        cacheCreation1hTokens: u.cacheCreationEphemeral1hInputTokens,
      });
      compared += 1;
      ours += cost;
      theirs += u.costUSD;
      worst = Math.max(worst, Math.abs(cost - u.costUSD) / u.costUSD);
    }
  }
  return { compared, ctxraUsd: ours, claudeCodeUsd: theirs, largestDifference: worst };
}

const files = positionals.flatMap(logFiles).sort();
for (const file of files) await readLog(file);

const report = {
  conditions: { logFiles: files.length, sessions: 0, responses: 0, firstDay: null, lastDay: null, responsesPerSession: { median: 0, max: 0 } },
  models: {},
  tokens: Object.fromEntries(KINDS.map((k) => [k, 0])),
  costUsd: { total: 0, ...Object.fromEntries(KINDS.map((k) => [k, 0])) },
  subagentCostUsd: 0,
  cacheHitRatio: 0,
  cacheWrite1hShare: 0,
  toolResults: {},
  idleRewrites: idleRewrites(),
  priceCheck: checkPrices(),
};
const perSession = new Map();
let written1h = 0;
let first = Infinity;
let last = -Infinity;
for (const { model, usage, at, session, subagent } of responses.values()) {
  const u = normalizeUsage(usage);
  const { price, estimated } = resolvePrice(config, model);
  const none = { inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheCreationTokens: 0, cacheCreation1hTokens: 0 };
  const total = computeCostUsd(price, u);
  // Rates depend on the prompt size, so split by kind with the rates this whole request got.
  const prompt = promptOf(u);
  const flat = price.longContext && prompt > price.longContext.overPromptTokens ? price.longContext : { ...price, longContext: undefined };
  const parts = {
    input: computeCostUsd(flat, { ...none, inputTokens: u.inputTokens }),
    output: computeCostUsd(flat, { ...none, outputTokens: u.outputTokens }),
    cacheRead: computeCostUsd(flat, { ...none, cacheReadTokens: u.cacheReadTokens }),
    cacheWrite: computeCostUsd(flat, { ...none, cacheCreationTokens: u.cacheCreationTokens, cacheCreation1hTokens: u.cacheCreation1hTokens }),
  };
  report.tokens.input += u.inputTokens;
  report.tokens.output += u.outputTokens;
  report.tokens.cacheRead += u.cacheReadTokens;
  report.tokens.cacheWrite += u.cacheCreationTokens;
  written1h += u.cacheCreation1hTokens;
  for (const kind of KINDS) report.costUsd[kind] += parts[kind];
  report.costUsd.total += total;
  if (subagent) report.subagentCostUsd += total;
  const row = (report.models[model] ??= { responses: 0, costUsd: 0, defaultPrice: estimated });
  row.responses += 1;
  row.costUsd += total;
  perSession.set(session, (perSession.get(session) ?? 0) + 1);
  first = Math.min(first, at);
  last = Math.max(last, at);
}
if (responses.size === 0) {
  console.error('No Claude Code responses found in these folders.');
  process.exit(1);
}
const counts = [...perSession.values()].sort((a, b) => a - b);
Object.assign(report.conditions, {
  sessions: counts.length,
  responses: responses.size,
  firstDay: new Date(first).toISOString().slice(0, 10),
  lastDay: new Date(last).toISOString().slice(0, 10),
  responsesPerSession: { median: counts[Math.floor(counts.length / 2)], max: counts.at(-1) },
});
const { input, cacheRead, cacheWrite } = report.tokens;
report.cacheHitRatio = cacheRead / Math.max(1, input + cacheRead + cacheWrite);
report.cacheWrite1hShare = written1h / Math.max(1, cacheWrite);
const share = (chars) => chars / Math.max(1, tools.chars);
report.toolResults = {
  count: tools.results,
  chars: tools.chars,
  resentIdenticalShare: share(tools.duplicateChars),
  oversizedShare: Object.fromEntries(OVERSIZED_CHARS.map((limit, i) => [limit, share(tools.overChars[i])])),
  oversizedCostUsdEst: Object.fromEntries(OVERSIZED_CHARS.map((limit) => [limit, oversizedCost(limit)])),
  sameStepInARow: { atLeast3: tools.runsOf3, atLeast5: tools.runsOf5 },
};

if (values.json) {
  console.log(JSON.stringify(report, null, 2));
} else {
  const n = (value) => Math.round(value).toLocaleString('en-US');
  const usd = (value) => `$${value.toLocaleString('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
  const pct = (value, digits = 1) => `${(value * 100).toFixed(digits)}%`;
  const c = report.conditions;
  const table = (head, rows) => [`| ${head.join(' | ')} |`, `|${' --- |'.repeat(head.length)}`, ...rows.map((r) => `| ${r.join(' | ')} |`), ''].join('\n');
  const label = { input: 'Uncached input', output: 'Output', cacheRead: 'Cache read', cacheWrite: 'Cache write' };
  console.log(
    [
      table(
        ['Condition', 'Value'],
        [
          ['Period', `${c.firstDay} to ${c.lastDay} (UTC)`],
          ['Sessions / responses', `${n(c.sessions)} / ${n(c.responses)}`],
          ['Responses per session', `median ${n(c.responsesPerSession.median)}, max ${n(c.responsesPerSession.max)}`],
        ],
      ),
      table(
        ['Model', 'Responses', 'Cost at API rates'],
        Object.entries(report.models)
          .sort((a, b) => b[1].costUsd - a[1].costUsd)
          .map(([model, row]) => [`${model}${row.defaultPrice ? ' (default price)' : ''}`, n(row.responses), usd(row.costUsd)]),
      ),
      table(
        ['Kind', 'Tokens', 'Cost at API rates', 'Share of cost'],
        [
          ...KINDS.map((k) => [label[k], n(report.tokens[k]), usd(report.costUsd[k]), pct(report.costUsd[k] / report.costUsd.total)]),
          ['**Total**', n(KINDS.reduce((sum, k) => sum + report.tokens[k], 0)), usd(report.costUsd.total), '100%'],
        ],
      ),
      table(
        ['Measure', 'Value'],
        [
          ['Prompt-cache hit ratio', pct(report.cacheHitRatio)],
          ['Cache writes with the 1-hour TTL', pct(report.cacheWrite1hShare)],
          ['Cost of subagents', `${usd(report.subagentCostUsd)} (${pct(report.subagentCostUsd / report.costUsd.total)})`],
          [
            'Context written to the cache again after 60+ idle minutes',
            `${n(report.idleRewrites.times)} times, ${usd(report.idleRewrites.extraUsd)} more than reading it (${pct(report.idleRewrites.extraUsd / report.costUsd.total)})`,
          ],
          ['Tool results', `${n(tools.results)} (${n(tools.chars)} characters of text)`],
          ['Identical tool results sent again in the same session', pct(report.toolResults.resentIdenticalShare, 2)],
          ...OVERSIZED_CHARS.map((limit) => [`Tool-result text beyond ${n(limit)} characters per result`,
            `${pct(report.toolResults.oversizedShare[limit])} of the text, about ${usd(report.toolResults.oversizedCostUsdEst[limit])} (${pct(report.toolResults.oversizedCostUsdEst[limit] / report.costUsd.total)})`,
          ]),
          ['Same call with the same result in a row: 3+ / 5+ times', `${tools.runsOf3} / ${tools.runsOf5}`],
          [
            'Price check against the cost Claude Code reported',
            report.priceCheck.compared === 0
              ? 'no data'
              : `${report.priceCheck.compared} totals, ${usd(report.priceCheck.ctxraUsd)} vs ${usd(report.priceCheck.claudeCodeUsd)}, largest difference ${pct(report.priceCheck.largestDifference, 3)}`,
          ],
        ],
      ),
    ].join('\n'),
  );
}
