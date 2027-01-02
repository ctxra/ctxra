# Ctxra Rust engine (`engine/`)

**The same Ctxra — token FinOps, loop guard, and session handoff for coding agents — as a single native binary built on `tokio` + `axum`.**

This directory is a 1:1 port of the TypeScript v0.1 core that still lives in `src/`.
It keeps every endpoint, header, error shape, config key, ledger field, handoff schema,
and secret-guard pattern identical, so a cut-over is a drop-in binary swap rather than a
migration. Behaviour changes land in both engines, with matching tests, until the Rust engine is promoted.

- **Apache-2.0 core.** Proxy, FinOps engine, handoff format, and secret-masking hook are open.
- **Local-first.** No cloud, no account, no telemetry — the ledger and handoff store are files.
- **Provider-agnostic.** Anthropic Messages, OpenAI Chat Completions, and OpenAI Responses shapes.

## Build

```bash
cd engine
cargo build --release
./target/release/ctxra --version   # 0.1.6
```

Requires a stable Rust toolchain (edition 2021) and a C compiler/linker for `ring`'s
assembly (any ordinary `cc` works; in a bare container `zig cc` can be used as the linker).

Releases are built for `aarch64-apple-darwin`, `x86_64-apple-darwin` and `x86_64-unknown-linux-gnu`. The release profile uses thin LTO,
one codegen unit, symbol stripping, and `panic = "abort"`.

## Run

```bash
./target/release/ctxra init      # writes .ctxra/config.json (caps, loop guard, price table)
./target/release/ctxra proxy     # 127.0.0.1:8787

# in another terminal
./target/release/ctxra connect claude     # undo: ctxra disconnect claude
claude "refactor the parser"     # metered, guarded, and blocked at the caps

./target/release/ctxra metrics             # live proxy report, or the local ledger offline
./target/release/ctxra metrics --json      # machine-readable snapshot
./target/release/ctxra metrics --prometheus

./target/release/ctxra handoff create --file handoff.json
./target/release/ctxra handoff list
./target/release/ctxra handoff show latest --format md
./target/release/ctxra handoff validate packet.json
```

### Commands and flags (identical to the TypeScript CLI)

| Command | Options |
| --- | --- |
| `init` | `--force`, `--config <path>` |
| `audit` | `--json`, `--share`, `--apply-caps`, `--config <path>` |
| `connect claude` | `--config <path>` |
| `disconnect claude` | |
| `proxy` | `--port`, `--host`, `--upstream`, `--data-dir`, `--config`, `--daily-usd`, `--monthly-usd`, `--daily-tokens`, `--monthly-tokens`, `--warn-ratio`, `--auto-handoff`, `--quiet` |
| `metrics` | `--url`, `--json`, `--prometheus`, `--timeout`, `--config`, `--data-dir` |
| `handoff create` | `--file`, `--goal`, `--from`, `--to`, `--project`, `--limit`, `--format md\|json`, `--allow-over-budget`, `--no-redact`, `--data-dir`, `--config` |
| `handoff auto` | `--session <latest\|id\|file.jsonl>`, and the options of `handoff create` except `--file` |
| `handoff show` | `[id\|latest]`, `--format md\|json`, `--out <file>`, `--data-dir`, `--config` |
| `handoff list` | `--limit`, `--json`, `--data-dir`, `--config` |
| `handoff validate` | `<file>`, `--json` |

Config precedence is unchanged: defaults < `.ctxra/config.json` < `CTXRA_*` env vars
(`CTXRA_DATA_DIR`, `CTXRA_HOST`, `CTXRA_PORT`, `CTXRA_UPSTREAM_URL`, `CTXRA_TIMEOUT_MS`,
`CTXRA_DAILY_TOKENS`, `CTXRA_MONTHLY_TOKENS`, `CTXRA_DAILY_USD`, `CTXRA_MONTHLY_USD`,
`CTXRA_WARN_RATIO`) < CLI flags.

### Endpoints and headers (unchanged)

| Endpoint | Purpose |
| --- | --- |
| `GET /health` | Liveness, upstream, uptime, budget ratios, pricing provenance |
| `GET /metrics` | Full JSON snapshot (+ `proxy` block) |
| `GET /metrics?format=prometheus` | Prometheus text exposition 0.0.4 (also `?format=prom`) |
| `GET /` | Small service description |
| `POST /v1/messages`, `/v1/chat/completions`, `/v1/responses` | Metered and guarded (JSON and SSE streaming usage) |
| anything else | Transparent passthrough (`x-ctxra: passthrough`) |

Response headers: `x-ctxra-action`, `x-ctxra-reasons`, `x-ctxra-est-input-tokens`,
`x-ctxra-request-hash`, `x-ctxra-cost-usd`, `x-ctxra-cache-hit-ratio`,
`x-ctxra-budget-action`; blocks add `retry-after` (`10` for loop blocks, `60` for caps), `x-should-retry: false` and
return `429` with `error.type = "ctxra_blocked"` without ever calling upstream.
A request that continues a session after its prompt cache expired gets `x-ctxra-cache-ttl-warn`; with
`idleGuard.pauseOnExpired` or `autoHandoff` it is stopped once with `403`, `error.type = "ctxra_paused"` and `x-should-retry: false`.

## Layout

