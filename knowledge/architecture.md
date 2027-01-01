---
type: Architecture
title: Architecture and call flow
description: How a prompt travels from an ACP client through the agent loop, the LLM client, and the tool registry, and back.
tags: [architecture, flow, acp]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-31T09:57:00Z
---

# The layer stack

| Layer | File | Knows about ACP? | Knows about HTTP? |
|---|---|---|---|
| `acp` | `src/acp/mod.rs` | yes | no |
| `agent` | `src/agent/mod.rs`, `context.rs`, `prompt.rs`, `session.rs`, `instructions.rs`, `skills.rs`, `roles.rs`, `decide.rs`, `advise.rs`, `improve.rs` | no | no |
| `llm` | `src/llm/client.rs`, `types.rs` | no | yes |
| `tools` | `src/tools/mod.rs`, `fs.rs`, `shell.rs`, `guard.rs`, `browser.rs` | no | only in `fetch_url` |
| `http` | `src/http.rs` | no | yes |
| `credentials` | `src/credentials.rs` | no | no |
| `mcp` | `src/mcp.rs` | only the `McpServer` type | through `rmcp` |
| `policy` | `src/policy.rs` | no | no |

The rule that keeps this clean: **the `acp` module is the only place that
names a protocol type.** The one exception is `mcp`, which takes the server list as
ACP describes it. Everything below it uses plain Rust. A test can drive a
full turn with `NullSink` and `AutoApprover` and never open a socket.

# A prompt, end to end

```
1  client → acp: session/prompt {sessionId, prompt: [ContentBlock]}
2  acp: extract_text(blocks)              → one string
3  acp: connection.spawn(turn)            → handler returns immediately
4  agent: run_turn(cwd, text, cancel, sink, approver)
     load AGENTS.md files              → part of the system prompt
     difficulty decision → advice     → virtual models only
5     loop up to limits.max_iterations:
       a context::maybe_compact(...)      → summarise old messages if over budget
       b build_request(state, tools)      → ChatRequest
       c llm.stream(request, cancel)      → LlmEvent::Text / Reasoning deltas
       d sink.text / sink.reasoning       → acp sends session/update chunks
       e if the turn has tool calls:
           for each call, reads and subagents side by side:
           tools.execute(name, args, cancel, approver)
             policy::resolve(path)        → canonical path inside a root
             gate(action, ...)            → approver.approve → ACP permission request
             perform the operation
           push results as role=tool messages
           a path in a new directory    → load its AGENTS.md, if any
           stuck?                       → advice, virtual models only
       f else: return StopReason::EndTurn
6  acp: session/prompt response {stopReason}
7  agent/session.rs: persist the transcript (the continual-harness shape)
```

Two details of step 3 matter more than they look. See
[pitfalls](/pitfalls.md#the-acp-permission-deadlock) — awaiting the turn inside
the request handler deadlocks every permission prompt.

# Streaming and cancellation

`LlmClient::stream` calls a closure with each delta as it arrives, so text
reaches the client while the model is still generating. A `CancellationToken`
flows the whole way down: into the HTTP stream, into `maybe_compact`, and into
`run_command` (which kills the child). `session/cancel` fires the token. The
client also arms a *fresh* token per turn rather than reusing one — a cancelled
token can never be un-cancelled, and a reused one would cancel every later turn.

# Approval

Approval is a request/response across the same connection as the turn:

```
tools.gate(action) → approver.approve(ApprovalRequest)
                   → acp sends session/request_permission
                   → client UI shows the prompt
                   → client replies {outcome: {outcome: "selected", optionId}}
                   → Decision::Allow | Reject(reason)
```

`AutoApprover(bool)` substitutes for a real client in tests. A configure timeout
(`console.approval_timeout_secs`, default 600) means a client that never answers
refuses the action rather than hanging the turn forever.

# What is deliberately not abstracted

- **No trait over the LLM client.** There is exactly one protocol (OpenAI chat
  completions) and one client. A trait would add a type parameter to everything
  for a second implementation that does not exist.
- **No plugin system for tools.** Adding a tool is a `match` arm and a
  `ToolDefinition`; a registry abstraction would not pay for itself at fourteen
  tools.
- **No filesystem abstraction.** Tools call `tokio::fs` directly through
  `Workspace` helpers. When directory-handle access lands, it replaces the
  helpers, not a trait.

# Related

- [eight shapes coverage](/shapes.md) — how this loop maps onto the talk.
- [invariants](/invariants.md) — the constraints that keep the layers honest.
