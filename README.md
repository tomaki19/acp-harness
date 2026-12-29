# acp-harness

A local AI agent harness in Rust. It speaks the [Agent Client Protocol][acp], so
editors and tools such as [Paseo][paseo] can drive it like any other agent, and
it talks to any OpenAI-protocol chat-completions endpoint, local or remote.

The design follows the patterns from Yacine Mahdid's *Agent Shapes: From
Long-Horizon to Open-Ended*: compaction, externalised context, self-editing
notes, sandboxes, and orchestrator-worker delegation — aimed at runs long
enough that context and trust, not raw model capability, are the limiting
factor.

## Quick start

```sh
cargo build --release

# Point it at a local OpenAI-compatible server (Lemonade shown here).
export HARNESS_BASE_URL=http://127.0.0.1:13305/v1
export HARNESS_MODEL=your-model-name

# Verify endpoint, model, streaming, and tool calling before involving a client.
./target/release/acp-harness --check

# Run as an ACP agent over stdio (what a client spawns).
./target/release/acp-harness
```

A remote endpoint is the same, with a key supplied through the environment
rather than the command line, because argv is world-readable:

```sh
export HARNESS_BASE_URL=https://api.example.com/v1
export HARNESS_MODEL=gpt-4o-mini
export HARNESS_API_KEY=sk-...
```

For endpoints whose models are picky about request fields:

```toml
[llm]
# `temperature` is unset by default; set it only for models that accept it.
max_tokens_field = "max_completion_tokens"
echo_reasoning = false         # do not replay reasoning into history
```

Configuration lives in `$XDG_CONFIG_HOME/acp-harness/config.toml`. Run
`--init-config` to write a commented example and `--print-config` to inspect the
effective settings (the key is redacted).

## Connecting a client

The harness is spawned as a subprocess and speaks newline-delimited JSON-RPC 2.0
on stdin/stdout, per ACP v1. Register it with whatever command your client uses
for ACP agents:

```sh
/path/to/acp-harness
```

Everything human-readable goes to stderr. Set `HARNESS_LOG=info` for structured
logs and `HARNESS_WIRE_LOG=1` to mirror every JSON-RPC line — the fastest way to
diagnose a client integration.

`scripts/acp_smoke.py` is a minimal client that performs the full round trip
(initialize, session/new, prompt, streamed updates, an answered permission
request). It exits non-zero if the turn never completes, which makes it a
regression test for the permission-deadlock class of bug:

```sh
python3 scripts/acp_smoke.py --keep
```

## Architecture

```
client (Paseo, editor)
        │  ACP v1 over stdio: session/prompt, session/update,
        │  session/request_permission, session/cancel
        ▼
src/acp      protocol adapter — sessions, streaming, approvals
src/agent    the loop: model turn, tools, context upkeep, delegation
src/tools    filesystem, console, browser
src/policy   path containment and approval rules
src/llm      OpenAI-protocol client (streaming, retries)
src/config   defaults, TOML, environment
```

The adapter is the only module that knows ACP exists; the loop can be driven
from a test without a client at all.

**The turn runs in a spawned task, not in the request handler.** This is
load-bearing: a turn waits for the user to answer a permission request, and the
client's answer arrives on the same connection that dispatches handlers.
Awaiting a turn inside the handler deadlocks the connection on the first call
that needs consent.

### Context management

Two mechanisms keep a long run alive inside a fixed window:

- **Compaction.** When estimated usage passes `limits.compact_threshold` of
  `limits.context_budget`, older messages are summarised by the model into a
  handover note and dropped. The split point never lands inside a tool
  exchange, so an assistant message with `tool_calls` is never separated from
  its results.
- **Externalised notes.** The agent maintains its own dense notes via
  `update_notes`. They live outside the message list and are re-injected into
  the system prompt every turn, so compaction cannot lose them.

### Delegation

`task` runs a subtask in a fresh context and returns only its final answer, for
exploration whose detail the parent does not need. Depth is bounded by
`limits.subagent_depth`. A subagent that runs out of budget or is cancelled is
reported as **incomplete** rather than as a success, because a partial answer
presented as a finished one is exactly the fabricated-report failure mode these
systems fall into.

