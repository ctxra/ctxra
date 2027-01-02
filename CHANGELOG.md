# Changelog

Numbers come from [`BENCHMARKS.md`](BENCHMARKS.md) or the linked pull requests, which say how they were measured. The logs behind them are one developer's personal projects, so do not generalize the shares.

## v0.1.7 (2027-01-02)

### Changed

- Rust engine: `ctxra audit` and `ctxra metrics` show bars for shares and caps, aligned columns, and colors on a terminal. Piped output and `NO_COLOR` have no colors. The text layout changed; scripts should read `--json`, which did not change, and neither did `--share`.

### Fixed

- Rust engine: the size estimate of a request counted images as text, by the length of their data. A session with images could look several times larger than it was and be stopped before it reached a cap. Images now count by their size in pixels, as the provider does.

## v0.1.6 (2027-01-02)

### Fixed

Rust engine only, which is what the installer ships:

- `ctxra connect claude` changes nothing when the proxy does not answer. Claude Code applies a new address to sessions that are already open, so connecting without a proxy cut all of them off.
- `ctxra disconnect claude` also frees sessions that are open. Claude Code keeps an address that was removed from its settings until it restarts, so those sessions kept calling a proxy that was off. Ctxra now writes the Anthropic address first, waits, and then restores the file, which takes about ten seconds. If it is stopped in between, run it again.

## v0.1.5 (2027-01-02)

### Added

- `ctxra proxy --auto-handoff` (or `idleGuard.autoHandoff`): when a session comes back after its prompt cache expired, its first request is paused once with a handoff packet already drafted from the local log, without a model call. The message has one command that starts a new session with it; sending again continues the old one. Off by default.
- The ledger links a late return, its packet and the session started from it (`idleMs`, `idleTokens`, `handoffId`, `fromHandoffId`), so you can measure the effect. There is no measured saving yet. See [`docs/idle-handoff.md`](docs/idle-handoff.md).

### Changed

- The message of a paused request, the proxy log and `ctxra metrics` show one command that opens the new session, instead of only the one that drafts the packet.

### Fixed

- Dollar amounts have thousands separators: `$8,504.54` instead of `$8504.54`.

### Documentation

- Why two runs of `ctxra audit` can show slightly different totals: the 30-day window moves with the clock. Responses are not counted twice.
- The README says that Ctxra is not affiliated with Anthropic or OpenAI.
- Design drafts, not implemented: adapters for Codex and Cursor, and the secret layer as its own crate. See [`docs/roadmap-next.md`](docs/roadmap-next.md).

## v0.1.4 (2026-12-31)

### Added

- `ctxra audit --share` prints four anonymous lines to paste on X, Hacker News or Slack: period, sessions, cost at API list prices, cache hit rate and the cost of idle cache rebuilds. Totals only: no paths, session ids or project names.

### Documentation

- The docs say which agents were tested, which is only Claude Code so far, and that Remote Control is off while Claude Code is connected.

## v0.1.3 (2026-12-31)

### Fixed

- After the loop guard stopped a request, Claude Code stayed blocked in that conversation, whatever you typed next. What you type now starts the count over.
- The message of a stopped request says to restart the proxy after changing `.ctxra/config.json`, and no longer tells you to wait when the loop guard was the reason.
- The secret guard took names such as `sk-circle-fade-dot-animation` for an API key, and in `block` mode stopped the conversation. Text without a digit or capital is no longer a key.
- Rust engine: a request that you cancel before the provider answers is now in the ledger, as an error without cost.

### Added

- `ctxra proxy` warns about names in `.ctxra/config.json` that it does not know. A typo such as `dailyUSD` was silently ignored before.

## v0.1.2 (2026-12-31)

### Fixed

- When a cap or the loop guard stopped a request, Claude Code hung without a word: it took the answer for a short rate limit and kept retrying. It now shows the reason at once.

## v0.1.1 (2026-12-31)

### Fixed

