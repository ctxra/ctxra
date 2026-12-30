# Benchmarks

Every number here was measured. Each section says what was measured, under which conditions, and how to repeat it.

## Before and after: replaying sessions through the proxy

`benchmarks/run_replay.py` sends every request of a session twice to a local stand-in provider: directly, and through `ctxra proxy`. No API is called. The script stops with an error if the proxy changes a response or meters a different cost than the provider served.

### 5 real Claude Code session(s)

| Condition | Value |
| --- | --- |
| Token numbers | recorded by the provider |
| Models | claude-opus-5-5, claude-opus-5-6 |
| User turns / requests | 47 / 820 |
| Request size | median 279 KB, max 607 KB |
| Date | 2026-12-30 |
| Hardware | Apple M5, 10 cores, macOS 26.6 |

|  | Direct | Through Ctxra |
| --- | --- | --- |
| Requests sent to the provider | 820 | 820 |
| Uncached input tokens | 1,646 | 1,646 |
| Cache-write tokens | 3,255,086 | 3,255,086 |
| Cache-read tokens | 174,106,380 | 174,106,380 |
| Output tokens | 766,626 | 766,626 |
| Cost at API list prices | $76.20 | $76.20 |

| Guard | Count |
| --- | --- |
| Requests identical to an earlier one | 0 |
| Warned | 1 |
| Blocked by the loop guard | 0 |
| Later steps of the stopped turn that were never sent | 0 |

| Latency (2460 pairs, 3 passes) | p50 | p95 | p99 |
| --- | --- | --- | --- |
| Direct | 0.15 ms | 0.24 ms | 0.37 ms |
| Through Ctxra | 2.26 ms | 4.86 ms | 6.35 ms |
| **Added by Ctxra** | 2.10 ms | 4.64 ms | 5.79 ms |

**On these real sessions Ctxra saved nothing: $76.20 before and after.** The proxy forwards requests unchanged and only stops loops, and these sessions had none. What it adds is visibility, caps and about 2 ms per request.

The five sessions are the most recent ones with 100 to 300 responses from one developer's personal projects, chosen by that rule before measuring. The logs stay private. Replay your own (1 to 5 files):

```bash
cargo build --release --manifest-path engine/Cargo.toml
python3 benchmarks/run_replay.py --claude-log ~/.claude/projects/<folder>/<session>.jsonl
```

All text from the logs is replaced by filler of the same length before anything is sent, so prompts, code and secrets never leave the script.

### Scripted session

| Condition | Value |
| --- | --- |
| Token numbers | **simulated** from text sizes, not measured |
| Models | claude-opus-5-5 |
| User turns / requests | 5 / 33 |
| Request size | median 96 KB, max 112 KB |
| Date | 2026-12-30 |
| Hardware | Apple M5, 10 cores, macOS 26.6 |

|  | Direct | Through Ctxra |
| --- | --- | --- |
| Requests sent to the provider | 33 | 22 |
| Uncached input tokens | 0 | 0 |
| Cache-write tokens | 28,692 | 25,777 |
| Cache-read tokens | 700,228 | 405,186 |
| Output tokens | 2,350 | 1,975 |
| Cost at API list prices | $0.4166 | $0.3268 |

| Guard | Count |
| --- | --- |
| Requests identical to an earlier one | 2 |
| Warned | 4 |
| Blocked by the loop guard | 1 |
| Later steps of the stopped turn that were never sent | 10 |

| Latency (66 pairs, 3 passes) | p50 | p95 | p99 |
| --- | --- | --- | --- |
| Direct | 0.14 ms | 0.29 ms | 0.31 ms |
| Through Ctxra | 0.82 ms | 1.17 ms | 1.19 ms |
| **Added by Ctxra** | 0.67 ms | 0.90 ms | 0.96 ms |

**The cost difference in the scripted session is not a savings claim.** The script contains an agent that repeats one failing call 15 times. Ctxra stops it at the fifth identical result, so the difference depends only on how long the script lets the loop run. It shows that the guard works while re-running tests, retrying after an error and editing several files are not blocked.

```bash
python3 benchmarks/run_replay.py
```

### Limits of the replay

- The system prompt and tool definitions are not in Claude Code's logs, so real requests are larger than the replayed ones.
- Subagent requests and failed requests are left out of the log replay.
- Requests run back to back. Real sessions spread over hours, so the loop guard's 10-minute window sees more repeats here than in real use.
- When the guard blocks a request, the replay assumes the agent stops until the next user prompt.
- Latency is measured on one computer over loopback with an instant provider. It shows what the proxy adds, not what you wait for a model.
- OpenAI session logs are not supported yet.

## Baseline: what real Claude Code sessions cost

This is spend **without** any saving from Ctxra. The proxy forwards requests unchanged today, so running these sessions through it would cost the same. Later features are compared with this baseline.

**What was measured:** the Claude Code session logs of one developer's personal projects, read on 2026-12-30. Only totals left the computer. The logs are private, so you cannot repeat these exact numbers, but you can run the same script on your own logs:

