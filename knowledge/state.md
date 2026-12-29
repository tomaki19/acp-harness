---
type: Project State
title: Current state
description: Branch, commit, test status, and the exact remaining work, as of the last knowledge-base update.
tags: [status, handover]
timestamp: 2026-12-29T16:59:55Z
---

# Where the work stands

| Fact | Value |
|---|---|
| Branch | `main` |
| Last commit | `f734aa2` — "Close the remaining agent shapes: persistence, delegation, parallel research" |
| Earlier commit | `12e07e8` — "Add acp-harness: a sandboxed local agent harness speaking ACP" |
| Uncommitted work | The whole gap-closing pass (see below) is **not committed** |
| Tests | 95 passing, 0 failing (`cargo test`) |
| Clippy | Clean except two pre-existing warnings in `src/agent/mod.rs:436` (complex `Pin` type) and `src/llm/client.rs:120` (field reassignment) |
| Live end-to-end | `python3 scripts/acp_smoke.py` passes: `end_turn`, 6 iterations, 4 permission prompts, file verified byte-for-byte |
| Review | Complete — 18 findings, 1 critical, 5 high. See [review record](/operations/review-2026-12-29.md) |

`git status` shows modifications to `Cargo.toml`, `Cargo.lock`, `README.md`,
`src/acp/mod.rs`, `src/agent/context.rs`, `src/agent/mod.rs`,
`src/llm/client.rs`, `src/policy.rs`, `src/tools/browser.rs`, `src/tools/mod.rs`.

# What the uncommitted pass does

Six gaps that were listed in the README "Known limitations" were closed. Each is
a real bug fix, not a rewrite; see [invariants](/invariants.md) for what must not
regress.

1. **Compaction now accounts for the fixed prompt.** The token estimate includes
   the system prompt and tool schemas, compaction takes a cancellation token and
   restores drained messages if the turn is cancelled, the summariser cap went
   from 1500 to 3000 tokens, and a provider context-overflow error triggers one
   forced compaction and retry. See [agent module](/modules/agent.md).
2. **Truncation keeps the tail.** `ToolOutcome::clamp` used to keep only the head
   of oversized tool output, which cut off the error at the end of a build log.
   It now keeps head and tail, with two-thirds of the budget going to the tail.
3. **HTML extraction is linear.** The tag-skipping loop lowercased the whole
   remaining document per skipped tag, which is quadratic on nested markup. It is
   now a linear case-insensitive scan, and conversion runs in `spawn_blocking`.
4. **IPv6 SSRF filtering is real.** The old check only rejected a few obvious
   prefixes, so `::ffff:127.0.0.1`, NAT64, 6to4 and Teredo all reached loopback.
   Only `2000::/3` minus special ranges is allowed, and embedded IPv4 forms are
   unwrapped and judged as IPv4.
5. **Approval races are narrowed.** Path resolution, the human approval wait, and
   the write were a time-of-check/time-of-use race. The resolved file's
   `(device, inode)` is captured before approval and re-checked immediately
   before the mutation.
6. **`resource_link` prompts are used, not dropped.** ACP requires every agent to
   support resource links; they now reach the model as `[resource: name <uri>]`.

# What is left

- **Nothing is committed.** Do not commit the pass as it stands: its review found
  blocking bugs.
- **The independent review is in.** It judged the six fixes: the IPv6 filter and
  the resource-link rendering are correct; compaction, TOCTOU, clamping policy, and
  HTML extraction are incomplete. It reported 18 findings, six of them
  high-severity or above. The full verdict is in
  [review record, 2026-12-29](/operations/review-2026-12-29.md).
- **One finding was reproduced independently**: `safe_split_index` returns 0 on a
  long tool-only run (81 messages, 40 tool exchanges), which means compaction can
  never fire during a single-prompt agent loop. This is the most important defect
  in the codebase right now — it defeats the compaction work that was just done.
- **The README limitations section** was updated to match the pass, but it
  understates what the review found. Update it again once the findings are fixed.

# Do this next, in order

1. Fix findings 1-6 from the review record: the compaction split, the inode
   bypass, `edit_file` overwriting a concurrent save, DNS rebinding, the `$HOME`
   mount order that makes a workspace under home read-only, and the unpolled
   `delegate` future.
2. Add the three tests the reviewer noted are missing: overflow retry, cancelled
   compaction, and an in-place edit during a pending approval.
3. Re-run `cargo test` and `python3 scripts/acp_smoke.py`, then commit.
4. Work through findings 7-13, then 14-18. Several need an
   [invariant](/invariants.md) strengthened, not just a code change.

# If you are picking this up

1. Read [invariants](/invariants.md) and [pitfalls](/pitfalls.md) first. They
   describe bugs that were already found and fixed once.
2. Run `cargo test` and `python3 scripts/acp_smoke.py` to confirm the baseline in
   [build and test](/operations/build-and-test.md).
3. Collect the outstanding review, address anything real, then commit.
