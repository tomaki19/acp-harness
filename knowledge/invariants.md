---
type: Invariants
title: Invariants
description: Constraints that must hold. Each one exists because breaking it produced a real bug that was already fixed once.
tags: [invariants, safety, must-read]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-30T17:11:37Z
---

# Why this file exists

Every rule below was learned by finding the bug the hard way. They are not style
preferences. If a change violates one, the change is wrong, even if its tests pass.

# The ACP permission deadlock

**A turn must run in `connection.spawn(...)` and the request handler must return
immediately.** Never `await` a turn inside an `on_receive_request` handler.

The SDK's dispatch loop processes one handler at a time. A turn blocks waiting
for the user to answer a permission request, and that answer arrives on the same
connection the loop is not currently reading. Awaiting the turn inside the
handler therefore deadlocks on the *first* tool call that needs consent — and a
text-only prompt still passes, which is what makes it easy to miss.

The harness also arms a **fresh** cancellation token per turn. A token that was
cancelled once can never be un-cancelled; reusing one would cancel every
subsequent turn in the session.

# Path containment

**Every filesystem tool routes through `policy::Workspace`.** Do not add a
filesystem access path that bypasses it.

- Traversal (`..`) is collapsed lexically before use, and the result must start
  with a canonical workspace root.
- The **unresolved tail** of a not-yet-existing path is walked with
  `symlink_metadata` (lstat), not `Path::exists()`. `exists()` follows symlinks
  and reports a *dangling* link as absent, which would let a write follow that
  link out of the workspace. A cloned repository can ship such a link, and the
  approval prompt would show only the harmless-looking name.
- Deletion resolves the **parent** and keeps the last component as a name, so
  deleting a symlink unlinks the link rather than the tree it points at.
- `verify_unchanged` re-checks `(device, inode)` after the approval wait and
  immediately before a write, edit, or delete. A file swapped for a symlink in
  that window is refused.
- **An inode pair alone is not enough.** ext4 reuses freed inode numbers, so
  delete-then-symlink can produce an identical `(dev, ino)`. `Identity` therefore
  carries the entry type, size, and timestamps as well; a symlink is refused
  outright; and the parent must canonicalise to itself. A remaining gap: the open
  itself is not yet `O_NOFOLLOW` — see
  [open questions](/operations/open-questions.md).
- **An edit must re-read what it is about to overwrite.** `edit_file` reads the
  file, waits for approval, then writes. An editor saving in place keeps the
  inode, so identity alone would pass. The content is re-read after approval and
  the edit is refused if it moved.

# Instructions and skills

**Text from a repository steers the model and never grants anything.** No
approval, containment, or sandbox decision may read `AGENTS.md` or a skill.

- `AGENTS.md` resolves through `Workspace`, and a link must keep the extension:
  `AGENTS.md -> .env` would otherwise send a secret to the endpoint unasked.
- Only as much of `AGENTS.md` is read as fits the limit. It is loaded without any
  tool call, so a huge file in a clone would otherwise exhaust memory.
- Files under `SKIP_DIRS` are never instructions. Reading a dependency must not
  put its author's text in the system prompt.
- The `skill` tool is the one tool that reads outside the workspace. It uses a
  `Workspace` rooted at the skill's folder and refuses if that folder no longer
  resolves to itself, since it may have been swapped for a link.
- User skills win name clashes, so a repository cannot replace one.

# Virtual models

- **Without `[[virtual_models]]` the requests do not change.** Pinned by
  `requests_are_unchanged_without_virtual_models`. (One general fix came with it: an
  empty `api_key` sends no `Authorization` header instead of an empty one.)
- **A decision never reaches approval, containment, or the sandbox.** It only
  chooses whether the advisor is asked.
- **No decision means local.** An unclear, slow, or failed answer must never cost a
  remote call.
- **No call to the advisor without a visible tool call** that names the model and
  the reason. Limits are checked in `consult` itself, whoever asks.
- **Advice is added after a whole batch of results**, or the transcript is no
  longer well-formed.

# Approval

**The command allowlist ships empty.** Allowlisting is an exact command plus
plain arguments, and any shell metacharacter, newline, quote, backslash, or glob
disqualifies a line. Prefix matching is not a safety boundary when the string is
handed to `sh`: `ls; rm -rf ~` shares a prefix with `ls`.

**A prompt shows what will happen.** Writes and edits carry their content, and an
"always" answer covers a command only in the directory it was given for. A peer's
request is answered with an option the peer offered, never a wider one.

Anything that can mutate state is gated: write, edit, delete, and execute. Reads
and fetches are gated only under `approval = "always"`.

# MCP servers

- **Every call goes through the gate as `Execute`.** Annotations such as
  `readOnlyHint` are written by the server and decide nothing.
