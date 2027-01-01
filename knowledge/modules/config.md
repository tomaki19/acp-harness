---
type: Module Reference
title: config module
description: Every configuration knob, its default, and why the default is what it is.
resource: src/config.rs
tags: [config, module, defaults]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-31T09:57:00Z
---

# Loading

```rust
Config::load(explicit: Option<&Path>) -> Result<Config>
```

Precedence: `--config` / `HARNESS_CONFIG`, then
`$XDG_CONFIG_HOME/acp-harness/config.toml`, else built-in defaults. CLI flags
`--base-url` / `--model` override the file. Every struct uses
`#[serde(default, deny_unknown_fields)]`, so a typo is a startup error rather than
a silently ignored line — keep it that way.

**TOML has no `null`**, so an option that can be *unset* must default to the unset
value. `temperature` is `None` by default for exactly this reason.

# Stored keys

`acp-harness login <base_url>` stores an API key for all profiles, and `logout` removes
it (`src/credentials.rs`). Before, each profile had its own copy, and one kept a revoked
key after the other was updated.

- **File**: `credentials.toml` beside the default configuration file, whichever profile is
  in use. Mode 0600, replaced by a rename. If others may access it, the harness refuses
  to start. Neither an error nor `--check` ever shows a key.
- **Order**: `HARNESS_API_KEY` or the profile's `api_key`; for a backend on the same server,
  the key of `[llm]`; then the stored key. An empty key is a decision for "none" and is
  kept as `Some("")`, so that no stored key replaces it.
- **Origin**: scheme, host and port must match. `Config::apply_stored_keys` runs after
  `--base-url`, so it sees the server that is really used.
- **Sandbox**: commands see neither the folder nor the files its links lead to.
- `login` stores a key only if `GET /models` accepts it. An endpoint that lists its models
  for anyone proves nothing.

# `llm`

