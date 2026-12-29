---
type: Invariants
title: Invariants
description: Constraints that must hold. Each one exists because breaking it produced a real bug that was already fixed once.
tags: [invariants, safety, must-read]
timestamp: 2026-12-29T16:59:55Z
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
  delete-then-symlink can produce an identical `(dev, ino)`. The file *type* must
  be part of the comparison, write and edit must refuse a symlink outright, and
  the open must use `O_NOFOLLOW`. See
  [review finding 2](/operations/review-2026-12-29.md#high).

# Approval

**The command allowlist ships empty.** Allowlisting is an exact command plus
plain arguments, and any shell metacharacter, newline, quote, backslash, or glob
disqualifies a line. Prefix matching is not a safety boundary when the string is
handed to `sh`: `ls; rm -rf ~` shares a prefix with `ls`.

Anything that can mutate state is gated: write, edit, delete, and execute. Reads
and fetches are gated only under `approval = "always"`.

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

# Tool output

**Truncation keeps head and tail**, with two-thirds of the budget on the tail. A
head-only clamp silently cuts the error out of a long build log, which turns a
fixable failure into a mystery.

# Context

**A compaction split never lands inside a tool exchange.** An assistant message
carrying `tool_calls` and the `role: "tool"` results that answer it must stay
together; separating them produces a request the API rejects.

**But a split must always find something to drop.** A rule that walks back over
every consecutive tool exchange degenerates to index 0 on a tool-heavy run, and
then compaction silently never fires. An assistant message at the split index
already keeps its own results, because those results come *after* it — so the
extra walk-back is both unnecessary and harmful. Verified failure:
`safe_split_index` returned 0 on 81 messages with 40 tool exchanges
([review finding 1](/operations/review-2026-12-29.md#critical)).

Compaction must also **restore drained messages when the turn is cancelled** —
cancellation is a turn ending, not a failure to fall back from.

# Estimation

The token estimate **includes the system prompt and tool schemas**, because a
budget that ignores them is off by thousands of tokens. It is still an estimate;
the endpoint is the authority, which is why a context-overflow error triggers one
forced compaction and retry.

# Testing

Tests that mutate `PATH` must take `path_lock()` (a tokio `Mutex` behind an
`OnceLock`), not a `std::sync::Mutex` held across an `.await`.

# Related

- [Pitfalls](/pitfalls.md) — the concrete traps behind several of these rules.
- [Policy module](/modules/policy.md) — where containment is implemented.
