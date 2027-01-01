# What comes next: more agents, and the secret layer as a library

**Status: design only.** Nothing on this page is implemented, and no date is promised. Facts about other products were read from their public documentation on 2027-01-01 and can change. Ctxra is not affiliated with Anthropic, OpenAI or Cursor.

## 1. Codex and Cursor adapters

### What each agent lets us do

| | Claude Code (today) | Codex | Cursor |
| --- | --- | --- | --- |
| Send requests through a local proxy | Yes, `ANTHROPIC_BASE_URL` | Yes, `openai_base_url` in the user's `config.toml` ([docs][codex-config]) | **No.** With "Override OpenAI Base URL", requests come from Cursor's servers, not your machine ([forum reply][cursor-forum]) |
| Session id | Request header | Request header `session-id` (Ctxra reads it already); `session_id` in hooks | `conversation_id` in hooks |
| Stop a prompt with a message | Hook, or the proxy's answer | `UserPromptSubmit`: `decision: "block"` with `reason` ([docs][codex-hooks]) | `beforeSubmitPrompt`: `continue: false` with `user_message` ([docs][cursor-hooks]) |
| Add text to a new session | First prompt | `SessionStart`: `additionalContext` | `sessionStart`: `additional_context` |
| Local transcript | JSONL, read today | `transcript_path`, can be null; "isn't a stable interface" | `transcript_path`, null when transcripts are off |
| Token numbers | Provider's usage | Provider's usage; `token_usage` in `PostModelRequest` | No usage or cache fields documented in hooks; `preCompact` has `context_tokens` |

So Codex fits the proxy, and Cursor does not. A Cursor adapter can only use hooks: it can warn, block and hand off, but it **cannot meter cost**. We will say so instead of showing an estimate as a measurement. Exposing the local proxy through a public tunnel is not an option we will document: it would put an endpoint that forwards your credentials on the internet.

### The smallest adapter

An adapter translates one agent's formats and decides nothing. Budgets, loops and the idle guard stay in the engine.

```rust
// Draft. Not implemented.
pub trait AgentAdapter {
    fn id(&self) -> &'static str;                 // "claude-code", "codex", "cursor"
    fn capabilities(&self) -> Capabilities;

    /// Who sent a proxied request. None: the agent has no proxy path, or sent no id.
    fn caller(&self, headers: &HeaderMap) -> Option<Caller>;

    /// One hook call: the agent's JSON in, its JSON out.
    fn parse_hook(&self, stdin: &Value) -> Result<HookEvent, AdapterError>;
    fn render_verdict(&self, event: &HookEvent, verdict: &Verdict) -> HookReply;

    /// The facts `handoff auto` copies. None when the transcript is missing or its format is unknown.
    fn read_transcript(&self, path: &Path) -> Result<Option<SessionDraft>, AdapterError>;
}

pub struct Capabilities {
    pub proxy: bool,            // requests can pass through 127.0.0.1
    pub blocks_prompt: bool,    // a hook can stop a prompt and show why
    pub seeds_session: bool,    // a hook can add text to a new session
    pub reports_usage: bool,    // the numbers come from the provider, not from Ctxra
}

pub enum HookEvent {
    SessionStart { session_id: String, cwd: PathBuf },
    PromptSubmitted { session_id: String, prompt: String, transcript: Option<PathBuf> },
    TurnEnded { session_id: String },
}

pub enum Verdict { Allow, Warn(String), Block(String) }

pub struct HookReply { pub stdout: String, pub exit_code: i32 }
```

One command would serve every hook: `ctxra hook <agent>`, with JSON on stdin and the reply on stdout.

Rules for every adapter:

1. **Fail open.** An unknown event, a timeout or a parse error lets the prompt through and is logged. Ctxra must not be the reason an agent stops working.
2. **No model call, no network call** from a hook.
3. **Nothing extra is kept.** The prompt text is used for the decision and dropped. Fields Ctxra does not need, such as Cursor's `user_email`, are never stored or logged.
4. **Connecting is reversible,** like `ctxra connect claude`: a backup first, and `disconnect` restores the file byte for byte. Codex asks the user to review and trust a hook before it runs; the adapter says so and never bypasses it.
5. **An unknown transcript version is an error, not a guess.** The handoff then asks for `handoff create`.

### The idle guard needs cache rules per provider

Today it covers Claude models only, because the lifetime is known from the usage numbers. For OpenAI models the rules differ by model ([docs][openai-cache]):

- GPT-5.6 and later: 30 minutes (default) or 12 hours, set by the request (`prompt_cache_options.ttl`). Writing costs 1.25 or 2.5 times the input price.
- Earlier models: `in_memory` or `24h`. Writing costs nothing extra, so the extra cost of coming back late is the full input price instead of the cached one.

The engine would take a small table (`lifetime`, `write price`, `read price`) per model family, and stay silent for a model that is not in it.

### Order, and what must be true first

| Step | Done when |
| --- | --- |
| 1. Move the Claude Code code behind the trait | Every existing test passes unchanged |
| 2. Codex through the proxy | A real Codex session is metered, and the ledger matches the provider's usage |
| 3. Codex hooks and handoff | Blocking, cancelling and a missing transcript are tested with the real client |
| 4. Cursor hooks (no metering) | The same three cases, and the docs say that cost is not measured |

Open questions, to answer by testing before step 2 or 4:

- Does Codex with a ChatGPT login work through another base URL? The pages we read do not say.
- Does Codex use a WebSocket for some models, which the proxy does not meter?
- Does `beforeSubmitPrompt` run in the Cursor CLI? A [forum report][cursor-cli] says it did not.
- Do Cursor transcripts hold enough (requests, edited files, failures) for a useful packet?

