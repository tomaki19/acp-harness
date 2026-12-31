---
type: Module Reference
title: tools module
description: The tool registry and every tool's contract — filesystem, console, browser — plus the approval gate and output clamping.
resource: src/tools/
tags: [tools, module, safety]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-31T09:57:00Z
---

# Files

| File | Contents |
|---|---|
| `tools/mod.rs` | `ToolRegistry`, `ToolOutcome`, the approval gate, `write_file`, `edit_file`, `remove_path`, `run_command` wiring |
| `tools/fs.rs` | `read_file`, `list_dir`, `search_files` |
| `tools/shell.rs` | The bubblewrap sandbox and `run_command` |
| `tools/browser.rs` | `fetch_url`, the SSRF guard, HTML-to-text |

# Tool inventory

| Tool | Kind | Gated? |
|---|---|---|
| `read_file` | read, paged by `offset`/`limit` | for files that may hold secrets; all under `approval = "always"` |
| `list_dir` | read, optionally recursive | only under `always` |
| `search_files` | content search; skips files that may hold secrets | when such a file is named as the path; all under `always` |
| `write_file` | create or overwrite, makes parents | yes |
| `edit_file` | exact string replacement, `replace_all` | yes |
| `remove_path` | unlink or recursive delete | yes |
| `run_command` | shell inside the sandbox | yes |
| `fetch_url` | HTTP GET reduced to text | per site, unless in `browser.allowed_domains`; per page under `always` |
| `mcp__server__tool` | a tool of a client's [MCP server](/modules/mcp.md) | yes, as `Execute`; "always" covers the same arguments only |
| `skill` | read a skill or its bundled files, paged; offered only when a skill exists | only under `always` |
| `update_notes` | handled by the agent, not the registry | no |
| `task` | subagent, handled by the agent | no |
| `delegate` | ACP peer, handled by the agent | no |
| `research` | parallel fan-out, handled by the agent | no |
| `improve` | scored attempts in a scratch copy, handled by the agent; top level only | once to start, then per changed file |
| `consult` | asks the advisor of a virtual model; added by the agent only when there is one | no |
| `propose_plan` | shows the plan and changes the mode on approval; handled by the agent, only in plan mode | the user picks |

`ToolOutcome::rejected` marks a refusal by the user, which is an error for the model
but not a failure for stuck detection.

`execute` returns `unknown tool` for anything else, and the agent-handled
tools refuse to run through the registry so they cannot be called twice.

# The approval gate

```rust
async fn gate(&self, request: ApprovalRequest, need: Need) -> Option<ToolOutcome>
```

