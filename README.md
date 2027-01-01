# acp-harness

A local AI agent harness in Rust. It speaks the [Agent Client Protocol][acp], so
any ACP-capable editor or tool can drive it like any other agent, and it talks to
any OpenAI-protocol chat-completions endpoint, local or remote.

The design follows the patterns from Yacine Mahdid's *Agent Shapes: From
Long-Horizon to Open-Ended*: compaction, externalised context, self-editing
notes, sandboxes, and orchestrator-worker delegation — aimed at runs long
enough that context and trust, not raw model capability, are the limiting
factor.

## Quick start

```sh
cargo build --release

# Point it at a local OpenAI-compatible server.
export HARNESS_BASE_URL=http://127.0.0.1:8080/v1
export HARNESS_MODEL=your-model-name

# Verify endpoint, model, streaming, and tool calling before involving a client.
./target/release/acp-harness --check

# Run as an ACP agent over stdio (what a client spawns).
./target/release/acp-harness
```

A remote endpoint is the same, with an API key that is stored once:

```sh
acp-harness login https://api.example.com/v1    # asks for the key
export HARNESS_BASE_URL=https://api.example.com/v1
export HARNESS_MODEL=your-model-name
```

Every configuration file that sets no key for that server then uses it, so a new
key has to be entered in one place only. `login` tries the key first and stores it
only if the server lists its models for it; a few servers do that for any key. It
also reads the key from standard input, but takes none as an argument, because
argv is world-readable. `acp-harness logout <url>` removes the key.

Keys are stored unencrypted in `$XDG_CONFIG_HOME/acp-harness/credentials.toml`
(`~/.config` if that is not set), also for a profile kept elsewhere. Only you can
read the file, and sandboxed commands of the agent cannot see it. MCP servers and
peer agents are not sandboxed and run with your rights. Each key is sent
only to the scheme, host and port it was stored for. A key from `HARNESS_API_KEY`
or `api_key` goes first, and an empty one means that none is sent. `--check` says
where each key comes from.

For endpoints whose models are picky about request fields:

```toml
[llm]
# `temperature` is unset by default; set it only for models that accept it.
max_tokens_field = "max_completion_tokens"
echo_reasoning = false         # do not replay reasoning into history
report_usage = false           # do not ask for token counts (`stream_options`)
# Reasoning levels the endpoint accepts, offered to the client as a thinking
# selector (Paseo shows it next to the model) and sent as `reasoning_effort`.
# The first entry is the default. Leave it out for models that cannot think.
reasoning_levels = ["low", "medium", "high"]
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

**Usage.** After every model step the client is sent how full the context is
(`usage_update`). The response to a prompt carries the tokens of the whole turn in
`usage`, counting every model call: subagents, compaction, and the decisions and
advice of a virtual model. Counts come from the endpoint and are left out if it
reports none; the context figure is then an estimate. Cost is not reported.

**Modes.** The client can switch a session between five modes, also while a turn
is running. The choice is kept when the session is loaded again. New sessions start
in `session.mode`, which only your own configuration can set.

| mode | effect |
| --- | --- |
| Ask (`default`) | asks as `console.approval` says |
| Accept edits (`accept-edits`) | writes and edits files without asking, except paths with a part starting with a dot (`.git`, `.github`, `.env`); deletions, commands and MCP tools still ask |
| Plan (`plan`) | changes nothing in the workspace, whatever `console.approval` says. Commands run with the workspace read-only and without network. The finished plan is shown to you, and you choose whether to start, and in which mode |
| Auto (`auto`) | as Accept edits, and commands run without asking, in the sandbox without network. Asks before deleting, discarding uncommitted work, reading secrets, new sites and MCP tools |
| Don't ask (`dont-ask`) | never asks: what would need a question is refused, except allowlisted commands and sites |

A command that Auto or Plan runs without asking sees files that usually hold secrets as
empty. It cannot change files that configure other programs, such as `.git/hooks`,
`.vscode` or `.github`; if it creates one, you are asked whether to keep it. Folders
such as `node_modules`, `target` and `dist` are not searched for either. With
`console.allow_network = true`, Auto asks before every command that the model below
does not clear, and protects the same files. A command on your allowlist runs
unprotected, but Auto still asks if it names a secret or discards work, unless exactly
that command is listed. Overwriting a file counts as an edit. What a command
*does* is judged from its text, so a script or build step can still delete or
overwrite files in the workspace. Commit first.

Auto can also let a small model decide about new sites, MCP tools and commands with
network access. It is off by default. It sees your last messages and the action, but
no tool output, and can only spare you a question: if it answers "risky", nothing
usable, or too late, you are asked.

```toml
[auto]
model = "default/your-small-model"
```

Measure a model first, with `--check-decisions` (see [virtual models](#virtual-models)).

**Slash commands.** Every skill is offered to the client as `/name`. A prompt that
starts with it loads the skill before the model answers, and the rest of the line is
passed on as arguments. `disable-model-invocation: true` in a skill's frontmatter
leaves it to the user; `user-invocable: false` leaves it to the model.

**MCP servers.** Servers the client passes in when it opens a session are connected
over stdio or streamable HTTP, and their tools are offered to the model as
`mcp__server__tool`. A server that cannot be reached is reported once and does not
hold up the rest. Each server's tool descriptions are sent with every request, so
many servers fill a small context quickly. Turn it off, or change the limits, with:

```toml
[mcp]
enabled = true
connect_timeout_secs = 30
tool_timeout_secs = 600
```

`scripts/acp_smoke.py` is a minimal client that performs the full round trip
(initialize, session/new, prompt, streamed updates, an answered permission
request). It exits non-zero if the turn never completes, which makes it a
regression test for the permission-deadlock class of bug:

```sh
python3 scripts/acp_smoke.py --keep
```

## Architecture

```
ACP client (editor, tool)
        │  ACP v1 over stdio: session/prompt, session/update,
        │  session/request_permission, session/cancel
        ▼
