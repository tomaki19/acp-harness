---
type: Open Questions
title: Open questions
description: Unresolved decisions and weak spots that a future contributor should look at before adding features.
tags: [open-questions, roadmap]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-31T09:57:00Z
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

**Secrets are recognised by file name.** A key in an ordinary source file is read and
sent to the model's endpoint without a question. Only the fetch prompt then stands
between it and another site.

**A score can still be gamed.** `improve` keeps the scoring out of reach, but the code
under test runs inside the score command. It can recognise the test, or print a last
line of its own. Files that the first run writes itself are not protected either.

**Auto mode judges a command by its text.** A script, a build step or `python -c` can
delete or overwrite workspace files unasked, and print a secret kept under an ordinary
name. `git remote -v` shows a token in a remote's address. The sandbox limits the damage to
the workspace; a snapshot before each unattended command would undo it.

**`AGENTS.md` loads without approval, even under `always`.** It is treated as part
of opening the project, but its text comes from the repository. A trust prompt
the first time a workspace is opened would be the stricter alternative.

# Context and long-horizon behaviour

**Token estimation is character-based.** It now includes the system prompt and
tool schemas, does not double-count notes or the summary, and treats the endpoint
as the authority, but a real tokeniser per model would be a genuine improvement.

**Notes are a single blob.** `update_notes` replaces the whole note. A long run
would benefit from structured sections and retrieval-by-relevance.

**Compaction keeps no provenance.** After compaction the model knows the summary
but cannot tell which turn each fact came from. An index of "summary came from
messages 1-40" would let a later turn ask for detail.

**Shell commands do not trigger nested instructions.** `cat docs/x` leaves
`docs/AGENTS.md` unloaded, because only the `cwd` argument is checked. The model
usually touches the same files through the file tools as well.

# Orchestration

**Subagents cannot share results.** Siblings of the same parent have no scratchpad
in common; everything must pass through the parent's context. A shared workspace
convention (or a small shared file) would let them divide labour better.

~~**`research` does not deduplicate or rank.**~~ Dedup is done: identical
(normalised) branch answers fold into a pointer to the first branch. Ranking
remains open — a weak branch still counts as much as a strong one, and
near-duplicates with different wording are not caught.

**Virtual models have no review and no takeover.** Both were outlined, to be detailed once
the current stage has been used:

- *Review*: after a turn that changed something, a decision model answers `skip`, `local`
  or `unsure`, and `unsure` asks the advisor. Findings go back to the driver, at most twice.
- *Takeover*: if the driver is still stuck after advice, the remote model drives the rest
  of the turn, up to an iteration limit. Off unless configured, because it sends the whole
  conversation. Reasoning text is removed if the remote endpoint does not accept it.

**Delegation is off by default with no discovery.** `delegate.peers` is an explicit
list. There is no way for the harness to find ACP agents already running on the
machine.

# Protocol

**MCP servers are used for tools only, and not reconnected.** Prompts and resources
are ignored, a changed tool list is not picked up, and a server that dies stays gone
until the session is reopened. All tool descriptions are sent with every request; with
many servers, a search tool that loads them on demand would save context.

**A SIGKILL of the harness can leave an MCP server running**, if that server ignores
its closed input. `PR_SET_PDEATHSIG` would fix it, but it fires when the starting
*thread* ends, which is unsafe on a thread pool.

**Images and audio are refused.** ACP defines prompt capabilities for both; the
harness advertises text (plus resource links) and reports anything else as
ignored. Multimodal input would need a model-facing path for binary content.

**`session/cancel` during a permission prompt.** The token cancels the turn, and
the approval has its own timeout, but the interaction between the two — a
cancellation arriving while the user is deciding — is worth a dedicated test.

# Operations

~~**No integration test suite.**~~ Done: `tests/acp_integration.rs` drives the
real binary over ACP stdio against a scripted OpenAI-protocol endpoint
(`tests/common/mod.rs`), hermetically. Covered: a full prompt → tool call →
permission → file → second turn round trip; cancel mid-command; `session/load`
replay in a fresh process; nested `AGENTS.md` loading and its survival across a
restart; instructions and skills inside `task` and `research`; loading a user
skill; and overflow → forced compaction → retry, asserting
the summariser request went out non-streaming. Every blocking bug so far was a
wiring bug, which is exactly what this suite exercises.

**Two clippy warnings are tolerated, not resolved:** `src/agent/mod.rs:436`
(complex `Pin` type) and `src/llm/client.rs:120` (field reassignment). Both are
defensible; both deserve either an explanatory comment or a `type` alias so the
warning list stays meaningful.

# Related

- [State](/state.md) — what is actually done versus pending.
- [Invariants](/invariants.md) — constraints any change here must respect.
