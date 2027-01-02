# Quickstart

Five minutes from zero to a metered, budget-capped agent session.

## 1. Install

```bash
# one line, once a release is published
curl -fsSL https://raw.githubusercontent.com/ctxra/ctxra/main/scripts/install.sh | sh

# from source (Rust)
git clone https://github.com/ctxra/ctxra
cargo install --locked --path ctxra/engine

ctxra init
```

`init` writes `.ctxra/config.json`. Commit it; it contains budgets and prices, not secrets. The ledger (`.ctxra/usage.jsonl`) and handoffs (`.ctxra/handoffs.jsonl`) stay out of git via `.gitignore`.

It ends with four numbers from the Claude Code logs of the last 30 days: sessions and responses, cost at API list prices, prompt-cache hit rate, and what it cost to rebuild the cache after breaks of more than an hour. `ctxra audit` shows them again. The logs are read on your computer, no API is called, and your Claude Code settings are not changed. The cost is an estimate from API list prices, not your bill.

Two runs can differ by a few cents or dollars. The window is the 30 days before the moment you run it, so new responses come in at one end and responses older than 30 days drop out at the other. A response is counted once, however many times it is in the logs.

## 2. Start the proxy

```bash
ctxra proxy
# or: ctxra proxy --port 8787 --daily-usd 10 --warn-ratio 0.75
```

```
ctxra proxy v0.1.7
  listening   http://127.0.0.1:8787
  upstream    https://api.anthropic.com
  ledger      /repo/.ctxra/usage.jsonl
  budgets     day $25.00 / 2.00M tok · month $400.00 / 40.00M tok · warn at 80%
  loop guard  3 repeats → warn · 5 → block (window 10m)
  idle guard  prompt cache expired and $1.00+ extra → warn
```

## 3. Point an agent at it

```bash
# Claude Code: once, then start a new session
ctxra connect claude

# Other Anthropic SDK clients
export ANTHROPIC_BASE_URL=http://127.0.0.1:8787

# OpenAI SDK and other OpenAI clients (Codex CLI and Cursor are not tested yet)
ctxra proxy --upstream https://api.openai.com --port 8788
export OPENAI_BASE_URL=http://127.0.0.1:8788/v1
```

Auth headers pass through untouched — Ctxra never stores your key.

`ctxra connect claude` changes one file, the Claude Code user settings (`~/.claude/settings.json`, or the one in `CLAUDE_CONFIG_DIR`):

- It copies the file to `settings.json.ctxra-backup-<time>` first.
- It adds `env.ANTHROPIC_BASE_URL` and one `UserPromptSubmit` hook. When the proxy does not answer for about two seconds, the hook stops your prompt and tells you what to do. Without it Claude Code would hang.
- It changes nothing when the file is not valid JSON, when another address or provider is set, or when hooks are turned off.
- It warns you when your last 30 days were above the caps, because the proxy stops requests above a cap.

Sessions that are already open use the proxy from then on too, so `connect` refuses while the proxy is off.

Run `ctxra disconnect claude` before you stop the proxy. It first sends open sessions back to Anthropic, then puts the original file back byte for byte. This takes about ten seconds. If you changed the settings in the meantime, it removes only the address and the hook.

Good to know:

- Claude Code turns Remote Control off while it uses another address. `ctxra disconnect claude` brings it back.
- If the proxy stops in the middle of an answer, that answer hangs; the next prompt shows the message.
- `ANTHROPIC_BASE_URL` in a project's own `.claude/settings.json` wins over the user settings.

## 4. Read the numbers

```bash
ctxra metrics
```

The layout looks like this (the numbers are made up):

```
Ctxra metrics · live proxy http://127.0.0.1:8787

  Spend (est.)  $13.40
  Requests      12 total · 11 completed · 1 blocked · 2 warned · 0 errors
  Tokens        1.84M (input 61.2k · output 8.4k · cache read 1.25M · cache write 520.4k)

  Budget        allow
    2026-12-30  ███████████░░░░░░░░░  53.6%  $13.40 / $25.00
                ██████░░░░░░░░░░░░░░  29.5%  590.0k / 2.00M tok
    2026-12     █░░░░░░░░░░░░░░░░░░░   6.3%  $25.20 / $400.00
                ██░░░░░░░░░░░░░░░░░░   7.8%  3.10M / 40.00M tok

  Cache hits    ██████████████░░░░░░  68.2%  read 1.25M · write 520.4k
  Cache (est.)  41.0% from repeated prefixes
  Duplication   22.1k prefix tokens resent in 3 request(s) (12.0% of 184.3k prefix tokens)
  Loop guard    2 detected · 1 warned · 1 blocked

  By session (latest first)
    0f3c1a52-6d0e-4b8e-9d57-2b7f1f0c9a11     9 req     1.50M tok      $10.78
      of which 2 subagent(s): $2.21
```