src/acp      protocol adapter — sessions, streaming, approvals
src/agent    the loop: model turn, tools, context upkeep, delegation
src/tools    filesystem, console, browser
src/mcp      the client's MCP servers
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
  At most `limits.keep_recent_messages` stay, and fewer if they are large.
- **Externalised notes.** The agent maintains its own dense notes via
  `update_notes`. They live outside the message list, so compaction cannot lose
  them. New notes enter the system prompt when messages are dropped; until then
  the prompt stays as it is, and the endpoint can reuse its cache.
- **Saved output.** Output of commands, pages, searches, MCP tools and subagents
  that is too long to show is saved in full (up to 4 MiB per stream), and the
  model is told where. It can page through the file, search it, or process it with
  a command. The files are next to the transcripts, are readable by their own
  session only, and are removed a week after a session last wrote one. With
  `session.persist = false` nothing is saved.

### Project instructions and skills

**`AGENTS.md`** at the workspace root is added to the system prompt. A file in a
subdirectory is added once a tool call first touches a path beneath it, and
stays for the rest of the session; where two conflict, the closest one wins.
Subagents and research branches start with the files already loaded and pick up
others as they work. Files under dependency and build directories such as
`node_modules` are ignored.

**Skills** are folders with a `SKILL.md`. Their names and descriptions are
listed in the system prompt; the model loads the full text and any bundled file
through the read-only `skill` tool. They are looked for in `.agents/skills` and
`.claude/skills` in the workspace, and in `~/.agents/skills`. To add more of
your own, or to ignore whatever a repository ships:

```toml
[instructions]
file_names = ["AGENTS.md", "CLAUDE.md"]   # first one present is used
# enabled = false

[skills]
user_dirs = ["~/.agents/skills", "~/.claude/skills"]
workspace_dirs = []                       # only your own skills
# enabled = false
```

### Virtual models

Optional. A virtual model combines several models, from any configured backend,
and is offered to the client like any other: one entry named `virtual/<name>`.
Cheap models do the work and an expensive one is asked only when that seems
needed. Without this section nothing changes: one model does everything.

```toml
[[backends]]
name = "remote"
base_url = "https://api.example.com/v1"   # its key: `acp-harness login`

[[virtual_models]]
name = "local-first"
driver = "default/a-local-model"        # calls the tools, writes the answer
subagent = "default/a-small-model"      # runs `task` and `research`
summariser = "default/a-small-model"    # compacts the context
context_budget = 131072                 # the driver's window, if it differs

[virtual_models.decisions]              # judge whether help is needed
model = "default/a-small-model"

[virtual_models.advisor]                # gives advice only
model = "remote/a-large-model"
```

A backend on another server never receives the key from `[llm]`. Store its key
with `acp-harness login`, or set `api_key`. A backend on the same server inherits it.

Only `driver` is required, and `subagent` and `summariser` fall back to it. The
advisor is asked when

- the driver calls the `consult` tool, which it only has with an advisor,
- three tool calls in a row fail, or the same call returns the same result three
  times in one turn without progress in between,
- a decision model judges a new request to be hard, or, after every ten steps,
  judges the work to be stuck.

If the driver is still judged to be stuck after that and has edited nothing with the file
tools since, or no advice is left, the harness does not ask again. It tells the driver to
make the first edit, give its answer, or ask you for what is missing.

**Cost.** At most 3 calls per turn and 20 per session
(`max_calls_per_turn`, `max_calls_per_session`); the session's count survives a
restart. Subagents cannot ask. Every call is shown as a tool call with the
model, the reason, and the tokens used.

