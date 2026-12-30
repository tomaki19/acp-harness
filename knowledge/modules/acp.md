---
type: Module Reference
title: acp module
description: The ACP server adapter — sessions, prompt handling, permission requests, streaming updates, and session load.
resource: src/acp/mod.rs
tags: [acp, protocol, module]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-30T17:00:00Z
---

# Purpose

`src/acp/mod.rs` is the only module that knows the Agent Client Protocol exists.
It maps ACP onto the harness and keeps every protocol type out of the layers
below.

# Surfaces

| Entry point | Role |
|---|---|
| `serve(config)` | Builds the `Agent` with its handlers and connects over stdio |
| `transport()` | `Stdio`, with `HARNESS_WIRE_LOG=1` echoing every JSON-RPC line to stderr |
| `AcpSink` | Implements the agent's `Sink` trait by sending `session/update` chunks |
| `AcpApprover` | Implements `Approver` by sending `session/request_permission` |

# Handlers

| ACP method | Kind | Behaviour |
|---|---|---|
| `initialize` | request | Replies with the protocol version, `agent_info`, `prompt_capabilities`, and `load_session(persist)` |
| `session/new` | request | Creates a `Session`: a `Workspace` from the request `cwd` plus `workspace.extra_roots`, empty conversation, fresh cancel token. The response carries `config_options`: a `model` select listing every detected model, and a `thought_level` select when the selected model's endpoint configures `reasoning_levels` |
| `session/set_config_option` | request | Switches the session's model (`config_id == "model"`, a `backend/model` value id) or thinking level (`config_id == "thought_level"`, one of the endpoint's `reasoning_levels`). Unknown ids are warned and ignored; the response and a `ConfigOptionUpdate` notification echo the full options with the new current values |
| `session/load` | request | Restores a persisted transcript, model and thinking level, **replays** the transcript as notifications, and returns `config_options` |
| `session/prompt` | request | `spawn`s the turn and returns immediately, running on the session's selected model |
| `session/cancel` | notification | Cancels the session's cancellation token |
| `session/set_model`, `session/set_mode` | request (untyped) | Legacy setters acknowledged but not obeyed; the typed `set_config_option` above is the real path |

# What a `Session` holds

```
Session {
    id,                         // uuid, the ACP SessionId
    workspace,                  // containment roots for every tool
    turn: Arc<Mutex<()>>,       // one turn at a time per session
    state: Mutex<ConversationState>,
    cancel: StdMutex<CancellationToken>,   // replaced with a fresh token per turn
    always_allowed: Arc<StdMutex<HashSet<_>>>,  // remembered "always allow" choices
    selected_model: Arc<StdMutex<String>>,      // `backend/model`, shared with handlers
    reasoning_effort: Arc<StdMutex<Option<String>>>, // chosen `thought_level`, own lock so a
                                                // level change never waits on a running turn
}
```

The turn mutex serialises turns within a session; the cancel token is deliberately
*swapped* rather than reused, because a cancelled token stays cancelled forever.
Both decisions are load-bearing — see [invariants](/invariants.md#the-acp-permission-deadlock).

# Prompt handling

```
handle_prompt
  ├ extract_text(blocks)      → text + rendered resource links
  ├ lock the turn slot        → one turn per session
  ├ arm a fresh cancel token
  ├ build AcpApprover + AcpSink + ToolRegistry
  ├ connection.spawn(turn)    → returns from the handler NOW
  └ on completion: map the harness StopReason to the ACP StopReason
```

Stop reason mapping:

| Harness | ACP |
|---|---|
| `EndTurn` | `EndTurn` |
| `MaxIterations` | `MaxTurnRequests` |
| `MaxTokens` | `MaxTokens` |
| `Cancelled` | `Cancelled` |
| `Refusal` | `Refusal` |
| `Interrupted` | an error: the connection to the model closed early |

# Content blocks

`extract_text` accepts text, and renders `resource_link` blocks as
`[resource: name <uri> at path /abs/path (mime) — description]` so the model can
read or fetch them itself. The `at path` part appears only for `file://` URIs,
with `localhost` authority and percent-encoding resolved, because the file tools
take paths rather than URLs. Images and audio cannot be represented in a text prompt, so they are
counted and reported in a trailing note rather than silently dropped. A prompt
made only of unsupported blocks is an error, not an empty turn.

# Permission requests

`AcpApprover::approve` sends `session/request_permission` with `allow_once`,
`allow_always`, and `reject_once` options, honouring
`console.approval_timeout_secs`. A timeout refuses the action; it never hangs the
turn. An `allow_always` choice is recorded per session so the same request does
not prompt twice. For a command, "the same" includes the directory it runs in
(`ApprovalRequest::scope`). File changes are sent as ACP diff content.

The response payload is **nested** because `RequestPermissionOutcome` is serde
`tag = "outcome"`:

```json
{"outcome": {"outcome": "selected", "optionId": "allow_once"}}
```

# Session load and replay

ACP keeps no transcript on the client side, so `session/load` re-sends the stored
history as `session/update` notifications before responding. It also returns
immediately — replay is a notification stream, not something that should hold the
dispatch loop.

# Usage

Two reports, because clients read both:

- `usage_update` (`used`, `size`) after each step of the driver: the endpoint's count,
  or the compaction estimate when there is none. Subagents have a `NullSink`, so
  their context never shows up as the session's.
- `usage` in the `session/prompt` response: tokens of the whole turn. One `UsageMeter`
  per turn is shared by the clients of all roles, so no call can be missed. Calls that
  were cancelled or failed report nothing and are not counted.

`usage` is not in the typed `PromptResponse`, and the SDK drops unknown fields even
from an erased responder. `PromptWithUsage` therefore answers with plain JSON. The
newer `token_usage` updates are unstable and only allowed if a client asks for them.

# Tests

`src/acp/mod.rs` unit tests cover `extract_text` (text, resource links, ignored
blocks, empty prompt) and stop-reason mapping. End-to-end coverage lives in
`scripts/acp_smoke.py`; see [build and test](/operations/build-and-test.md).

# Related

- [Architecture](/architecture.md) — where this module sits in the stack.
- [Agent module](/modules/agent.md) — what `run_turn` does.
