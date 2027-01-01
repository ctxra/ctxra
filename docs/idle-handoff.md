# Coming back late: a new session from a handoff packet

Claude's prompt cache lives for one hour (or five minutes). Come back later than that and the first request writes the whole old context to the cache again. This page shows how to start a fresh session at that moment without a model call, and how to measure whether that helped you.

## The flow

```bash
ctxra proxy --auto-handoff     # or "idleGuard": { "autoHandoff": true } in .ctxra/config.json
```

1. You come back to a session after its cache expired, and continuing would cost at least `idleGuard.minExtraUsd` extra (default $1).
2. Ctxra stops that first request once and drafts a handoff packet from the Claude Code log on this computer. No model is called. Secrets are masked before the packet is saved.
3. Claude Code shows the cost and one command:

   ```bash
   claude "$(ctxra handoff show ho_20270101_ab12cd --data-dir '/work/shop/.ctxra')"
   ```

4. Run it in the project folder to start a new session with the packet, or send your message again to continue the old one. Nothing is removed from the old session.

It is off by default. Without it, `"pauseOnExpired": true` shows the same message with a command that drafts the packet when you run it, and the default setting prints that command in the proxy log and in `ctxra metrics`:

```bash
claude "$(ctxra handoff auto --session <id>)"
```

The packet holds what the log says: title, last request, last reply, edited files, last commands and unresolved failures. It does not hold decisions. To add them, run only the part inside `$( )`, edit the text, and paste it.

## Measure it yourself

**Ctxra has no measured savings for this flow.** These fields in `.ctxra/usage.jsonl` are there so you can measure your own. They hold numbers and ids, never prompt text.

| Field | Meaning |
| --- | --- |
| `idleMs` | How long the session was idle before this late request; 0 otherwise |
| `idleTokens` | Estimated tokens that continuing writes to the cache again |
| `idleExtraUsd` | Estimated cost of writing them instead of reading them from a live cache |
| `handoffId` | The packet drafted for this return |
| `fromHandoffId` | On the first request of a new session: the packet it started from |

For one packet id:

- **Was the old session left alone?** Yes, when no line with that `handoffId` has an `outcome` other than `blocked`. Otherwise you continued it, and that line's `cacheCreationTokens` is what was really written again.
- **Rewrite avoided (estimate):** `idleTokens` and `idleExtraUsd` of the blocked line, only when the old session was left alone.
- **What the new session cost (measured):** take the `sessionId` of the line with that `fromHandoffId` and add up `inputTokens`, `cacheCreationTokens` and `costUsd` of its lines until the work was back where it stood.

The difference is an estimate, not a saving: nobody can run the same work both ways, and a new session may read files again that the old one still knew.

```bash
# every late return with a packet, and every session started from one
grep -E '"(handoffId|fromHandoffId)":"ho_' .ctxra/usage.jsonl
```

Limits: only packets drafted by `--auto-handoff` are linked. A packet from `ctxra handoff auto` or `create`, or one pasted later than the first message of a session, is not. Only Claude Code sessions have a log to draft from.