- The hook of `ctxra connect claude` could stop a prompt while the proxy was running, because one failed check was enough. It now checks five times in about two seconds, and the message shows the error code. After updating, run `ctxra disconnect claude` and `ctxra connect claude` once ([#20](https://github.com/ctxra/ctxra/pull/20)).

## v0.1.0 (2026-12-30)

The first release: a local proxy for coding agents that records what each session costs, stops runaway loops, and helps you hand work to a new session. The Rust engine (`engine/`) and the TypeScript engine (`src/`) behave the same, apart from the small differences listed in [#5](https://github.com/ctxra/ctxra/pull/5).

### Added

- **Rust engine**, a port of the TypeScript core ([#1](https://github.com/ctxra/ctxra/pull/1)).
- **Cost per session and subagent**, from the ids that Claude Code sends in its request headers ([#3](https://github.com/ctxra/ctxra/pull/3)).
- **Benchmarks** that call no API: what your own Claude Code logs cost ([#4](https://github.com/ctxra/ctxra/pull/4)), and replays with and without the proxy ([#6](https://github.com/ctxra/ctxra/pull/6)).
- **One-line installer** with a checksum check, a Homebrew formula, and a release workflow for macOS arm64, macOS x64 and Linux x64 ([#7](https://github.com/ctxra/ctxra/pull/7)).
- **Idle-cache guard**: warns when you continue a session after its prompt cache expired, with the extra cost. It can pause that request once if you turn that on ([#8](https://github.com/ctxra/ctxra/pull/8), [#9](https://github.com/ctxra/ctxra/pull/9)).
- **`ctxra connect claude`** sends Claude Code through the proxy, with a backup and a hook that explains itself when the proxy is off. `ctxra disconnect claude` puts the settings back byte for byte.
- **A summary of your last 30 days** at the end of `ctxra init`, and in `ctxra audit`: sessions, cost at API list prices, cache hit rate, and the cost of rebuilding expired caches. It reads the Claude Code logs on your computer and calls no API. When those days were above your caps, it suggests higher ones; `ctxra audit --apply-caps` sets them.
- **`ctxra handoff auto`**: drafts a handoff packet from a local Claude Code session log without calling a model ([#11](https://github.com/ctxra/ctxra/pull/11)).
- **Secret guard for requests**: `off` (default), `warn` or `block`, with an audit log that never holds the secret ([#12](https://github.com/ctxra/ctxra/pull/12)).

### Fixed

Six metering and blocking bugs, in both engines ([#2](https://github.com/ctxra/ctxra/pull/2)):

1. Different file edits that returned the same message were blocked from the fifth one on.
2. OpenAI streams without usage numbers were recorded as $0. They are now estimated and marked `usageEstimated`.
3. Answers cut off by the client were recorded as $0.
4. Output tokens were lost in streams over 4 MB.
5. Cache reads counted toward the token caps, so a session could be blocked after $1.32. They still count toward the USD caps.
6. Recent models were charged at the default price.

Also fixed:

- 1-hour cache writes were charged at the 5-minute rate, 1.25× instead of 2× the input price ([#4](https://github.com/ctxra/ctxra/pull/4)).
- The `.env` masking rule only looked at the first line of a text ([#11](https://github.com/ctxra/ctxra/pull/11)).
- Secret rules were very slow on long texts in the Rust engine ([#12](https://github.com/ctxra/ctxra/pull/12)).

### What we learned

- **Resending the same tool result is not where the money goes.** It was 0.05% of the tool-result text. Coming back after more than an hour, when the prompt cache has expired, was 11.8% of the cost ($146.99 of $1,249.00 in 175 sessions).
- **Asking the model for a handoff after the cache expired costs more than continuing,** because that request writes the old context to the cache again first. That is why `handoff auto` calls no model.
- **A pause needs a `403`.** Claude Code retries `400`, `409` and `429` by itself without telling the user, which skipped the pause. A `403` with `x-should-retry: false` is shown at once.

### Known limits

- **No saving has been measured yet.** In a replay of 5 real sessions the proxy changed neither tokens nor cost ($76.20 both ways). The comparison for `handoff auto` is an estimate; no session was really handed off.
- `handoff auto` reads Claude Code logs only. It cannot name files changed by shell commands, and it leaves decisions for you to add.
- The secret guard does not find personal data such as emails and phone numbers, or secrets in an unknown format.