Returns the refusal, if it is one. `Need` says how much an action needs consent:
`Nothing` (only under `always`), `Review` (new sites, MCP tools, commands with network:
the model of `[auto]` may clear it in auto mode) or `Consent` (always the user).
`needs_approval` decides first; see [policy](/modules/policy.md#approval-policy). The
`detail` JSON is shown to the user, so it must name the *real* target — which is why a
resolved path is what gets checked, and why `verify_unchanged` runs after the wait.

The session's mode comes before that: plan mode refuses a tool before the gate. See
[session modes](/modules/policy.md#session-modes).

# Unattended commands

In auto and plan mode a command gets a `Guard`, unless the user consented to it by the
allowlist or because it names a secret or discards work
(`src/tools/guard.rs`), built from a walk through the workspace:

- Files that usually hold secrets are covered with `/dev/null`. `.git/config` is not,
  since git needs it.
- `.git/hooks`, `.git/config`, the same of submodules and bare repositories, and names
  such as `.vscode`, `.github` and `.husky` are read-only. Repository folders are mounts
  of their own, so that they cannot be renamed away.
- A mount cannot protect what does not exist, so the walk is repeated afterwards. The
  user is asked whether to keep what is new, and it is deleted if not. Something that was
  there before, was moved, or cannot be ruled out to have been there, is reported and
  never deleted. So is what changed while the question was open.

`node_modules`, `target` and the other `SKIP_DIRS` are not searched.

# `ToolOutcome::clamp`

Every result is clamped to `output_limit()`: `limits.max_tool_output_bytes` (32 KiB
default), or half the context window's number of tokens in bytes if that is less.
`ToolRegistry::shorten` first saves the whole result as `<session
store>/outputs/<session id>/<n>.txt` and names that file in the gap. At most 40 files
stay per session, and folders not used for a week are removed. `read_file` and `skill`
are not saved, since they can be paged.

**It keeps head and tail, and the share depends on the tool** (`Tail::Heavy`,
`Tail::Light`, or `Tail::Unpaged`):

| Tool | Strategy | Why |
|---|---|---|
| `run_command` | tail-heavy, two thirds | A build failure is the last line; head-only truncation turns a fixable failure into a mystery |
| `read_file`, `skill` | head-first, a quarter tail | Content is at the top. These end with a note on how to page |
| everything else | as above, without the note | There is no offset to continue from; the saved file is named instead |

Boundaries are adjusted to UTF-8 character boundaries, and the gap is marked with
`… [N bytes omitted] …`.

# Filesystem tools

All go through `Workspace::resolve` (or `resolve_for_unlink` for deletion), so
containment is enforced once. See [policy](/modules/policy.md).

| Detail | Behaviour |
|---|---|
| Paging | `read_file` reports total line count and the window it returned |
| Listing | A recursive listing puts children under their folder and stops at 2000 rows overall |
| Approval | Write and edit prompts carry the content or diff, also for subagents |
| Binary detection | A NUL byte is rejected rather than returned as mojibake |
| Deletion | Resolved to the *name* approved, so a symlink is unlinked, not followed |

# Console tool

`run_command(Run, cancel)` runs `bwrap … sh -c <command>` and reports it; `execute` is the
same without the report, for the score command of `improve`. The exact command line the user approved is what runs —
no rewriting.

`HOME` is the working folder, so that tools do not write elsewhere. `RUSTUP_HOME` and
`CARGO_HOME` point at the real ones; with a network `CARGO_HOME` does not, because cargo
could not write its downloads there. `~/.cargo/bin`, `~/.local/bin` and `~/go/bin` are
added to `PATH`, which a client started from the desktop often lacks.

Output is bounded while it is read (`capture`): each stream keeps its start and end, up
to 2 MiB each if they can be saved, and says how much there was, so an endless
printer cannot exhaust memory.

## Mount plan

| Inside | Access |
|---|---|
| `/usr`, `/etc`, `/opt` | read-only, only if they exist |
| `/bin`, `/sbin`, `/lib` | `--symlink` to `/usr/…` — never `--ro-bind` |
| `/lib64`, `/lib32` | `--symlink` when the target exists; `/lib64` is required or nothing executes |
| workspace roots | read-write |
| `$HOME` | empty and read-only, with `READABLE_IN_HOME` and `console.home_dirs` in it. As writable as a root that contains it. In both cases `HIDDEN_IN_HOME`, the harness's config folder and its session store cannot be seen |
| the session's saved output | read-only |
| `/tmp`, `/run`, `/var/tmp` | fresh tmpfs — host sockets are absent |
| `/proc`, `/dev` | private |
| namespaces | `--unshare-all` by default (no network); with `allow_network`, still user/pid/ipc/uts |
| lifetime | `--die-with-parent`, `--new-session` |

If `bwrap` is missing or cannot build a sandbox, the tool **refuses**; there is
no unsandboxed fallback.

# Browser tool

`fetch_url` is a text fetcher, not a headless browser.

| Guard | Detail |
|---|---|
| Scheme | `http`/`https` only |
| Allowlist | `browser.allowed_domains`, matched on label boundaries |
| Addresses | every resolved address must be public unless `allow_private_networks` |
| Connect-time | the client's own `dns_resolver` applies the same rule, so a rebinding answer is refused; proxy discovery is off |
| IPv6 | only `2000::/3` minus special ranges; NAT64, 6to4, Teredo and IPv4-mapped unwrapped |
| Consent | `SiteGate`, before the lookup, for the first site and each other one a redirect leads to |
| Redirects | followed manually so every hop is re-checked, capped by `max_redirects` |
| Size and time | `max_bytes` (2 MiB) and `timeout_secs` (30) |
| Content type | HTML is reduced to text, keeping `<pre>` indentation; other text is returned as it is; non-text types are refused |

`html_to_text` drops `script`, `style`, `noscript`, `template`, `svg`, `head`,
turns block boundaries into newlines, decodes common entities, and collapses blank
line runs. Tag skipping uses a linear case-insensitive scan and requires a
tag-name boundary, so `</scripted>` is not mistaken for `</script>`. Conversion
runs in `spawn_blocking`.

# Tests

Unit tests cover clamping (including an error at the end of a build log), path
containment, unbounded localhost/redirect refusal, IPv6 ranges, bracketed IPv6
URLs, closing-tag matching, and a 20,000-element nested-markup document that must
extract in linear time.

# Related

- [Policy module](/modules/policy.md) — containment and approval rules.
- [Invariants](/invariants.md) — why each guard is shaped this way.
