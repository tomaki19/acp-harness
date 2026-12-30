---
type: Runbook
title: Review process
description: How to commission an independent review from a Claude agent through Paseo, and how to collect its findings when the output is long.
tags: [runbook, review, process]
generated:
  by: process:okf-migrate
  at: 2026-12-29T16:59:55Z
---

# Why review with a separate agent

The main agent writes the code and has the same blind spots on re-reading it. A
reviewer that starts with no context finds the things the author rationalised.
The reviewer must be **read-only** so that advice and code cannot drift in one
pass.

# Commissioning the review

Through the Paseo MCP tooling:

```ts
tools.mcp_paseo.create_agent({
  title: "Review <scope>",
  provider: "claude/claude-opus-5-6",
  initialPrompt: "<the review brief>",
  settings: { modeId: "plan", thinkingOptionId: "high" },
  subscribe: true,
})
```

- `modeId: "plan"` makes the agent read-only: it cannot edit, commit, or push.
- `thinkingOptionId: "high"` buys the deeper analysis.
- `subscribe: true` delivers a notification when the agent settles. Notifications
  arrive only after your current turn ends, so either end the turn or poll.

# The brief that works

A good brief names:

1. **What the code is** in two sentences.
2. **Exactly what changed**, file by file, and why — the reviewer cannot infer
   intent from a diff alone.
3. **The specific failure modes to stress-test**, one per line.
4. **The constraint**: read all of `src/`, do not modify files, scratch files only
   under `/tmp`, and say explicitly which fixes are complete and which are not.
5. Permission to run `cargo test`, `cargo clippy --all-targets`, `cargo build`.

Asking "which fixes do you consider correct and which incomplete" is what turns a
list of observations into an actionable verdict.

# Collecting the result

```ts
tools.mcp_paseo.get_agent_status({ agentId })
tools.mcp_paseo.get_agent_activity({ agentId, limit: <n> })
```

Long reviews truncate in the tool result. When that happens, the full payload is
written to a file under the session's `tool-results/` directory — read it from
there rather than re-asking the agent to repeat itself.

`get_agent_activity` returns a curated timeline; `limit` defaults to 200 entries
and a long review needs more.

# What to do with the findings

1. **Verify before acting.** A reviewer working from a diff can misread control
   flow. Check each claim against the code before changing anything.
2. **Fix what is real, in a separate commit** from the work under review, so the
   fix is legible on its own.
3. **Record the verdict** in [state](/state.md) — which findings were accepted,
   which were rejected and why. A rejected finding with a reason is valuable; a
   silently dropped one gets re-raised later.
4. **Do not commit on the reviewer's word alone.** Run the full test suite and the
   live smoke test after applying fixes.

# History

| Date | Scope | Outcome |
|---|---|---|
| 2026-12-28 | First full review of `src/` | Found the ACP permission deadlock (critical), the allowlist prefix bypass (critical), the missing filesystem sandbox, the dangling-symlink escape, ungated reads and fetches. All addressed; the resulting rules are in [invariants](/invariants.md) |
| 2026-12-29 | Review of the six-fix gap-closing pass | Commissioned; findings not yet collected — see [state](/state.md) |

# Related

- [State](/state.md) — what is still outstanding.
- [Open questions](/operations/open-questions.md) — known weak spots worth a reviewer's attention.