| Key | Default | Why |
|---|---|---|
| `base_url` | `http://127.0.0.1:13305/v1` | A stock local Lemonade server; includes the `/v1` prefix |
| `model` | `Inkling-2-Mini-GGUF-modelscope-UD-Q4_K_XL` | The model installed on the test box |
| `api_key` | unset: the [stored key](#stored-keys), if any | Optional; sent as a bearer token when present |
| `temperature` | unset (omitted) | Reasoning models reject any value but their own default |
| `max_tokens` | unset | Server default |
| `max_tokens_field` | `max_tokens` | `max_completion_tokens` for OpenAI reasoning models |
| `echo_reasoning` | `true` | Some endpoints reject `reasoning_content` in history |
| `reasoning_levels` | empty | Levels offered to the client as a thinking selector and sent as `reasoning_effort`; the first is the default |
| `report_usage` | `true` | Sends `stream_options.include_usage`; false for endpoints that refuse it. A backend can override it |
| `request_timeout_secs` | 3600 | A long local generation can exceed any sane request timeout |
| `read_timeout_secs` | 120 | The useful knob for slow models: gap between chunks |
| `max_retries` | 3 | Retries only before any output was emitted |
| `extra_headers` | empty | Gateways that need routing hints |

# `[[backends]]`

An optional TOML array of extra OpenAI-protocol endpoints, each contributing its
models to the catalog as `name/model`. Request-shape keys left unset are
inherited from `[llm]` (`BackendConfig::resolve`); timeouts, retries, and headers
always come from `[llm]`. `[llm]` itself is always the backend named `default`.

| Key | Default | Why |
|---|---|---|
| `name` | *(required)* | Key in `backend/model` ids; must be unique and must not be `default` |
| `base_url` | *(required)* | Same shape as `[llm].base_url`, including the API prefix |
| `model` | inherits `[llm].model` | Model for this backend when it is probed or selected |
| `api_key` | inherits on the same server only, else the stored key | Sent as a bearer token when present |
| `temperature`, `max_tokens`, `max_tokens_field`, `echo_reasoning`, `reasoning_levels` | inherit | Per-endpoint request shape |

A backend that cannot be reached at startup is skipped with a warning; the
harness still starts with the models it could detect.

# `[[virtual_models]]`

Optional, empty by default. Models are named by `backend/model` ids. See
[agent](/modules/agent.md#virtual-models).

| Key | Default | Why |
|---|---|---|
| `name` | *(required)* | Listed as `virtual/<name>`; `virtual` is therefore not a backend name |
| `driver` | *(required)* | Calls the tools and answers |
| `subagent`, `summariser` | the driver | Work a smaller model can do |
| `context_budget` | `limits.context_budget` | The driver's window may differ |
| `decisions.model` | *(required in the table)* | Used for each question without its own model |
| `decisions.difficulty`, `decisions.stuck` | `decisions.model` | A specialist per question |
| `decisions.timeout_secs` | 10 | A slower answer is ignored |
| `decisions.reasoning_effort` | `none` | Thinking is too slow here; `""` omits the field |
| `advisor.model` | *(required in the table)* | Gives advice, has no tools |
| `advisor.max_calls_per_turn` | 3 | |
| `advisor.max_calls_per_session` | 20 | Survives a restart |
| `advisor.max_context_tokens` | 6000 | Size of the brief, by the harness's estimate |

An empty `api_key` on a backend sends no key. An unset one inherits the key of
`[llm]` only if scheme, host and port match; otherwise the stored key is sent, or none,
and then an info line says so. `extra_headers` of `[llm]` still go to every backend.

# `limits`

| Key | Default | Why |
|---|---|---|
| `max_iterations` | 80 | Tool-calling iterations in one prompt turn |
| `keep_reasoning_messages` | 1 | Assistant messages whose reasoning trace stays in history; older traces are dropped, since every request re-sends them |
| `context_budget` | 131072 | Total window, in tokens |
| `compact_threshold` | 0.65 | Compact at 65% — headroom before the endpoint refuses |
| `keep_recent_messages` | 10 | Most messages compaction keeps; fewer if they are large |
| `max_tool_output_bytes` | 32768 | Per-result clamp, less for a window under 65536 tokens |
| `command_timeout_secs` | 120 | Wall-clock cap for one command |
| `subagent_depth` | 2 | `task` nesting; 0 disables delegation |

# `console`

| Key | Default | Why |
|---|---|---|
| `approval` | `on_write_or_execute` | Ask before anything that mutates or executes, before fetching from a site, and before reading a file that usually holds secrets |
| `allowlist` | **empty** | A command line goes to `sh`; prefix matching is not safety |
| `allow_network` | `false` | The sandbox unshares every namespace, including net |
| `home_dirs` | empty | More places under `$HOME` that commands may read; toolchain folders are visible anyway. A path outside `$HOME`, or `$HOME` itself, is ignored |
| `timeout_secs` | unset | Falls back to `limits.command_timeout_secs` |
| `approval_timeout_secs` | 600 | A client that never answers refuses rather than hangs |

# `browser`

| Key | Default |
|---|---|
| `enabled` | `true` |
| `allowed_domains` | empty = any public host, each after a question; listed hosts do not ask |
| `max_bytes` | 2 MiB |
| `timeout_secs` | 30 |
| `allow_private_networks` | `false` — this is the SSRF guard |
| `user_agent` | `acp-harness/<version>` |
| `max_redirects` | 5 |

# `session`

| Key | Default | Why |
|---|---|---|
| `persist` | `true` | The continual-harness shape; also gates the `load_session` capability |
| `mode` | `"default"` | The mode of a new session. Only the user's configuration sets it, never the project |
| `store_dir` | `$XDG_STATE_HOME/acp-harness/sessions` | Transcripts survive process exit |

# `auto`

| Field | Default | Why |
|---|---|---|
| `model` | none | `backend/model` that may clear a question in auto mode. Off until measured with `--check-decisions` |
| `timeout_secs` | 10 | Then the user is asked |
| `reasoning_effort` | `"none"` | As in the decisions of a virtual model |

# `delegate`

| Key | Default | Why |
|---|---|---|
| `peers` | **empty** | Enabling lets the model spend money elsewhere; must be explicit |
| `timeout_secs` | 600 | A peer's process is killed after this |

A peer is `{ name, description, command, args }`; `command` + `args` must speak
ACP on stdin/stdout.

# `research`

| Key | Default |
|---|---|
| `enabled` | `true` |
| `max_branches` | 4 |
| `concurrency` | 4, also for `task` calls of one batch |
| `branch_timeout_secs` | 240 |
| `branch_excerpt_chars` | 1200 |

# `improve`

| Key | Default | Why |
|---|---|---|
| `enabled` | `true` | Its description costs about 290 tokens per request; the endpoint usually caches it |
| `max_attempts` | 8 | Each is a full subagent run |
| `attempt_timeout_secs` | 900 | For one attempt, and for one run of the score command |
| `max_copy_bytes` | 2 GiB | The workspace is copied twice, without `.git` |

# `workspace`

| Key | Default | Why |
|---|---|---|
| `extra_roots` | empty | Additional writable roots beyond the session `cwd` |

# `instructions`

| Key | Default | Why |
|---|---|---|
| `enabled` | `true` | Load `AGENTS.md` files |
| `file_names` | `["AGENTS.md"]` | First one present in a directory is used |
| `max_bytes` | 32768 | For all files together; also bounded by an eighth of the context window |

# `skills`

| Key | Default | Why |
|---|---|---|
| `enabled` | `true` | Offer skills to the model |
| `workspace_dirs` | `.agents/skills`, `.claude/skills` | Controlled by the repository; `[]` ignores them |
| `user_dirs` | `~/.agents/skills` | Absolute or `~/`. The only place outside the workspace the `skill` tool reads |
| `max_catalog_bytes` | 8192 | Names and descriptions in the prompt |

# `mcp`

| Key | Default | Why |
|---|---|---|
| `enabled` | `true` | Connect the [MCP servers](/modules/mcp.md) a client passes in |
| `connect_timeout_secs` | 30 | Per server, including listing its tools; the first prompt waits this long at most |
| `tool_timeout_secs` | 600 | Per call |

# Tests

Configuration tests cover defaults, unknown-key rejection, TOML round-trip, the
key redaction in `main`, and URL assembly.

# Related

- [Overview](/overview.md#running-it) — how to generate an example config.
- [LLM module](/modules/llm.md#endpoint-quirks) — what the `llm` quirks are for.
