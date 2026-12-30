# The Open-Core Boundary

Ctxra is one product with two layers, and the line between them is drawn on day one so it never has to be renegotiated under pressure.

**The rule:** anything that makes a single developer's agent cheaper, safer, and easier to hand off is open (Apache-2.0). Anything that requires a *team* — identity, shared state, policy across people, audit for someone who did not run the command — is the paid control plane.

## Open: the local control plane (`src/`, Apache-2.0)

| Capability | Why it is open |
| --- | --- |
| Local proxy (`/v1/messages`, `/v1/chat/completions`, `/v1/responses`, passthrough) | The adoption surface. A developer must be able to see exactly what leaves their machine. |
| Token metering, price table, USD estimates | Trust requires the math to be inspectable and overridable. |
| Budget caps (`allow` / `warn` / `block`) for one person's machine | Individual cost control is table stakes, not a product. |
| Loop guard (request hash + last-step hash) | Prevents waste before it happens; the implementation is a hundred lines, not a moat. |
| Prompt-cache hit rate and duplicate-context metrics | These are the numbers that prove the product works. They must be verifiable locally. |
| Handoff packet format, validation, JSONL store | The format is the wedge: shared by every agent, reviewable in git, no server required. |
| Regex secret masking, request check (`off` / `warn` / `block`) with a local audit log, `SecretGuard` interface | Baseline safety should never be paywalled. |
| `/metrics` JSON and Prometheus exposition | Self-hosted observability, zero lock-in. |
| Ledger file format (append-only JSONL, metadata only) | Your data stays yours and stays portable. |

## Paid: the team control plane (separate repository)

| Capability | Why it is paid |
| --- | --- |
| Shared multi-user store / real-time team sync | Needs a service: storage, tenancy, conflict handling, uptime. |
| RBAC — role-based tool hiding, default-deny `tools/call` gates | Needs an identity source and an admin surface. |
| Per-agent, per-project quotas and model routing | Needs org-level attribution and policy distribution. |
| SSO/OIDC, immutable audit log, 1-year retention | Compliance artifacts for buyers who never run the CLI themselves. |
| Managed secrets vault (redact/restore across machines) | Key management and rotation as a service. |
| VPC / on-prem deployment, support SLA | Operational commitment, not code. |

## The interfaces are the guarantee

Two seams exist in the open core *specifically* so the paid layer can be an addition rather than a fork:

- `SecretGuard` (`src/core/secret-guard.ts`) — `scan` / `redact` / `restore`. v0.1 ships `RegexSecretGuard`; the enterprise build supplies a policy-aware implementation behind the same shape.
- The FinOps engine's verdict model (`Action = 'allow' | 'warn' | 'block'`, `DecisionReason[]`) — a cloud policy service can compute verdicts with team context without changing the proxy.

Because both are plain data in, plain data out, an open-source user can write their own implementation and stay on the OSS path forever. That is intentional: the open core must be genuinely useful alone, or the funnel is dishonest.

## What will never move behind the paywall

1. Local metering and local budget caps.
2. The handoff packet format and validator.
3. Baseline secret masking.
4. The ability to read your own ledger without a license key.
5. The right to fork.

## What we will not do

- We will not add telemetry to the OSS core. No usage pings, no "anonymous analytics", no phone-home on `init`.
- We will not make the open core artificially worse to sell the cloud tier.
- We will not gate the ledger, a cap reset, or a security fix behind a plan.

Questions about the boundary belong in [GitHub Discussions](https://github.com/ctxra/ctxra/discussions), not in a sales call.