**What is sent.** The advisor gets no tools and not the conversation, but a brief
of at most 6000 estimated tokens (`max_context_tokens`): the question, your
request, the notes, the latest steps, and which tools the agent has. That can include file contents and
command output, and no permission is asked for it, so configure an advisor only
where your code may go to that endpoint.

**Decisions only steer who is asked.** They cannot affect approvals or the
sandbox. An unclear answer, or none within `timeout_secs` (10), means the work
stays with the driver. After three of those in a row, decisions are off for the
session. Requests carry `reasoning_effort = "none"`, because a model that thinks
first is too slow for a one-word answer; set it to `""` if the endpoint refuses
the field. Prefer a small model that stays loaded next to the driver, and compare
candidates on 60 built-in examples first (20 of them are for auto mode):

```sh
acp-harness --check-decisions default/a-small-model --check-decisions default/another
```

### Persistence (continual harness)

Sessions survive process exit. Transcripts are written after every turn to
`$XDG_STATE_HOME/acp-harness/sessions/<session-id>.json`, atomically, so a crash
mid-write cannot corrupt one. The harness advertises `loadSession` and answers
`session/load`: the stored messages are replayed to the client as
`session/update`s, because ACP clients keep no transcript of their own. Resuming
a session in a different working directory is refused rather than silently run
in the wrong place.

What is stored is the loop's own state — messages, notes, and the compaction
summary — not a rendering of it, so resuming restores the agent's working memory
rather than just its scrollback. The session's model and thinking level come back
too.

### Delegation

There are two distinct ways to hand work outward, and they are not
interchangeable:

| tool | goes to | keeps |
| --- | --- | --- |
| `task` | a fresh copy of *this* loop | the same model and tools |
| `delegate` | a *different* ACP agent | that agent's own model, tools, cost |

`delegate` speaks ACP as a client: it spawns the peer, prompts it, and returns
its final answer. The peer's permission requests are relayed to this session's
approver, so delegating cannot launder consent. `HARNESS_API_KEY` is not passed on. Peers are configured
explicitly — never discovered — because a delegated run may spend money:

```toml
[[delegate.peers]]
name = "reviewer"
description = "Read-only reviewer with a different model"
command = "some-acp-agent"
args = ["--read-only"]
```

A peer that stops for any reason other than finishing is reported as
incomplete, the same rule as `task`.

### Parallel research (brute force)

`research` fans several independent questions out at once and returns a
collated digest. Breadth is the point: each branch gets its own context and they
run concurrently behind a semaphore, so wall-clock cost is the slowest branch
rather than the sum. The parent sees excerpts, not full transcripts, so breadth
does not cost it its own context window.

Partial results are labelled as partial. A branch that fails is reported as a
failure, never as a finding of "nothing there" — the failure mode this shape
invites.

### Delegation

`task` runs a subtask in a fresh context and returns only its final answer, for
exploration whose detail the parent does not need. Depth is bounded by
`limits.subagent_depth`. A subagent that runs out of budget or is cancelled is
reported as **incomplete** rather than as a success, because a partial answer
presented as a finished one is exactly the fabricated-report failure mode these
systems fall into. Several `task` calls in one response run at the same time, up to
`research.concurrency`.

### Scored search (autoresearch)

`improve` is for results that a command can measure: a benchmark, a count of
failures, a size. The model names a goal, a score command, whether higher or lower
is better, and the files that may change. Then

1. the harness makes two copies of the workspace and scores it as it is,
2. a fresh subagent makes one attempt in the first copy, starting from the best so
   far and knowing the earlier attempts and their scores,
3. the harness moves only the named files to the second copy and scores it there,
4. after the last attempt, or three in a row without a better score, the best is
   written to the workspace.

You are asked once before it starts, and again, with a diff, before a file of yours
changes. In between, writes and commands in the scratch copy do not ask, since they
cannot leave it; with `console.allow_network = true` commands still do. Files that
usually hold secrets and `.git` are not copied.

Attempts cannot reach the copy that is scored, a score command that runs one of the
changeable files is refused, and the search ends if anything else changes while a
score is taken. That does not make a score honest: code can still recognise what
measures it. Read the diff. Each attempt costs a full subagent run.

```toml
[improve]
enabled = true
max_attempts = 8
attempt_timeout_secs = 900        # one attempt, and one run of the score command
max_copy_bytes = 2147483648
```

### Tools

