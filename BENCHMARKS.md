# Benchmarks

Every number here was measured. Each section says what was measured, under which conditions, and how to repeat it.

## Baseline: what real Claude Code sessions cost

This is spend **without** any saving from Ctxra. The proxy forwards requests unchanged today, so running these sessions through it would cost the same. Later features are compared with this baseline.

**What was measured:** the Claude Code session logs of one developer's personal projects, read on 2026-12-30. Only totals left the computer. The logs are private, so you cannot repeat these exact numbers, but you can run the same script on your own logs:

```bash
npm install && npm run build
node bench/claude-code-logs.mjs --until 2026-12-30T12:00:00Z ~/.claude/projects/<folder>...
```

The same logs and the same `--until` always give the same numbers. The script calls no API and prints totals only.

| Condition | Value |
| --- | --- |
| Period | 2026-11-29 to 2026-12-30 (UTC) |
| Sessions / responses | 175 / 10,147 |
| Responses per session | median 14, max 2,007 |

| Model | Responses | Cost at API rates |
| --- | --- | --- |
| claude-opus-5-5 | 7,915 | $884.64 |
| claude-opus-5-6 | 952 | $175.60 |
| claude-fable-5-1 | 614 | $112.52 |
| claude-fable-5-2 | 319 | $68.87 |
| claude-sonnet-5-5 | 265 | $6.81 |
| claude-haiku-5-5 | 77 | $0.46 |
| claude-sonnet-5-6 | 5 | $0.09 |

| Kind | Tokens | Cost at API rates | Share of cost |
| --- | --- | --- | --- |
| Uncached input | 37,250 | $0.26 | 0.0% |
| Output | 11,062,192 | $245.09 | 19.6% |
| Cache read | 2,586,544,664 | $520.74 | 41.7% |
| Cache write | 55,883,658 | $482.92 | 38.7% |
| **Total** | 2,653,527,764 | $1,249.00 | 100% |

| Measure | Value |
| --- | --- |
| Prompt-cache hit ratio | 97.9% |
| Cache writes with the 1-hour TTL | 97.7% |
| Cost of subagents | $0.46 (0.0%) |
| Context written to the cache again after 60+ idle minutes | 59 times, $146.99 more than reading it (11.8%) |
| Tool results | 11,775 (26,047,761 characters of text) |
| Identical tool results sent again in the same session | 0.05% |
| Tool-result text beyond 8,000 characters per result | 26.6% of the text, about $29.27 (2.3%) |
| Tool-result text beyond 20,000 characters per result | 5.1% of the text, about $3.35 (0.3%) |
| Same call with the same result in a row: 3+ / 5+ times | 0 / 0 |
| Price check against the cost Claude Code reported | 175 totals, $1,337.62 vs $1,337.62, largest difference 0.000% |

### What it shows

- **Prompt caching already works well** (97.9% hits). Sending the same tool result twice is rare (0.05%), so removing duplicates would save almost nothing here.
- **The largest avoidable cost is coming back late.** Continuing a session after more than an hour of idle time writes the whole context to the cache again: 11.8% of the spend, in 59 moments.
- **Trimming tool results over 8,000 characters could save at most about 2.3%**, before counting any harm to the agent's work.
- **No tool-call loop appeared in these logs,** so the loop guard would not have saved anything here.

### How to read the numbers

- **One developer, mostly one model.** Do not generalize the shares to other people or teams.
- **Costs are API list prices** of 2026-12-30, not an invoice. A subscription is billed differently.
- **The price check** recomputes the per-model totals that Claude Code stores in its logs. Those totals cover a different set of requests than the tables above, so only the prices are compared, not the sums. Models with a long-context price are left out, because a total does not show which requests were over the limit.
- **The idle cost** is the price of writing the old context again minus the price of reading it from the cache. It is an upper limit: avoiding it by compacting or handing off has a cost of its own.
- **The cost of long tool results is an estimate.** Text is converted to tokens with Ctxra's approximation (about 4 ASCII characters or 1 other character per token), written to the cache once and read by every later response until the next compaction.
- Logs that Claude Code has already deleted are missing.

## Proxy overhead

See [`engine/README.md`](engine/README.md#benchmarks).