## 2. The secret layer as its own crate

### Why

The masking code (`engine/src/secret_guard.rs`) needs nothing from the proxy. As a crate, other tools could mask text before it reaches a log or a model, and the rules would get more eyes. The boundary stays as in [`open-core-boundary.md`](open-core-boundary.md): baseline masking is open and never moves behind a plan.

**In the crate:** rules, scanning, masking, restoring. **Not in it:** the proxy, the audit log file, `warn` / `block` modes, network access, and checking whether a key is live.

### Draft API

Working name `ctxra-secrets` (not reserved). Dependencies: `regex`, and `serde` / `serde_json` behind features.

```rust
// Draft. Not implemented.
pub struct Scanner { /* compiled rules; Send + Sync, cheap to clone */ }

impl Scanner {
    pub fn new() -> Self;                              // the default rules
    pub fn builder() -> ScannerBuilder;                // add, remove or allow
    pub fn scan<'t>(&self, text: &'t str) -> Vec<Finding<'t>>;   // in text order, never overlapping
}

impl ScannerBuilder {
    pub fn rule(self, rule: Rule) -> Self;
    pub fn without(self, rule_id: &str) -> Self;
    /// Values that are never a finding, such as a documented example key.
    pub fn allow(self, value: impl Into<String>) -> Self;
    pub fn build(self) -> Result<Scanner, RuleError>;  // a bad pattern is an error, not a panic
}

pub struct Rule { /* id, label, pattern, confidence, optional check */ }

/// Stable order: a caller may block on High only.
#[non_exhaustive]
pub enum Confidence { Low, High }

pub struct Finding<'t> {
    pub rule_id: &'static str,
    pub confidence: Confidence,
    pub range: Range<usize>,                           // bytes of the secret only, not of `KEY=`
    secret: &'t str,                                   // private: read it with expose()
}
impl Finding<'_> {
    pub fn expose(&self) -> &str;
}
// Debug and Display print the rule and the length, never the value.

/// Masks text and can undo it in the same process. Originals are wiped on drop.
pub struct Vault { /* value <-> placeholder */ }

impl Vault {
    pub fn new(scanner: Scanner) -> Self;
    pub fn redact(&mut self, text: &str) -> Redacted;  // the same value always gets the same placeholder
    pub fn restore(&self, text: &str) -> String;       // unknown placeholders stay as they are
}

#[cfg(feature = "json")]
impl Vault {
    /// Masks every string value. Object keys are left alone.
    pub fn redact_json(&mut self, value: &mut serde_json::Value) -> Vec<RedactedFinding>;
}
```

What changes against today's code:

- A finding carries no preview. Today's preview shows up to six characters of a value; a library cannot know where that ends up.
- `Confidence` replaces the list of blocking rule ids in `request_guard.rs`.
- Positions are bytes. The engine converts them where it must match the TypeScript output.
- Rules move to one data file that the Rust and TypeScript versions both read, so they cannot drift apart.

### Standard against false alarms

A guard that cries wolf gets switched off, and then it protects nothing. We have been there: `sk-circle-fade-dot-animation`, a CSS class, was taken for an API key and stopped a conversation (fixed in v0.1.3).

**A rule may be `High` only if all of these hold:**

1. The issuer documents a fixed prefix or structure. A variable name (`PASSWORD=`) or a shape alone (a JWT, a bearer token, a URL with a password) stays `Low`.
2. Length and alphabet are checked, and the checksum where the format has one.
3. It rejects plain names: text after the prefix without a digit or capital.
4. It finds **nothing** in the clean corpus below.

**Every rule, `Low` too, needs:**

- at least three values that must match and three near misses that must not, built at run time so no scanner mistakes the test file for a leak;
- no finding on an existing placeholder, so masking twice changes nothing;
- linear time: no pattern that needs backtracking.

**The clean corpus** is public, with pinned versions: source trees with CSS, lockfiles, minified files, and documentation with example keys. It holds no private logs. Each release publishes the number of findings per rule, per million lines, with the command to repeat it. One `High` finding on it fails the build. A `Low` rule whose count grows needs a written reason in the change.

**Missed secrets are reported next to false alarms,** from a set of made-up keys in documented formats. A rule that gets quieter by finding less must show it.

There are no such numbers yet, so this page gives none. Measuring today's eleven rules is the first step, before any code moves.

### Order

1. Build the corpus and measure the current rules.
2. Move the rules to one data file, with no change in results.
3. Split the crate inside this repository. The engine uses it, and every existing test passes.
4. Publish it on its own only after one release has used it from here.

Open questions: does `Vault` belong in the first version, or only `Scanner`? Is wiping on drop worth a dependency, given that copies of the text live elsewhere in memory anyway?

[codex-config]: https://developers.openai.com/codex/config-advanced
[codex-hooks]: https://developers.openai.com/codex/hooks
[cursor-hooks]: https://cursor.com/docs/hooks
[cursor-forum]: https://forum.cursor.com/t/openai-byok-custom-base-url-hangs-on-windows-3-22-12-endpoint-works-in-other-clients/173471
[cursor-cli]: https://forum.cursor.com/t/cursor-cli-omits-beforesubmitprompt-afteragentresponse-and-stop-hooks-loses-token-usage-and-emits-inconsistent-generation-id-values/169059
[openai-cache]: https://developers.openai.com/api/docs/guides/prompt-caching