| Tool | Purpose |
| --- | --- |
| `read_file`, `list_dir`, `search_files` | inspect the workspace |
| `write_file`, `edit_file`, `remove_path` | change it |
| `run_command` | run a shell command |
| `fetch_url` | read a web page as text |
| `update_notes` | maintain persistent notes |
| `propose_plan` | show the finished plan for approval (plan mode only) |
| `skill` | load a skill's instructions or a bundled file |
| `task` | delegate to a fresh copy of this loop |
| `delegate` | hand work to a different ACP agent |
| `consult` | ask the advisor of a virtual model |
| `research` | parallel fan-out over several questions |
| `improve` | scored attempts in a scratch copy, of which the best is kept |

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
| `on_write_or_execute` (default) | writes, edits, deletions, commands, MCP tools, fetches, and reading files that usually hold secrets |
| `always` | everything, including every read and each fetched page |

A fetch can carry data out in its address, so it asks per site: "allow for this
session" covers the whole host, and a redirect to another one is a new question.
Hosts listed in `browser.allowed_domains` do not ask. Files such as `.env`, `*.pem`
or `credentials.json` are recognised by name. `search_files` leaves them out and says
so. A command you approve or allowlist can still read them.

The command allowlist is **empty by default**, and allowlisting is strict: any
shell metacharacter, newline, quote, or backslash disqualifies a command line. A
prefix match alone is not a safety boundary when the string is handed to `sh`.

**MCP servers are outside the sandbox.** The client chooses them, and the harness
starts them with your rights, in the workspace folder, without `HARNESS_API_KEY`.
Unless `console.approval` is `never`, every call asks first and shows its
arguments; "always" covers only the same tool with the same arguments. A server's
own claim that a tool only reads is ignored.

**Instructions are not permissions.** `AGENTS.md` and skills steer the model, and
a cloned repository controls the ones it ships, so treat them like its code.
They cannot change approvals, containment, or the sandbox, which never read
them. `AGENTS.md` is loaded without a prompt even under `always`; the `skill`
tool asks there like any other read.

**Console sandbox.** `run_command` executes inside [bubblewrap][bwrap] with a
mount plan that is the actual boundary:

| inside the sandbox | |
| --- | --- |
| `/usr`, `/etc`, `/opt` | read-only |
| workspace roots | read-write |
| `$HOME` | hidden, except for the workspace and toolchains such as `~/.cargo`, `~/.nvm` and `~/.local/bin`, which are read-only. Add more with `console.home_dirs` |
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
- **Toolchains outside the mount plan are unreachable.** Only well-known folders
  under `$HOME` are visible; name others in `console.home_dirs`. They are
  read-only, so installs into them fail.
- **Approval narrows the race window without closing it.** A resolved path's
  device and inode are recorded, and re-checked immediately before the write,
  edit, or delete, so a swapped symlink or a replaced file is refused. A race
  between that final check and the syscall is still possible; directory-handle
  access (`openat2` with `RESOLVE_BENEATH`, or `cap-std`) would close it and is
  not used yet.
- **Linux only** for the console: the isolation depends on bubblewrap and
  unprivileged user namespaces.
- **Text, but resource links are passed through.** `resource_link` prompt
  blocks reach the model as `[resource: name <uri>]` so it can read or fetch
  them itself; image and audio blocks are reported as ignored.
- **MCP covers tools only.** A server's prompts and resources are not used, and
  images in a result are left out. The older SSE transport is not supported. A
  server that dies stays gone until the session is opened again. Servers are
  stopped when the harness ends, but if the harness itself is killed with
  `SIGKILL`, one that ignores its closed input keeps running.
- **`research` is fan-out, not search.** It parallelises questions the model
  writes; it has no crawler, no ranking, and no deduplication across branches.
- **Endpoint quirks are configured, not detected.** `temperature`,
  `max_tokens_field` and `echo_reasoning` exist because model families disagree
  about what they accept; the harness does not probe for the right combination.
  For a reasoning model that rejects these fields, leave `temperature` unset, set
  `max_tokens_field = "max_completion_tokens"`, and consider
  `echo_reasoning = false`.
- **Estimation, not tokenisation.** Compaction triggers on a character-based
  estimate that now includes the system prompt and tool schemas, but it is
  still an estimate. A provider context-overflow error also triggers one
  forced compaction and retry.


## Development

```sh
# The console requires bubblewrap; without it run_command is disabled.
sudo apt install bubblewrap   # or: pacman -S bubblewrap

cargo test                 # unit tests, including sandbox containment
cargo clippy --all-targets
python3 scripts/acp_smoke.py   # full ACP round trip against a live endpoint
./target/debug/acp-harness --check
scripts/package.sh             # release build + installable .tar.gz in dist/
```

Releases are built by CI: pushing a `v*` tag runs the tests, packages the
tarball, and publishes a GitHub release with it and its checksum
(`git tag v0.2.0 && git push origin v0.2.0`). Pushes to `main` and PRs run the
same tests and packaging without publishing.

## License

[MIT](LICENSE)

[acp]: https://agentclientprotocol.com
[bwrap]: https://github.com/containers/bubblewrap
