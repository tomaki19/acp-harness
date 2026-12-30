---
type: Runbook
title: Build and test
description: The commands that build, test, and exercise the harness end to end, including the environment quirk that breaks every build without it.
tags: [runbook, build, test]
generated:
  by: process:okf-migrate
  at: 2026-12-29T18:26:00Z
---

# The one environment quirk

**rustup lives outside the default `PATH`.** Every shell needs:

```sh
export PATH="$HOME/.cargo/bin:$PATH"
```

Each `bash` invocation is a fresh process, so `cd` and exported variables do not
carry over. Use absolute paths in commands.

`cargo fmt` / rustfmt is **not installed** in this toolchain. Do not rely on it;
match the existing formatting by hand.

# Build

```sh
export PATH="$HOME/.cargo/bin:$PATH"
cd /run/media/develop/a5dcd67c-6502-4cbe-90f9-bc9ad6be94c0/workspaces/acp-harness
cargo build
```

Expected: `Finished dev profile`. The binary is `target/debug/acp-harness`.

# Unit tests

```sh
cargo test
```

Expected: **111 passed, 0 failed** (as of the last update; see
[state](/state.md)). Includes sandbox containment, path containment, clamping,
IPv6 filtering, closing-tag matching, compaction boundaries, and SSE frame
parsing.

# Integration tests

```sh
cargo test --test acp_integration
```

Expected: **4 passed, 0 failed**, in about a second, with **no live model**: the
suite spawns the real binary and drives it over ACP stdio against a scripted
OpenAI-protocol endpoint (`tests/common/mod.rs`). It covers the wiring that the
two worst bugs hid in — permission approval mid-turn, cancellation of a running
command, `session/load` replay after a restart, and the overflow → compact →
retry recovery. Extend this suite first when adding protocol-facing behaviour.

Running a subset while iterating:

```sh
cargo test browser      # the SSRF and HTML extraction tests
cargo test policy       # containment and allowlist
cargo test acp          # protocol adapter
```

# What the tests cannot catch

`cargo test` runs its temporary workspaces under `TMPDIR`, which on this machine
is tmpfs. Several filesystem properties differ from the primary workspace, which
is **ext4**:

- inode numbers are not reused immediately on tmpfs, so a delete-then-symlink race
  that passes on ext4 cannot reproduce in a test;
- nothing enforces the same ordering or fsync behaviour.

When a test is about inode identity or filesystem races, run it against the real
workspace too. A test written under `/tmp` that "proves" a race is closed may be
proving nothing — this is exactly how the inode-reuse bypass survived its own test
([review finding 2](/operations/review-2026-12-29.md#high)).

# Lint

```sh
cargo clippy --all-targets
```

Expected: one pre-existing warning, `src/llm/client.rs:120` (field reassignment).
Anything else is new.

# End-to-end over ACP

```sh
cargo build
python3 scripts/acp_smoke.py
```

The script spawns the binary over stdio as a minimal ACP client and exercises
initialize, `session/new`, `session/prompt`, streamed updates, a permission
request answered mid-turn, and optionally cancel.

```
python3 scripts/acp_smoke.py --prompt "..." --binary PATH --keep --cancel
```

Exit status 0 means the turn reached a stop reason. **This is the regression test
for the permission deadlock**: a handler that blocks stalls here instead of
completing. A text-only prompt passes even when the deadlock is present, so use a
prompt that forces a tool call — the default one writes and reads a file.

Gotcha: the script creates its **own** temporary workspace. A `cd` before it does
nothing, and the prompt itself must create any fixture it needs.

Expected shape of a good run:

```
prompt finished: stopReason=end_turn
permission prompts: 4
update kinds: {'agent_thought_chunk': ..., 'tool_call': ..., 'tool_call_update': ..., 'agent_message_chunk': ...}
```

# Endpoint checks

```sh
./target/debug/acp-harness --check           # probe the endpoint and model
./target/debug/acp-harness --print-config    # effective config, key redacted
```

Run `--check` before blaming the harness for a model failure: it distinguishes a
bad endpoint from a bad turn.

# Logging

`HARNESS_LOG=info` (or `debug`) switches the stderr log level. `HARNESS_WIRE_LOG=1`
echoes every JSON-RPC line to stderr, which is the fastest way to diagnose a
client integration. **stdout carries the protocol** — never print logs there.

# Sandbox prerequisite

```sh
sudo apt install bubblewrap    # or: pacman -S bubblewrap
```

Without `bwrap`, `run_command` refuses to run and the smoke test fails at the
command step. That is the intended behaviour, not a bug.

# Related

- [Packaging and installation](/operations/packaging.md) — building the distributable tarball.
- [Live endpoint](/operations/live-endpoint.md) — which model to test against.
- [Pitfalls](/pitfalls.md) — why some of these commands look unusual.