```bash
npm install && npm run build
node benchmarks/claude-code-logs.mjs --until 2026-12-30T12:00:00Z ~/.claude/projects/<folder>...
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
| Idle time before those rewrites | median 250 minutes |
| Requests that came back after 50 to 60 idle minutes | 3 |
| Tool results | 11,775 (26,047,761 characters of text) |
| Identical tool results sent again in the same session | 0.05% |
| Tool-result text beyond 8,000 characters per result | 26.6% of the text, about $29.27 (2.3%) |
| Tool-result text beyond 20,000 characters per result | 5.1% of the text, about $3.35 (0.3%) |
| Same call with the same result in a row: 3+ / 5+ times | 0 / 0 |
| Price check against the cost Claude Code reported | 175 totals, $1,337.62 vs $1,337.62, largest difference 0.000% |

| Simulated handoff at the 50 returns that cost $1+ extra | Cost | Against continuing |
| --- | --- | --- |
| Continue the old session (what happened) | $145.65 |  |
| Handoff written by the model before the cache expired | $26.65 | saves at most $118.99 (9.5% of all cost) |
| Handoff written without a model after coming back | $20.75 | saves at most $124.90 (10.0% of all cost) |
| Handoff written by the model after coming back | $168.63 | loses $22.99 |

Assumed: a 2,000-token packet and a new session that starts with 44,307 tokens (the median in these logs). Files the new session reads again are not counted.

### What it shows

- **Prompt caching already works well** (97.9% hits). Sending the same tool result twice is rare (0.05%), so removing duplicates would save almost nothing here.
- **The largest avoidable cost is coming back late.** Continuing a session after more than an hour of idle time writes the whole context to the cache again: 11.8% of the spend, in 59 moments.
- **A warning just before the cache expires would rarely be seen.** Only 3 requests came after 50 to 60 idle minutes; people came back after a median of 250 minutes.
- **After the cache is gone, asking the model for a handoff costs more than continuing,** because that request writes the old context again first. The packet has to be made without a model.
- **Trimming tool results over 8,000 characters could save at most about 2.3%**, before counting any harm to the agent's work.
- **No tool-call loop appeared in these logs,** so the loop guard would not have saved anything here.

### How to read the numbers

- **One developer, mostly one model.** Do not generalize the shares to other people or teams.
- **Costs are API list prices** of 2026-12-30, not an invoice. A subscription is billed differently.
- **The price check** recomputes the per-model totals that Claude Code stores in its logs. Those totals cover a different set of requests than the tables above, so only the prices are compared, not the sums. Models with a long-context price are left out, because a total does not show which requests were over the limit.
- **The idle cost** is the price of writing the old context again minus the price of reading it from the cache. It is an upper limit: avoiding it by compacting or handing off has a cost of its own.
- **The handoff simulation is not a measured saving.** No session was really handed off. If the new session spends more than about $2.50 on average ($124.90 / 50) to read files and find its way again, nothing is saved.
- **The cost of long tool results is an estimate.** Text is converted to tokens with Ctxra's approximation (about 4 ASCII characters or 1 other character per token), written to the cache once and read by every later response until the next compaction.
- Logs that Claude Code has already deleted are missing.

## Coming back late: continue, or `ctxra handoff auto` and a new session

The simulation above assumes the packet size and leaves out what a new session spends to find its way. This comparison fills both gaps as far as the logs allow, for the same 50 returns:

```bash
cargo build --release --manifest-path engine/Cargo.toml
python3 benchmarks/run_replay.py --until 2026-12-30T12:00:00Z --handoff ~/.claude/projects/<folder>...
```

| Condition | Value |
| --- | --- |
| Returns after 60+ idle minutes that cost $1+ extra | 50 |
| Model calls to write the packets | 0 |
| Packet size, really written from each log | median 1,514 tokens, max 1,990 |
| First request of a new session in these logs | median 44,148 tokens |
| New sessions with 10+ requests, used for the warm-up cost | 91 |

|  | Cost at API list prices | Against continuing |
| --- | --- | --- |
| Continue: write the old context to the cache again (recorded) | $145.65 |  |
| New session: first request with the packet | $20.41 | $125.23 less |
| ... and a typical warm-up: requests 2 to 10 of a new session, median | $51.96 | $93.69 less |
| ... and an expensive warm-up, 75th percentile | $78.41 | $67.24 less |

- **Measured:** what continuing cost, and the size of the packet that `ctxra handoff auto` wrote from each log as it was at that moment, without calling a model.
- **Estimated:** the cost of the new session. None was really started. Its first request is the median first request of new sessions plus the packet, all written to the 1-hour cache.
- **The warm-up stands in for reading files again.** It charges the new session for requests 2 to 10 of real new sessions on top of the work itself. Those requests also did useful work, so this counts too much for a typical session, but a large task can need more than 10 requests to catch up.
- **Not counted:** later requests, which are cheaper in the new session because its context is smaller.
- **Not known:** whether the agent does equally good work from the packet. In these logs the edit tools named a changed file in only 40 of 175 sessions, because most changes went through shell commands. Decisions are never filled in.
- With the typical warm-up the difference is 7.5% of all cost in these logs, with the expensive one 5.4%. Treat it as an estimate, not a saving.

## Proxy overhead

See [`engine/README.md`](engine/README.md#benchmarks).
