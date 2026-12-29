---
type: Project State
title: Current state
description: Branch, commit, test status, and what remains open, as of the last knowledge-base update.
tags: [status, handover]
timestamp: 2026-12-29T17:49:17Z
---

# Where the work stands

| Fact | Value |
|---|---|
| Branch | `main` |
| Latest commit | `c8b9cf7` — "Fix the remaining review findings" |
| Before that | `e8f89c9` (six blocking review findings), `5fd3958` (gap-closing pass + knowledge base), `f734aa2`, `12e07e8` |
| Uncommitted | nothing except a pre-existing, unrelated `.ignore` from the `graft` tooling |
| Tests | 110 passing, 0 failing |
| Clippy | one pre-existing warning (`src/llm/client.rs:120`, field reassignment) |
| Live end-to-end | `python3 scripts/acp_smoke.py` passes: `end_turn`, 3 iterations, file written and read back |

The eight agent shapes were implemented in `f734aa2`; see
[eight shapes coverage](/shapes.md). The gap-closing pass is `5fd3958`. The
review findings — 18 of them — were all addressed in `e8f89c9` and `c8b9cf7`.

# What the review changed

An independent review of the gap-closing pass found 18 findings, one critical
and five high. All of them are fixed and pinned by tests. The full record,
including which fixes the review judged correct, is in
[review record, 2026-12-29](/operations/review-2026-12-29.md).

The most consequential: **compaction never fired on a tool-heavy run.**
`safe_split_index` walked back over every consecutive tool exchange, so a run of
one user message plus N tool exchanges always produced a split of 0. Every long
agent loop hit "context is full but nothing further can be compacted". It is
now pinned by `a_tool_only_run_can_still_be_compacted`.

Three findings only showed up in environments the tests could not reach:

- **`$HOME` mount order** made every project under the home directory read-only
  inside the sandbox. This checkout lives under `/run/media`, so the bug was
  invisible here; it was reproduced by replaying the mount plan in `bwrap`.
- **ext4 inode reuse** defeated the approval-time identity check, and the test
  for it ran on tmpfs, which does not reuse inodes.
- **`delegate`** polled the ACP connection future by never polling it at all, so
  every delegation timed out against a healthy peer.

# What is genuinely left

Nothing blocking. These are the honest limits, not defects:

- **Time-of-check/time-of-use is narrowed, not closed.** A race between
  `verify_unchanged` and the syscall is still possible. Closing it needs
  directory-handle access (`openat2` with `RESOLVE_BENEATH`, or `cap-std`).
  See [open questions](/operations/open-questions.md).
- **The default approval policy does not gate reads and fetches.** Deliberate,
  and the reason the SSRF guard and workspace roots carry weight.
- **Token estimation is character-based.** It now counts the system prompt and
  tool schemas and no longer double-counts notes, but it is still an estimate.
- **Integration coverage is one scenario.** A single-process ACP client covering
  approval, cancel mid-turn, two concurrent sessions, and `session/load` replay
  would catch the class of bug the permission deadlock belonged to. Nothing like
  it exists yet.

# Suggestions for the next pass

1. **Add the missing integration tests.** This is the highest-value gap. Every
   blocking bug found so far was a wiring bug, not an algorithm bug.
2. **Directory-handle filesystem access**, which would let `verify_unchanged`
   stop being a narrow race window and become a real capability.
3. **A mock OpenAI endpoint** for the overflow and cancellation paths. The
   retry logic is now careful, and only unit tests guard it.

# If you are picking this up

1. Read [invariants](/invariants.md) and [pitfalls](/pitfalls.md) first.
2. Run the baseline in [build and test](/operations/build-and-test.md).
3. Note the two traps that hid real bugs: tests run on tmpfs, and this checkout
   is not under `$HOME`. A test can pass precisely because it avoids the
   environment where the bug lives.