- **Tool names start with `mcp__`**, so a server cannot replace a built-in tool.
- **The harness's key is not passed on.** `HARNESS_API_KEY` is removed from a
  server's environment.
- **A relative program is resolved where the harness runs, not in the workspace**, or
  a cloned repository could supply it.
- **Servers end with the harness.** Closing their input is not enough for all of
  them, so `stop_all` signals their process groups, waits two seconds, and kills what
  is left. Every way out of `serve` calls it.

# Session modes

**Plan mode changes nothing, whatever `console.approval` says.** Its list names the
tools that are allowed, never those that are not.

# Sandbox

**If `bwrap` is unavailable, `run_command` refuses.** It never falls back to an
unsandboxed shell. Failing closed is the point.

The mount plan is the boundary, and two details in it are load-bearing:

- **Never `--ro-bind` over the `/bin`, `/sbin`, or `/lib*` symlinks.** On a
  merged-`/usr` system those are symlinks, and binding over them hides the real
  tree. They must be recreated with `--symlink`, and `/lib64` must exist or
  nothing executes at all.
- The availability probe and the real invocation must share `mount_plan()`. A
  probe that builds a different sandbox than the one used is not a probe.

**Credentials in `$HOME` are covered up.** The sandbox has no network by default,
but command output goes to the model, so a readable key is a leaked key.

# Keys

**A key goes only to the server it was configured for.** A backend inherits the
`[llm]` key only on the same scheme, host and port.

# Tool output

**Truncation keeps head and tail, and which end gets the budget depends on the
tool.** Command output is tail-heavy (two thirds), because a build failure is the
last line and a head-only clamp turns a fixable failure into a mystery. Documents,
file contents, and search hits are head-first, because the content is at the top
and a footer is not worth the budget; they end with a note on how to page.

**Every result that enters history is bounded.** `ToolOutcome::clamp` covers what
the registry runs, but `task`, `research`, `delegate`, and `consult` produce their
answers in the agent loop and used to enter history at whatever size they had —
a subagent's essay or a research digest was then re-sent on every request for the
rest of the session. `clamp_produced_here` closes that hole with the same budget
and a marker that does not promise a paging affordance the result lacks.

# Context

**A compaction split never lands inside a tool exchange.** An assistant message
carrying `tool_calls` and the `role: "tool"` results that answer it must stay
together; separating them produces a request the API rejects.

**But a split must always find something to drop.** A rule that walks back over
every consecutive tool exchange degenerates to index 0 on a tool-heavy run, and
then compaction silently never fires. An assistant message at the split index
already keeps its own results, because those results come *after* it — so the
extra walk-back is both unnecessary and harmful. Only walking back over `tool`
messages is correct. Pinned by `a_tool_only_run_can_still_be_compacted`, which
fails on 81 messages with 40 tool exchanges if the extra loop returns.

**A split must not lose the task or open on an assistant message.** The latest user
request goes back to the front of the history; strict chat templates also need a
user message there.

Compaction must also **restore drained messages when the turn is cancelled** —
cancellation is a turn ending, not a failure to fall back from.

# Estimation

The token estimate **includes the system prompt and tool schemas**, because a
budget that ignores them is off by thousands of tokens. It is still an estimate;
the endpoint is the authority, which is why a context-overflow error triggers one
forced compaction and retry.

Two rules keep that estimate honest:

- **Notes and the summary must not be counted twice.** They are rendered into the
  system prompt, which the caller already charges for as `fixed_overhead`.
- **A rate limit is not an overflow.** Its wording mentions tokens too, and
  compacting to fix one throws context away for nothing.
- **Reasoning traces are trimmed before the estimate, not after.** Every request
  re-sends the whole message list, so only the newest
  `limits.keep_reasoning_messages` traces stay; dropping them later would let
  compaction fire early on tokens the endpoint never sees.

# The transcript must stay well-formed

**Every announced tool call gets exactly one result.** Returning from the middle of
a batch — on cancellation, for instance — must synthesise results for the calls
that never ran. A strict endpoint rejects every later request in the session
otherwise, and the failure appears long after its cause.

**An answer that was cut off is never a finished one.** Its tool calls are dropped,
it is marked in the history, and a lost connection is not `EndTurn`.

**A batch of calls costs one iteration.** The budget counts model calls, so
everything in one assistant message runs before the next request. Batching is
therefore the only way a long turn stays inside `max_iterations`, which is why
the system prompt asks for it.

**A retry must never replay emitted output.** Once any delta reached the client,
the turn cannot be restarted without duplicating it, so overflow recovery only
applies before the first token.

# Testing

Tests that mutate `PATH` must take `path_lock()` (a tokio `Mutex` behind an
`OnceLock`), not a `std::sync::Mutex` held across an `.await`.

# Related

- [Pitfalls](/pitfalls.md) — the concrete traps behind several of these rules.
- [Policy module](/modules/policy.md) — where containment is implemented.
