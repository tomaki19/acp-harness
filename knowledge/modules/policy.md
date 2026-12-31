---
type: Module Reference
title: policy module
description: Workspace containment, path resolution, the approval policy, and the command allowlist — the single choke point for filesystem and execution safety.
resource: src/policy.rs
tags: [policy, safety, module]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-31T09:57:00Z
---

# Purpose

`src/policy.rs` answers two questions and nothing else:

1. **May this path be touched?** — `Workspace`.
2. **Must the user be asked?** — `needs_approval` and `command_allowlisted`.

Every filesystem tool routes through here. There is no second way in.

# `Workspace`

| Method | Contract |
|---|---|
| `new(cwd, extra_roots)` | Canonicalises every root; a missing or non-directory root is a startup error |
| `primary()` | The root used for relative paths and for display |
| `resolve(requested)` | Canonical path inside a root, or an error |
| `resolve_to_read(requested)` | As `resolve`, and also inside the one extra folder given by `with_readable` |
| `is_secret(path)` | `is_secret_path` for the part inside a root |
| `resolve_for_unlink(requested)` | The *name* to unlink, with the parent validated |
| `snapshot(path)` | An `Identity` via `symlink_metadata`, or `None` if absent |
| `verify_unchanged(path, expected)` | Re-checks the snapshot after the approval wait |

`Identity` is deliberately more than `(device, inode)`: it carries the entry type,
size, and timestamps. ext4 hands a freed inode number to the next file created in
that directory, so a deleted file replaced by a symlink can reproduce the inode
pair exactly. The type is what catches that substitution; the timestamps and size
catch an in-place rewrite.

## `resolve` in order

1. Reject a NUL byte.
2. Join to the primary root if relative, then `normalise` (collapse `.` and `..`)
   **lexically**, without touching the filesystem.
3. If the result canonicalises, it must start with a root — done.
4. Otherwise walk the unresolved tail from the root down, component by
   component, with `symlink_metadata`:
   - a symlink is followed once, canonicalised, and must land inside a root;
     a **dangling** link is rejected outright;
   - more than 16 symlinks is an error;
   - the first missing component means the rest is creation, which is fine as
     long as it stays lexically inside (`..` is already gone).

Step 4 is why `Path::exists()` is not used: `exists()` follows symlinks and calls
a dangling link *absent*, which would let a cloned repository ship a link whose
name looks harmless and whose target is outside the workspace.

## `resolve_for_unlink`

Resolves the **parent** with the full checks and keeps the last component as a
name. Deleting `link` unlinks `link`, not the tree it points at. The name may not
be `.` or `..`, and the entry must exist.

## `verify_unchanged`

```rust
pub fn verify_unchanged(&self, path: &Path, expected: Option<(u64, u64)>) -> Result<()>
```

Called after the approval wait and immediately before a write, edit, or delete.
It re-reads `(dev, ino)` and fails if the entry was replaced or disappeared, then
canonicalises the parent and confirms the whole path is still inside a root.

**This narrows the time-of-check/time-of-use window; it does not close it.** A
race between this check and the syscall is still possible, and the final open is
not yet `O_NOFOLLOW`. Closing it needs directory-handle access — `openat2` with
`RESOLVE_BENEATH` or `cap-std` — which is not used yet. See
[open questions](/operations/open-questions.md).

# Approval policy

```rust
pub fn needs_approval(policy: ApprovalPolicy, action: Action, trusted: bool) -> bool
```

| `console.approval` | Asks for |
|---|---|
| `never` | nothing — tests only |
| `on_write_or_execute` (default) | `Write` and `Delete` always, everything else unless `trusted` |
| `always` | everything, including `Read`, `Search`, `Fetch` |

`Action` is `Read | Write | Delete | Execute | Search | Fetch`. The caller says what is
trusted: an allowlisted command, a host in `browser.allowed_domains`, and reading a file
that `is_secret_path` does not recognise.

`is_secret_path` judges by name only: `.env` and its variants but not `.env.example`,
key and certificate files, `credentials.json` and the like, `.git/config`, `.docker/config.json`, and anything
in `.ssh`, `.aws`, `.gnupg`, `.azure` or `.kube`. A secret in a file with an ordinary
name is not noticed, which is why fetches ask as well.

# Session modes

`SessionMode` is what the user picked in the client; `ModeCell` shares it with a
running turn.

| Mode | Effect in `ToolRegistry` |
|---|---|
| `Ask` (`default`) | `console.approval` decides |
| `AcceptEdits` | `gate` skips the prompt for `write_file` and `edit_file` |
| `Plan` | `refused_by_mode` refuses everything not on its list of reading tools, and leaves it out of the definitions. Commands run with the workspace read-only and offline. `propose_plan` ends it |
| `Auto` | As `AcceptEdits`; sandboxed commands run unasked behind a [guard](/modules/tools.md#unattended-commands); `Need::Review` may be cleared by the model of `[auto]` |
| `DontAsk` | `gate` refuses instead of asking, also for a peer agent (`ModeApprover`) |

- `AcceptEdits` still asks for a path with a part starting with a dot. Such files
  configure programs outside the sandbox: `.git/hooks` runs at the next commit.
- `Plan` holds even under `approval = "never"`. It is a list of what is allowed, so a
  new tool is refused until someone thought about it.
- `Auto` always asks for a command that `names_secret` or `discards_work` recognises:
  `rm`, `git reset --hard`, `git clean -f` and the like. Both read only the text of the
  command. They are there to ask in time, not to contain it; that is the sandbox's job.
- `Auto` does not ask about reads and searches even under `approval = "always"`, and under
  `never` even `DontAsk` refuses nothing: only what would be asked is refused.
- Modelled on [Claude Code's modes](https://code.claude.com/docs/en/permission-modes),
  with two deliberate differences: `Auto` asks where Claude Code blocks, and there is
  no mode that skips every check (`approval = "never"` exists for tests).

# Command allowlist

```rust
pub fn command_allowlisted(allowlist: &[String], command: &str) -> bool
```

The list is **empty by default**. The check is exact command equality, or an
allowlisted command followed by plain arguments. A command line is disqualified
entirely if it contains:

- any shell metacharacter: `; & | $ ` > < ( ) { } * ? [ ] ~ !`
- a newline or carriage return
- a double quote, single quote, or backslash

Quoting is rejected rather than parsed, so there is no quoting variant to get
wrong. This is not decoration: the string is handed to `sh -c`, so a prefix match
alone would let `ls; rm -rf ~` and `ls $(cmd)` run without approval.

# Tests

Coverage includes traversal, absolute paths outside the roots, symlink escapes,
dangling-symlink leaves, unlink resolving the link rather than its target,
chained and substituted commands, empty allowlists, a path swapped for a symlink
after approval, creating a new file not counting as a change, and a vanished file
failing verification.

# Skill folders

The `skill` tool builds a separate `Workspace` rooted at one skill's folder. The
session's own workspace never gains the user's skill directories as roots, so no
other tool can reach them. See [invariants](/invariants.md#instructions-and-skills).

# Related

- [Invariants](/invariants.md#path-containment) — the rules this implements.
- [Tools module](/modules/tools.md) — the callers.