```
engine/
  Cargo.toml
  src/
    lib.rs            crate root + re-exports
    main.rs           binary entry (tokio runtime, opt-in RUST_LOG tracing)
    config.rs         defaults, config merging, CTXRA_* env, price resolution
    tokens.rs         token heuristic, canonical JSON, sha256
    finops.rs         loop guard, budget verdicts, cache/duplication metrics, JSONL ledger
    handoff.rs        handoff/v1 schema, create/validate, Markdown/JSON rendering
    handoff_store.rs  append-only handoffs.jsonl store
    idle_handoff.rs   packet and command for a session that comes back after its cache expired
    paint.rs          colors and bars of `audit` and `metrics`
    image_tokens.rs   size of an image in tokens, read from its header
    request_guard.rs  credential check of every request (off / warn / block) and its audit log
    secret_guard.rs   11 regex credential families, redact/restore, deep JSON masking
    proxy.rs          axum router, metered forwarding, SSE metering, Prometheus
    cli.rs            clap CLI (init, proxy, metrics, handoff …)
    util.rs           clock, JS-compatible number serialization, amount formatters
  tests/
    proxy_integration.rs   axum fake upstream → proxy → assertions
  examples/
    bench_proxy.rs    loopback benchmark harness
```

## Tests

```bash
cd engine
cargo test
```

- **Unit tests** across `config`, `tokens`, `finops`, `handoff`, `handoff_store`,
  `secret_guard`, `proxy` (SSE extraction, Prometheus), `util`, and `cli` (in-process
  command runs: init, metrics offline/json/prometheus, handoff create/list/show/validate,
  secret masking, over-budget handling, error paths).
- **Integration tests** (`tests/proxy_integration.rs`) that start a fake upstream HTTP
  server and the real `axum` proxy on loopback: health/root, JSON and SSE metering,
  OpenAI chat + Responses usage shapes, budget 429 with no upstream hit, loop-guard warn →
  block with `retry-after: 10`, ledger persistence and reload, passthrough, bad JSON 400,
  upstream failure 502, streams without usage, cut by the client or over 4 MB, Prometheus output, and port-conflict (`EADDRINUSE`).

The secret-guard tests assemble every fixture credential at runtime from parts
(`["sk", "proj", …].join("-")`), so no literal secret ever lands in the repository.

## Benchmarks

Measured on a 4-vCPU x86_64 Linux container with the release build (thin LTO, stripped),
against an in-process loopback "echo" upstream that returns a ~150-byte JSON body with
Anthropic usage fields. Request bodies were ~250 bytes of JSON per call, each unique
(so the loop guard stayed quiet) and each metered, recorded to the JSONL ledger, and
counted in the snapshot.

| Workload | Result |
| --- | --- |
| Sequential `POST /v1/messages` (300 requests) | mean **85.9 µs**, p50 77.7 µs, p95 135.4 µs, p99 226.1 µs — **11.6k req/s** |
| Concurrent `POST /v1/messages` (2,560 requests, concurrency 64) | **19.3k req/s** (132.9 ms wall) |
| CLI startup (`ctxra --version`) | mean **1.3 ms** (p50 1.2 ms) |
| CLI `handoff list` | mean **1.1 ms** |
| CLI `metrics --json` (offline ledger) | mean **1.6 ms** |
| Release binary size | **7,306,856 bytes (7.0 MiB)**, stripped, single file |

Reproduce:

```bash
cd engine
cargo run --release --example bench_proxy
```

The loopback upstream is faster than any real provider by orders of magnitude, so these
numbers bound the proxy's own overhead (JSON parse, preflight, loop guard, budget check,
record, ledger append, forwarding). Node.js is not installed in the measurement
environment, so the TypeScript runtime was not timed here — run `node dist/cli.js` on the
same host for a side-by-side comparison; the Rust numbers above stand on their own.

## Why a Rust engine

| | TypeScript v0.1 | Rust engine |
| --- | --- | --- |
| Distribution | Node 20+ project (not on npm yet) | one ~7 MiB static-ish binary, no runtime to install |
| Cold start | Node process boot before the first line runs | ~1 ms per CLI invocation |
| Proxy hot path | V8 + `node:http` | `tokio` + `hyper`/`axum`, no GC pauses, backpressure-aware streaming |
| Concurrency | single event loop | multi-thread runtime; SSE fan-out and concurrent agents scale across cores |
| Memory | V8 heap overhead per process | flat, bounded per-request allocations |
| Correctness | types erased at build | typed config/schema/verdicts, exhaustive `Action` handling, 64-bit token accounting |
| Ops | needs `node_modules` | copy one binary into a container or CI image |

What stays the same: the **open-core boundary** (Apache-2.0 core here; team sync, RBAC,
SSO/OIDC, managed vault, and audit trail remain the separate paid layer), the local-first
file-based design, and the wire format — clients, dashboards, and agents that talk to the
TypeScript proxy keep working unchanged.

## Deliberate parity notes

- **Canonical JSON** sorts object keys recursively before hashing, so request, prefix, and
  step hashes match the TypeScript engine for the same JSON value; integral floats are
  rendered without `.0` like `JSON.stringify`.
- **New since the port**, in this engine only: the look of `audit` and `metrics`, and images
  counted by size in the estimate. The TypeScript version gets no new features.
- **Day / month caps** reset at local midnight / local month start (`chrono::Local`), as
  in the TypeScript build.
- **Secret guard** uses the `regex` crate, whose search time grows linearly with the text; the URL rule
  consumes the trailing `@` instead of using a lookahead, which yields the same matches
  and the same replacement text.
- **The ledger never stores prompt or response text** — only hashes, token counts, costs,
  and timings.

## License

Apache-2.0 — see [`../LICENSE`](../LICENSE). "Ctxra" and the paid cloud features are
governed separately; the core in this repository stays open.
