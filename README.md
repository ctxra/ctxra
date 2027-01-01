<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-light.svg">
    <img alt="Ctxra" src="assets/logo-light.svg" width="380">
  </picture>
</p>

# Ctxra

**See what every coding-agent session costs, cap the spend, and stop runaway loops. One small program on your own computer.**

## Measured

| What | Result |
| --- | --- |
| Cost math against Claude Code's own numbers | 0.000% largest difference over 175 session totals |
| Delay added per request (820 real requests replayed) | 2.10 ms p50, 5.79 ms p99 |
| Tokens saved on those replayed sessions | None. Ctxra does not shrink requests yet; it meters, caps and stops loops |

Where the money went in the same 175 sessions ($1,249 at API list prices):

| Avoidable cost | Measured |
| --- | --- |
| Prompt cache written again after 60+ idle minutes | 59 times, $146.99, **11.8%** of the cost |
| Identical tool results sent again in a session | **0.05%** of tool-result text |

One developer's sessions on one computer, 2026-12-30, costs at API list prices. Conditions, limits and commands to repeat it: [`BENCHMARKS.md`](BENCHMARKS.md).

Measure your own sessions. Install Ctxra first (see [Install](#install)), then one command reads the Claude Code logs on your computer, calls no API and prints totals only:

```bash
ctxra audit
```

Or measure from a clone of this repository instead:

```bash
npm install && npm run build && node benchmarks/claude-code-logs.mjs ~/.claude/projects
```

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/ctxra/ctxra/main/scripts/install.sh | sh
```

macOS (Apple silicon, Intel) and Linux x64 (glibc 2.35+). The script checks the download's checksum and installs the latest release, [`v0.1.6`](https://github.com/ctxra/ctxra/releases/tag/v0.1.6), to `~/.local/bin`. To pin a version, set `CTXRA_VERSION=0.1.6`; to build from source instead, see [other ways to install](#other-ways-to-install).

## Run

```bash
ctxra init                                            # caps and prices, and what your last 30 days cost
ctxra proxy &                                         # listens on 127.0.0.1:8787
ctxra connect claude                                  # once, also for open sessions; undo before you stop the proxy: ctxra disconnect claude
claude                                                # work as usual, then: ctxra metrics
```

- **No cloud, no account, no telemetry.** Everything is a local file, and the proxy never stores prompts. A handoff packet does hold text you hand over, with secrets masked, in `.ctxra/handoffs.jsonl`.
- **Works with agents that let you set the API address.** It speaks Anthropic Messages, OpenAI Chat Completions and OpenAI Responses. So far only Claude Code (2.1.358) has been tested; Codex and Cursor have not.
- **Remote Control is off while connected.** Claude Code disables it whenever another API address is set. `ctxra disconnect claude` brings it back.
- **Apache-2.0 core.** Team features are a separate paid layer (see [Open-Core boundary](#open-core-boundary)).

---

## Why this exists

Three bottlenecks show up the moment a team runs more than one agent:

| Problem | What it costs | What Ctxra does |
| --- | --- | --- |
| Invisible spend per session/agent/model | Surprise invoices, no chargeback, no idea which prompt is expensive | Per-request token + USD metering against a configurable price table, with daily/monthly caps that **warn** and then **block** |
| Runaway loops | An agent retries the same tool call 40 times at full context cost | Loop guard that blocks the same request, or the same tool call with the same result, repeated in a row |
| Cold-start re-explaining | Every handoff burns tokens and a human's patience | A standard ~2,000-token handoff packet (`goal`, `touchedFiles`, `decisions`, `failedAttempts`, `nextSteps`) validated before it is handed over |

Plus the metrics nobody measures: **prompt-cache hit ratio** and **duplicate-context ratio** — how much of the prefix you pay for was already sent in the last 30 minutes.

## Other ways to install

```bash
# Homebrew: builds the main branch from source
brew tap ctxra/ctxra https://github.com/ctxra/ctxra
brew install --HEAD ctxra/ctxra/ctxra

# From source (Rust)
git clone https://github.com/ctxra/ctxra
cargo install --locked --path ctxra/engine

# From source (Node.js 20+, the original TypeScript version)
cd ctxra && npm install && npm run build
node dist/cli.js proxy
```

## 60-second tour

```bash
ctxra init                     # writes .ctxra/config.json with caps, loop guard, price table

ctxra proxy                    # 127.0.0.1:8787
#   in another terminal:
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787
claude "refactor the parser"   # normal use — Ctxra meters it

ctxra metrics                  # spend, tokens, cache hit rate, loop stats, budget status

ctxra handoff create --file examples/handoff.json
#   → saved ho_20261230_ab12cd · 412/2000 tokens
#   → Markdown packet you paste as the first message in Cursor/Codex
```

A blocked request looks like this — nothing reaches the provider:

```json
HTTP/1.1 429 Too Many Requests
x-ctxra-action: block
x-ctxra-reasons: daily_usd_cap
x-should-retry: false

{"type":"error","error":{"type":"ctxra_blocked",
 "message":"Ctxra blocked this request: daily USD cap reached: $25.04 would exceed the $25.00 cap. ..."}}
```

## How it works

```
┌─────────────┐   ┌─────────────┐   ┌─────────────┐
│ Claude Code │   │ API scripts │   │ Your agent  │
└──────┬──────┘   └──────┬──────┘   └──────┬──────┘
       └───────────┬─────┴───────────┬─────┘
                   ▼                 ▼
         ┌───────────────────────────────────┐
         │   ctxra proxy  (127.0.0.1:8787)   │
         │  A  FinOps: tokens, USD, cache,   │
         │     duplicate context, loop guard │
         │                                   │
         │                                   │
         └───────────────┬───────────────────┘
                         ▼
              api.anthropic.com · api.openai.com · any
                         │
                  .ctxra/usage.jsonl      (hashes + token counts + cost — never prompts)
                  .ctxra/handoffs.jsonl   (handoff packets)
```

Everything Ctxra decides is a pure function of the request body, the config, and the local ledger — so behaviour is reproducible and auditable.

### A — Token FinOps engine (`src/core/finops.ts`)

| Signal | How it is computed |
| --- | --- |
| Prompt/output tokens | Provider-reported usage when available; otherwise a deterministic estimate (≈4 ASCII chars/token, 1 token per CJK character), marked `usageEstimated` in the ledger. Interrupted streams are charged for what was already produced |
| Cost | Configurable price table (`prices` in config), longest-prefix match on the model id, `default` row for unknown models — every number is labelled an estimate |
| Budget verdict | `allow` → `warn` at `warnRatio` of any cap → `block` above any cap. Caps: daily/monthly tokens and USD, resetting at local midnight / month start. Cache reads count toward the USD caps only, not the token caps |
| Loop detection | Rolling window (default 64 requests / 10 min). Same full request ≥3× → warn, ≥5× → block. Same tool call **with the same result** ≥3× → warn, ≥5× in a row → block. Repeating a call between other work (re-running tests after each edit) only warns. Each session and subagent is counted on its own |
| Session and subagent spend | The ids Claude Code sends in its request headers (`x-claude-code-session-id`, `x-claude-code-agent-id`), or a `session-id` header. Requests without one are listed as `unattributed`, so sessions always add up to the total |
| Prompt-cache rate | Provider-reported `cache_read / (input + cache_read + cache_creation)` when the API reports it; otherwise an estimate from prefixes resent within 30 minutes |
| Duplicate context | Prefix tokens (system + tools + all messages except the last) that were already seen in the last 30 minutes — i.e. context you paid for twice |

The ledger is append-only JSONL: token counts, cost, outcome, `usageEstimated`, session and subagent ids, budget and loop verdicts, and hashes of the request and its prefix. No prompt text, no completions, no API keys.

### B — Secret guard (`src/core/secret-guard.ts`)

The proxy can check every request for credentials before it leaves your computer. It is **off by default**; turn it on in `.ctxra/config.json`:

```json
{ "secretGuard": { "mode": "warn" } }
```

| Mode | What happens when a request contains a credential |
| --- | --- |
| `off` | Nothing is checked |
| `warn` | The request goes through unchanged. The answer carries `x-ctxra-secret-guard`, and the proxy log names the rule |
| `block` | A request with a clearly recognizable key (Anthropic, OpenAI, GitHub, AWS, Google, Slack, PEM private key) gets a `403` and never reaches the provider. Looser rules (JWT, Bearer, `.env` values, passwords in URLs) also match harmless text, so they only warn |

- **A blocked conversation stays blocked,** because agents send the whole conversation with every request. Go back to before the secret with `/rewind`, or start a new session.
- **The audit log never holds the secret.** `.ctxra/security-audit.jsonl` gets the time, action, rule, session id and an 8-digit hash, once per session. The hash is mixed with a random value kept in `.ctxra/secret-guard.salt`, so a short password cannot be guessed from it.
- **Not found:** personal data such as emails and phone numbers, secrets in an unknown format, a password that is only recognizable by its JSON key (`{"password": "..."}`), and text inside images or encoded files. The guard lowers the risk; it does not replace keeping secrets out of the project.

The same rules mask handoff packets. The open-source module offers `scan` / `redact` / `restore` over a default pattern set (Anthropic, OpenAI, GitHub, AWS, Google, Slack tokens, JWTs, Bearer headers, PEM private keys, `.env` values, URL-embedded passwords). Handoff packets are redacted before they are written to disk. The Scale plan swaps the implementation behind the same interface (entropy scoring, org policies, managed vault).

### C — Handoff packets (`src/core/handoff.ts`)

A fixed schema instead of a wall of chat history:

```json
{
  "version": 1,
  "id": "ho_20261230_ab12cd",
  "createdAt": "2026-12-30T01:00:00.000Z",
  "from": "claude-code",
  "to": "cursor",
  "goal": "Finish budget caps in the proxy and cover them with tests.",
  "touchedFiles": [{ "path": "src/proxy/server.ts", "change": "block path + headers" }],
  "decisions": [{ "decision": "JSONL over SQLite", "rationale": "no native build step", "alternatives": ["better-sqlite3"] }],
  "failedAttempts": [{ "attempt": "node:sqlite WAL", "error": "experimental flag", "lesson": "ship JSONL first" }],
  "nextSteps": [{ "step": "add SSE usage test", "priority": "high" }],
  "tokenBudget": { "limit": 2000, "used": 412, "remaining": 1588 }
}
```

`create` validates the packet, estimates its tokens, masks secrets, and stores it in `.ctxra/handoffs.jsonl`. `show` renders it as Markdown for the next agent; `validate` checks any packet file (including `token_budget_exceeded`).

## CLI

```
ctxra init                                   create .ctxra/config.json and sum up your last 30 days
ctxra connect claude                         send Claude Code through the proxy; undo: ctxra disconnect claude
ctxra audit [--json|--share|--apply-caps]    what your Claude Code sessions cost in the last 30 days, and caps that fit them
ctxra proxy [--port 8787] [--upstream URL]   run the metering proxy
ctxra metrics [--json|--prometheus]          live proxy metrics, or the local ledger
ctxra handoff create|show|list|validate      handoff packets
ctxra handoff auto                           draft one from a Claude Code session log, without a model
```

`ctxra proxy` options include `--upstream https://api.openai.com`, `--daily-usd`, `--monthly-usd`, `--daily-tokens`, `--monthly-tokens`, `--warn-ratio`, `--auto-handoff`, `--data-dir`, `--quiet`. `ctxra audit --share` prints four anonymous lines — period, sessions, cost at API list prices, prompt-cache hit rate, and the cost of cache rebuilds after 60+ idle minutes — to paste on X, Hacker News or Slack. Totals only: no paths, session ids or project names.

### Endpoints

| Endpoint | Purpose |
| --- | --- |
| `GET /health` | Liveness, upstream, uptime, budget ratios, pricing provenance |
| `GET /metrics` | Full JSON snapshot (requests, tokens, cost, cache, duplication, loops, budget, per-model, per-session) |
| `GET /metrics?format=prometheus` | Prometheus text exposition for Grafana/Alertmanager |
| `POST /v1/messages`, `/v1/chat/completions`, `/v1/responses` | Metered and guarded (JSON and SSE) |
| anything else | Transparent passthrough (`x-ctxra: passthrough`) |

Response headers carry the verdict back to the agent: `x-ctxra-action`, `x-ctxra-reasons`, `x-ctxra-est-input-tokens`, `x-ctxra-cost-usd`, `x-ctxra-cache-hit-ratio`, `x-ctxra-request-hash`, and `x-ctxra-cache-ttl-warn` when a session continues after its prompt cache expired.

### Coming back to an idle session

Claude's prompt cache lives for one hour (or five minutes). Continue a large session later than that and its whole context is written to the cache again. Ctxra knows from the provider's own usage numbers what each session last had in the cache, and tells you what coming back costs:

- `ctxra metrics` lists sessions whose cache expired in the last day or is about to, with the extra cost.
- The first late request gets `x-ctxra-action: warn`, a log line and the header above. **Claude Code does not show response headers,** so look at the log or `ctxra metrics`.
- Set `"idleGuard": { "pauseOnExpired": true }` to be asked in the agent itself: the first late request is stopped once with a message that shows the cost, and sending again continues. Nothing is dropped or rewritten.
- Run `ctxra proxy --auto-handoff` to have the way out ready too: the same pause, with a handoff packet already drafted on your computer and one command that starts a new session with it. No model is called. [`docs/idle-handoff.md`](docs/idle-handoff.md) shows the flow and how to measure it.

To start fresh instead, draft the packet with `ctxra handoff auto` in the project folder (or `--session <id>` from `ctxra metrics`). It copies the title, last request, last reply, edited files, last commands and unresolved tool failures from the Claude Code log on your computer, without calling a model. The log does not list decisions or files changed by shell commands, so read the packet and add those before you paste it. Asking the old session to write it costs as much as continuing, because that request writes the old context to the cache first. The guard has not been shown to save money yet; [`BENCHMARKS.md`](BENCHMARKS.md) compares both choices on real logs, with what is still unknown.

## Configuration

`.ctxra/config.json` (all keys optional — defaults shown):

```json
{
  "dataDir": ".ctxra",
  "proxy": { "host": "127.0.0.1", "port": 8787, "upstreamUrl": "https://api.anthropic.com", "timeoutMs": 120000 },
  "budgets": { "dailyTokens": 2000000, "monthlyTokens": 40000000, "dailyUsd": 25, "monthlyUsd": 400, "warnRatio": 0.8 },
  "loopGuard": { "enabled": true, "windowSize": 64, "ttlMs": 600000, "repeatThreshold": 3, "blockThreshold": 5, "minStepChars": 24 },
  "idleGuard": { "enabled": true, "warnAfterMinutes": 50, "minExtraUsd": 1, "pauseOnExpired": false, "autoHandoff": false },
  "secretGuard": { "mode": "off" },
  "prices": {
    "claude-sonnet-4-5": { "inputPerMTok": 3, "outputPerMTok": 15, "cacheReadPerMTok": 0.3, "cacheWritePerMTok": 3.75 },
    "default": { "inputPerMTok": 3, "outputPerMTok": 15, "cacheReadPerMTok": 0.3, "cacheWritePerMTok": 3.75 }
  }
}
```

Precedence: defaults < config file < `CTXRA_*` environment variables (`CTXRA_PORT`, `CTXRA_UPSTREAM_URL`, `CTXRA_DAILY_USD`, `CTXRA_MONTHLY_USD`, `CTXRA_DAILY_TOKENS`, `CTXRA_MONTHLY_TOKENS`, `CTXRA_WARN_RATIO`, `CTXRA_DATA_DIR`) < CLI flags.

**Prices are estimates.** They are shipped to make the numbers useful on day one, not to be authoritative — override them for your contract, and treat the ledger as a budget signal, not an invoice. The Claude and OpenAI rows are the published standard rates of 2026-12-30. `cacheWritePerMTok` is the 5-minute rate; 1-hour cache writes are charged at twice `inputPerMTok`, as Anthropic bills them. A row can add `longContext` (`overPromptTokens` plus the same four rates) for models that charge more for large prompts; set it to `null` to use one flat price.

## Security & privacy

- **Local-first.** No telemetry, no analytics, no outbound calls except the ones your agent was already making.
- **The ledger stores metadata only:** hashes, token counts, cost, timing, session and subagent ids. Never prompt text, completions, or credentials.
- **Secrets are masked** in handoff packets before they touch disk.
- **The proxy binds to `127.0.0.1`** by default; if you change `--host`, put it behind your own network controls.
- The proxy forwards your auth headers untouched and never logs them.

## Development

```bash
(cd engine && cargo test)   # Rust engine
npm install
npm test        # build + typecheck tests + node --test (unit + proxy integration)
npm run build   # dist/ (CLI + library)
```

[`BENCHMARKS.md`](BENCHMARKS.md) shows what real Claude Code sessions cost, and `benchmarks/claude-code-logs.mjs` measures your own. `benchmarks/run_replay.py` replays sessions with and without the proxy.

Layout: `src/core/` (config, tokens, finops, handoff, handoff-store, secret-guard), `src/proxy/server.ts`, `src/cli.ts`, `tests/`.

## Open-Core boundary

| Capability | OSS core (Apache-2.0) | Cloud / Enterprise (paid) |
| --- | --- | --- |
| Local proxy, budget caps, loop guard, cache/duplication metrics | ✅ | ✅ |
| Handoff packets + JSONL store | ✅ | ✅ |
| Basic regex secret masking and request check | ✅ | ✅ |
| `PolicyGate` / `SecretGuard` interfaces | ✅ | ✅ |
| Multi-user team sync, shared dashboards | — | ✅ |
| RBAC, default-deny tool gates, per-agent quotas | — | ✅ |
| SSO/OIDC, immutable audit log, 1-year retention | — | ✅ |
| Managed vault for secrets, VPC/on-prem | — | ✅ |

Details and rationale: [`docs/open-core-boundary.md`](docs/open-core-boundary.md). Everything in `src/` is Apache-2.0; the paid control plane lives in a separate repository.

## Roadmap

- **v0.1 (this release)** — local proxy, FinOps engine, loop guard, idle-cache guard, handoff packets, secret guard. See [`CHANGELOG.md`](CHANGELOG.md).
- **v0.2** — MCP memory server (`memory_write` / `memory_search` / `decision_log`) sharing one store with the proxy.
- **v0.3** — per-project attribution, CSV/JSON export, cost dashboards.
- **Cloud** — team sync, RBAC, and audit trail on top of the same interfaces.

Design drafts for more agents and a separate secret-masking crate: [`docs/roadmap-next.md`](docs/roadmap-next.md).

## License

Apache-2.0 — see [LICENSE](LICENSE). "Ctxra" and the paid cloud features are governed separately; the core in this repository stays open.

Not affiliated with Anthropic or OpenAI.
