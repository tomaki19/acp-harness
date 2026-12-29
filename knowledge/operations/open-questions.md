---
type: Open Questions
title: Open questions
description: Unresolved decisions and weak spots that a future contributor should look at before adding features.
tags: [open-questions, roadmap]
timestamp: 2026-12-29T17:49:17Z
---

# Security

**Directory-handle filesystem access.** `verify_unchanged` narrows the
time-of-check/time-of-use window around approval but does not close it, and the
final open is still a plain path open rather than `O_NOFOLLOW`. The real fix is
`openat2` with `RESOLVE_BENEATH`, or `cap-std`, so a path is resolved and used
through the same handle with no window at all. This would replace
`Workspace::resolve` rather than wrap it.

**The sandbox is a containment boundary, not a hard security boundary.** bubblewrap
plus unprivileged user namespaces stops accidental damage and casual escape. It is
not resistance against a kernel exploit. If the threat model needs that, the
console belongs in a VM.

**The default approval policy does not gate reads and fetches.** An injected
instruction can read anything inside the workspace and fetch outward without a
prompt. `approval = "always"` closes it at a real usability cost. Worth revisiting
whether fetches should be gated by default while reads stay free.

# Context and long-horizon behaviour

**Token estimation is character-based.** It now includes the system prompt and
tool schemas, does not double-count notes or the summary, and treats the endpoint
as the authority, but a real tokeniser per model would be a genuine improvement.

**Notes are a single blob.** `update_notes` replaces the whole note. A long run
would benefit from structured sections and retrieval-by-relevance instead of
re-injecting everything each turn.

**Compaction keeps no provenance.** After compaction the model knows the summary
but cannot tell which turn each fact came from. An index of "summary came from
messages 1-40" would let a later turn ask for detail.

# Orchestration

**Subagents cannot share results.** Siblings of the same parent have no scratchpad
in common; everything must pass through the parent's context. A shared workspace
convention (or a small shared file) would let them divide labour better.

**`research` does not deduplicate or rank.** It concatenates excerpts from each
branch. Two branches arriving at the same fact are reported twice, and a weak
branch counts as much as a strong one.

**Delegation is off by default with no discovery.** `delegate.peers` is an explicit
list. There is no way for the harness to find ACP agents already running on the
machine.

# Protocol

**Client-supplied MCP servers are ignored.** `NewSessionRequest` may carry MCP
server definitions; the harness does not connect them. A model that expects an MCP
tool will not find it.

**Images and audio are refused.** ACP defines prompt capabilities for both; the
harness advertises text (plus resource links) and reports anything else as
ignored. Multimodal input would need a model-facing path for binary content.

**`session/cancel` during a permission prompt.** The token cancels the turn, and
the approval has its own timeout, but the interaction between the two — a
cancellation arriving while the user is deciding — is worth a dedicated test.

# Operations

**No integration test suite.** `scripts/acp_smoke.py` is a single scenario. An
in-process ACP client covering approval, cancel mid-turn, two concurrent sessions,
and `session/load` replay would catch the class of bug the deadlock belonged to.
This is the highest-value remaining gap: every blocking bug found so far was a
wiring bug, not an algorithm bug.

**No mock OpenAI endpoint.** The overflow and cancellation paths are now careful —
one retry, none after output, cancelled compaction reported as cancelled — and only
unit tests guard them. A small mock server would test the loop end to end.

**Two clippy warnings are tolerated, not resolved:** `src/agent/mod.rs:436`
(complex `Pin` type) and `src/llm/client.rs:120` (field reassignment). Both are
defensible; both deserve either an explanatory comment or a `type` alias so the
warning list stays meaningful.

# Related

- [State](/state.md) — what is actually done versus pending.
- [Invariants](/invariants.md) — constraints any change here must respect.