On a terminal the report has colors. Set `NO_COLOR=1` to turn them off. `--json` for scripts, `--prometheus` for scraping. While the proxy is not running, `ctxra metrics` reads the local ledger instead.

## 5. Hand off to the next agent

From a Claude Code session, without calling a model:

```bash
cd <your project>
ctxra handoff auto                 # the newest session of this folder, or --session <id>
```

It copies the last request, last reply, edited files, last commands and unresolved failures from the log on your computer. Add decisions yourself; the log does not mark them. Or write the packet from a file:

```bash
cp ctxra/examples/handoff.json .   # from the clone, or write your own
ctxra handoff create --file handoff.json
```

Output is the packet as Markdown — paste it as the first message in Cursor or Codex. It is validated (schema, entry shapes, `token_budget_exceeded`) and secrets are masked before it is stored.

```bash
ctxra handoff list                 # newest first
ctxra handoff show ho_20261230_ab12cd --format json
ctxra handoff validate packet.json # exit 1 when invalid
```

## 6. Tune the caps

| Knob | Default | Effect |
| --- | --- | --- |
| `budgets.dailyUsd` / `monthlyUsd` | 25 / 400 | `block` when the projected prompt cost pushes past the cap |
| `budgets.dailyTokens` / `monthlyTokens` | 2M / 40M | Same, in tokens; cache reads are left out (they count in USD) |
| `budgets.warnRatio` | 0.8 | `warn` threshold; the request still goes through |
| `loopGuard.repeatThreshold` / `blockThreshold` | 3 / 5 | Repeats of an identical request, or of a tool call with the same result; steps block only when repeated in a row |
| `loopGuard.ttlMs` | 600000 | How long a repeat stays "the same loop" |
| `idleGuard.minExtraUsd` | 1 | Say something only when continuing after the prompt cache expired costs at least this much extra |
| `idleGuard.pauseOnExpired` | false | Stop that first late request once, with the cost in the message; sending again continues |
| `idleGuard.autoHandoff` | false | The same pause, with a handoff packet already drafted from the local log ([how it works](idle-handoff.md)); also `ctxra proxy --auto-handoff` |
| `idleGuard.warnAfterMinutes` | 50 | When `ctxra metrics` starts listing an idle session with a 1-hour cache |
| `secretGuard.mode` | off | `warn` reports credentials found in requests; `block` also stops requests with a clearly recognizable key |
| `prices` | estimate table | Override with your contract rates; `default` catches unknown models |

When your last 30 days were above the caps, `ctxra init`, `ctxra audit` and `ctxra connect claude` suggest higher ones: your busiest day and your 30-day total, plus 25%. Nothing changes until you run `ctxra audit --apply-caps`. It raises only the caps you were above, and never lowers one.

Caps reset at local midnight and on the 1st of the month. If a cap is too tight during a long refactor, raise it in config rather than disabling the guard. The proxy reads its config when it starts, so restart it after a change.

A request counts once its answer is complete. Agents that work in parallel can therefore go past a cap together before the next request is blocked.

## Troubleshooting

| Symptom | Cause / fix |
| --- | --- |
| `EADDRINUSE` | Another proxy is on the port: `--port 8788` or stop it |
| Everything blocks right after `init` | Caps are low for your workload — run `ctxra audit --apply-caps`, or raise `dailyUsd`/`dailyTokens` yourself |
| `x-ctxra-action: warn` repeatedly on one prompt | That is the loop guard: the agent is retrying the same call. Fix the tool, or raise `repeatThreshold` |
| `429 ctxra_blocked`, "Identical tool call" | The loop guard stopped the agent. Type what it should do instead; that starts the count over |
| `403 ctxra_secret_blocked` | You set `secretGuard.mode` to `block` and the conversation contains a key. `/rewind` to before it, or start a new session |
| `403 ctxra_paused` | You turned on `idleGuard.pauseOnExpired` or `autoHandoff` and the session's prompt cache has expired. Send again to continue, or run the command in the message to start a new session |
| Costs look off | Prices are estimates by default; set your real rates under `prices`. Ledger rows with `usageEstimated: true` had no usage from the provider |
| `502 ctxra_upstream_error` | Upstream unreachable/timeout — check `--upstream` and `proxy.timeoutMs` |
