---
type: Pitfalls
title: Known pitfalls
description: Concrete traps that cost real debugging time, with the symptom and the fix for each.
tags: [pitfalls, debugging, must-read]
generated:
  by: process:okf-migrate
  at: 2026-12-29T17:49:17Z
---

# The ACP permission deadlock

**Symptom.** The client shows a permission prompt; nothing happens; the turn
never completes. A prompt that needs no approval works fine.

**Cause.** The turn was awaited inside the `session/prompt` handler, so the
dispatch loop is busy and cannot route the client's permission answer.

**Fix.** `connection.spawn(...)` the turn, return from the handler immediately,
and arm a fresh cancellation token per turn.
See [the ACP permission deadlock](/invariants.md#the-acp-permission-deadlock).

# ACP wire-format traps

| Trap | Detail |
|---|---|
| `RequestPermissionOutcome` serde tag | It is `tag = "outcome"`, so the response payload is **nested**: `{"outcome":{"outcome":"selected","optionId":"allow_once"}}` |
| `session/load` cannot be pipelined | Sending it right after `initialize` is rejected by the SDK; wait for the initialize response |
| `ProtocolVersion` location | At the crate root, not under `schema::` |
| `ByteStreams::new(outgoing, incoming)` | Write side first. tokio pipes need the `tokio-util` `compat` adapters |
| stdout is the protocol | Logs must go to stderr. `main` sets the tracing writer to stderr with ANSI off |

# Sandbox mount traps

| Trap | Detail |
|---|---|
| `/bin`, `/sbin`, `/lib*` are symlinks | `--ro-bind` over them hides the real tree; they need `--symlink`, and `/lib64` is required or nothing executes |
| Probe and real run must agree | Both call the same `mount_plan()`; a probe that builds a different sandbox proves nothing |
| `unshare --net` is not a filesystem sandbox | It isolates IP only. Commands could still read `/run/docker.sock` and the session D-Bus socket, which is a route to host root. This is why the answer is bubblewrap, not `unshare` |
| No network inside the sandbox | Any test binding `127.0.0.1` fails unless `console.allow_network = true` |

# Rust and tooling traps

| Trap | Detail |
|---|---|
| `Send` cycle in the turn loop | `drive → fan_out → run_branch → drive` needs a boxed future (`DriveFuture` type alias) |
| `PATH` in tests | Use `path_lock()` (tokio `Mutex` + `OnceLock`), never a `std::sync::Mutex` held across `.await` |
| rustup not on `PATH` | Every shell needs `export PATH="$HOME/.cargo/bin:$PATH"` |
| `cargo fmt` missing | rustfmt is not installed in this toolchain; do not assume it |
| `clippy --fix` deletes test-only imports | It strips "unused" imports that `#[cfg(test)]` modules use; move such imports into `mod tests` |
| `pkill -f <pattern>` | It can match its own shell and kill the command. Use a background process handle instead |
| `/tmp` is wiped between sessions | Keep any needed asset inside the repo |

# URL and HTTP traps

| Trap | Detail |
|---|---|
| `Url::host_str()` and IPv6 | It returns the literal *without* brackets, which does not parse as an `IpAddr`, so an SSRF check silently skipped IPv6 literals. Use `Url::host()` and match the `Host` enum |
| `::ffff:127.0.0.1` is loopback | IPv4-mapped, NAT64 (`64:ff9b::/96`), 6to4 (`2002::/16`) and Teredo (`2001::/32`) all embed an IPv4 address; each must be unwrapped before judging it |
| Lowercasing a document per candidate | `rest.to_ascii_lowercase().find(...)` inside a loop is quadratic on nested markup |

# Test-harness traps

| Trap | Detail |
|---|---|
| `scripts/acp_smoke.py` makes its own workspace | A `cd` before it is useless; the prompt itself must create the fixtures |
| Text-only prompts hide the deadlock | A smoke test that never triggers a tool call proves nothing about approval routing |

# Environment traps that hide bugs

These are the reason a bug can survive a passing test suite.

| Trap | Detail |
|---|---|
| Tests run on tmpfs | `cargo test` uses `TMPDIR` for scratch workspaces, which is tmpfs here. tmpfs does not reuse inode numbers, so an ext4 delete-then-symlink race cannot reproduce — and the test "proving" it was closed proved nothing |
| This checkout is not under `$HOME` | The workspace lives under `/run/media`, so a mount-plan bug that makes every home-directory project read-only is invisible. Reproduce mount ordering by replaying the plan in `bwrap` against a directory under `/home` |
| Flag inspection is not behaviour | A mount plan can look correct and behave wrongly: the last bind over a path wins, so ordering matters and comparing argument lists cannot see it. Assert the outcome (a write succeeds), not the arguments |

A useful check before trusting a green suite: does the test run in the same
environment as the bug? If not, the test is a hypothesis, not a proof.

# Configuration traps

| Trap | Detail |
|---|---|
| TOML has no `null` | "Unset" must be the default value. `temperature` defaults to `None` so a config file that wants sampling sets it explicitly |
| `deny_unknown_fields` everywhere | A typo in a config key is a startup error, not a silently ignored line — keep it that way |

# Related

- [Invariants](/invariants.md) — the rules derived from these traps.
- [Build and test](/operations/build-and-test.md) — commands that already account for the environment quirks.