### Tools

| Tool | Purpose |
| --- | --- |
| `read_file`, `list_dir`, `search_files` | inspect the workspace |
| `write_file`, `edit_file`, `remove_path` | change it |
| `run_command` | run a shell command |
| `fetch_url` | read a web page as text |
| `update_notes` | maintain persistent notes |
| `task` | delegate a subtask |

## Safety model

Three layers, strongest claim first.

**Path containment.** Every filesystem tool resolves through `policy::Workspace`.
Traversal is rejected, absolute paths outside the roots are rejected, and the
unresolved tail of a new path is walked with `lstat` so a symlink — including a
dangling one a cloned repository could ship — cannot redirect a write outside
the workspace. Deletion acts on the name that was approved, never on a symlink's
target.

**Approval.** `console.approval` decides what runs unattended:

| policy | prompts for |
| --- | --- |
| `never` | nothing |
| `on_write_or_execute` (default) | writes, edits, deletions, and commands |
| `always` | everything, including reads and fetches |

The command allowlist is **empty by default**, and allowlisting is strict: any
shell metacharacter, newline, quote, or backslash disqualifies a command line. A
prefix match alone is not a safety boundary when the string is handed to `sh`.

**Console sandbox.** `run_command` executes inside [bubblewrap][bwrap] with a
mount plan that is the actual boundary:

| inside the sandbox | |
| --- | --- |
| `/usr`, `/etc`, `/opt` | read-only |
| workspace roots | read-write |
| `$HOME` | read-only, **not** writable |
| `/tmp`, `/var/tmp`, `/run` | fresh tmpfs — host sockets such as `/run/docker.sock` and the session D-Bus bus are absent |
| namespaces | all unshared by default, so no network |
| lifetime | `--die-with-parent`, so nothing outlives the harness |

If `bwrap` is missing or cannot create a sandbox, `run_command` **refuses to
run** rather than falling back to an unsandboxed shell. Set
`console.allow_network = true` to keep the sandbox but retain networking.

**Network.** `fetch_url` re-checks every redirect hop, requires a public
destination unless `allow_private_networks` is set, and bounds size and duration.

## Known limitations

These are real and should not be papered over.

- **The console sandbox needs bubblewrap.** Without `bwrap` the console is
  disabled rather than unsandboxed. Inside the sandbox, loopback is down (all
  namespaces are unshared), so a test that binds `127.0.0.1` will fail; set
  `console.allow_network = true` if a project needs local sockets.
- **Toolchains outside the mount plan are unreachable.** `$HOME` is
  read-only, so installs into it fail; a toolchain shadowed by a mount in a
  non-standard location may not be found.
- **Approval is not a race-free capability.** A path is resolved, then may wait
  for human approval before use. Directory-handle based access
  (`openat2`/`cap-std`) would close that window and is not used yet.
- **Linux only** for the console: the isolation depends on bubblewrap and
  unprivileged user namespaces.
- **Text only.** Image, audio, and `resource_link` prompt blocks are ignored,
  and client-supplied MCP servers are not connected.
- **Endpoint quirks are configured, not detected.** `temperature`,
  `max_tokens_field` and `echo_reasoning` exist because model families disagree
  about what they accept; the harness does not probe for the right combination.
  For an OpenAI reasoning model leave `temperature` unset, set
  `max_tokens_field = "max_completion_tokens"`, and consider
  `echo_reasoning = false`.
- **Estimation, not tokenisation.** Compaction triggers on a character-based
  estimate that omits the system prompt and tool schemas, so it is a heuristic.


## Development

```sh
# The console requires bubblewrap; without it run_command is disabled.
sudo apt install bubblewrap   # or: pacman -S bubblewrap

cargo test                 # unit tests, including sandbox containment
cargo clippy --all-targets
python3 scripts/acp_smoke.py   # full ACP round trip against a live endpoint
./target/debug/acp-harness --check
```

[acp]: https://agentclientprotocol.com
[paseo]: https://paseo.sh
[bwrap]: https://github.com/containers/bubblewrap
