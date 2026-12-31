---
type: Project State
title: Current state
description: Branch, commit, test status, and what remains open, as of the last knowledge-base update.
tags: [status, handover]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-31T09:57:00Z
---

# Where the work stands

| Fact | Value |
|---|---|
| Branch | `main` |
| Latest feature | Auto and don't-ask modes, plans that are approved and carried out, an optional model for auto mode |
| Before that | Consent for fetches and secrets, a hidden home directory, saved tool output, parallel subagents, and scored search (`improve`) |
| Earlier still | MCP servers from the client, session modes, slash commands (`af0ecc1`) |
| Then | Virtual models, `010ff86` to the commit that documents them. Review and takeover are only outlined, in [open questions](/operations/open-questions.md) |
| Earlier | `fceb946` (`AGENTS.md` and skills), `ad8964b` (model detection), `66a3b50` (tolerate `session/set_model`), `b63775c`, `c89edce` (packaging), `e823033`/`ea751cc` (review fixes) |
| Tests | 193 unit and main + 59 integration, 0 failing |
| Clippy | one known warning (complex `Pin` type) |
| Live end-to-end | `python3 scripts/acp_smoke.py` passes: `end_turn`, 3 iterations, file written and read back; `paseo provider diagnostic acp-harness` reports `models=9` from the live Lemonade catalog |

Features named after the eight agent shapes came with `a6a4e1a`. How far they match the
talk is judged in [eight shapes coverage](/shapes.md). The gap-closing pass is `70f8e89`. The
review findings — 18 of them — were all addressed in `e823033` and `ea751cc`.
Model detection across backends, advertised to clients as a session config
option, is `ad8964b`; see [agent module](/modules/agent.md#model-selection) and
[config module](/modules/config.md#backends).
Virtual models assign roles to several models; see
[agent module](/modules/agent.md#virtual-models). Measured on 2026-12-30 with
`--check-decisions`, 20 examples per question: `qwen3.5-4b-FLM` 19 and 20 correct,
median 1 s; `granite-4.2-8b` 18 and 20, median 0.2 s. The examples are clear-cut, so
real use will score lower.
`AGENTS.md` files and agent skills are supported since `fceb946`; see
[agent module](/modules/agent.md#project-instructions).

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

# Local installation on this machine

The harness is installed for the user and configured in two profiles:

| What | Where |
|---|---|
| Binary | `~/.local/bin/acp-harness` (on `PATH`), from the release build |
| Default profile | `~/.config/acp-harness/config.toml` — the local Lemonade server, `Inkling-2-Mini-GGUF-modelscope-UD-Q4_K_XL`, verified live |
| Mistral profile | `~/.config/acp-harness/config-mistral.toml` — `https://api.mistral.ai/v1`, model `mistral-small-latest` |

A third profile, `config-hybrid.toml`, defines `virtual/fast`: `deepseek-v4-1-flash-1017`
at Mistral drives, `qwen3.5-4b-FLM` on the local NPU decides, `zai-glm-5-3` at Mistral
advises. Why the driver is remote is measured in
[live endpoint](/operations/live-endpoint.md#local-or-remote).

The Mistral profile's key works. Use the profile with
`acp-harness --config ~/.config/acp-harness/config-mistral.toml` or the
`HARNESS_CONFIG` variable.

All three profiles are registered in Paseo (`~/.paseo/config.json` under
`agents.providers`) as `acp-harness`, `acp-harness-mistral` and `acp-harness-hybrid`, each running
the binary with its own `--config`. `paseo provider diagnostic acp-harness`
reports Ready. A launch through Paseo exposed that Paseo pins a model by
sending `session/set_model`, which the vendored ACP SDK predates; the harness
now acknowledges that instead of failing the launch
(commit `66a3b50`). The model id chosen in the Paseo UI is recorded but not
obeyed — the harness's model comes from its config file.

Verified: `--check` passes against Lemonade (streaming and tool calling), the
Mistral config parses with the key redacted in `--print-config`, and a full ACP
turn against the installed binary reaches `end_turn`.

# What is genuinely left

Nothing blocking. The integration suite now exists (`tests/acp_integration.rs`,
hermetic: the real binary against a scripted endpoint), and research folds
duplicate branch answers. The honest limits that remain:

- **Time-of-check/time-of-use is narrowed, not closed.** A race between
  `verify_unchanged` and the syscall is still possible. Closing it needs
  directory-handle access (`openat2` with `RESOLVE_BENEATH`, or `cap-std`).
  See [open questions](/operations/open-questions.md).
- **Secrets are recognised by file name**, and a score can still be gamed; see
  [open questions](/operations/open-questions.md).
- **Token estimation is character-based.** It now counts the system prompt and
  tool schemas and no longer double-counts notes, but it is still an estimate.
- **Integration coverage is 53 scenarios**, not exhaustive: no two concurrent
  sessions yet, and no image or audio prompt path. Extending
  `tests/acp_integration.rs` is cheap now that the mock endpoint exists.

# Suggestions for the next pass

1. **Extend the integration suite**: two concurrent sessions, a prompt that
   mixes tool calls with text, and a denial (rather than approval) of a
   permission request mid-turn.
2. **Directory-handle filesystem access**, which would let `verify_unchanged`
   stop being a narrow race window and become a real capability.

# If you are picking this up

1. Read [invariants](/invariants.md) and [pitfalls](/pitfalls.md) first.
2. Run the baseline in [build and test](/operations/build-and-test.md).
3. Note the two traps that hid real bugs: tests run on tmpfs, and this checkout
   is not under `$HOME`. A test can pass precisely because it avoids the
   environment where the bug lives.
