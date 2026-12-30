---
type: Design Mapping
title: Eight shapes coverage
description: How each of Yacine Mahdid's eight agent shapes is implemented in acp-harness, and which source file carries it.
resource: https://ai.engineer/talks/QMtY2ZVLyUY-agent-shapes-from-long-horizon-open-ended
tags: [design, shapes, reference]
generated:
  by: process:okf-migrate
  at: 2026-12-29T18:26:00Z
sources:
  - resource: "https://ai.engineer/talks/QMtY2ZVLyUY-agent-shapes-from-long-horizon-open-ended"
    title: "Agent Shapes: From Long-Horizon to Open-Ended \u2014 Yacine Mahdid"
  - resource: "/architecture.md"
    title: "Architecture"
---

# The eight shapes

The talk's diagram places eight shapes around a five-box harness loop
(`Context → Model → Tool call → Result → Context`):

| Shape | Where it sits |
|---|---|
| Continual harness | Top: the long horizon the whole harness exists to serve |
| Externalized context | Input to Context |
| Compaction | Input to Context |
| Sandbox as harness | Input to Result |
| Orchestrator and workers | Input to Model |
| Agent-to-agent communication | Input to Model |
| Code as the interface | Input to Tool call |
| Brute force auto research | Bottom: drives the whole loop |

# Coverage in this codebase

| Shape | Status | Implementation |
|---|---|---|
| Continual harness | done | `agent/session.rs` — transcripts persist to `$XDG_STATE_HOME/acp-harness/sessions`, `session/load` resumes after process exit |
| Externalized context | done | `agent/prompt.rs` + `update_notes` tool — dense notes live outside the message list and are re-injected into the system prompt each turn |
| Compaction | done | `agent/context.rs` — summarise old messages when estimated usage passes `compact_threshold`, never splitting a tool exchange |
| Sandbox as harness | done | `tools/shell.rs` — bubblewrap with a read-only system, read-write workspace, fresh `/tmp` and `/run`, all namespaces unshared |
| Orchestrator and workers | done | `task` tool — a subagent with its own context, bounded by `limits.subagent_depth` |
| Agent-to-agent communication | done | `acp_client.rs` — `delegate` prompts another ACP agent as a peer process |
| Code as the interface | done | `run_command` — the model writes and executes code rather than calling a bespoke API per action |
| Brute force auto research | done | `agent/mod.rs` — `research` fans out model-written sub-questions in parallel and collates the answers |

# What "done" does not mean

Each shape is implemented at the level of a working feature, not a polished one.
The gaps that remain are listed in [state](/state.md) and
[open questions](/operations/open-questions.md). Specifically:

- **Externalized context** notes are a single blob the model rewrites wholesale,
  not a structured store with retrieval.
- **Compaction** triggers on a character-based token estimate, not a real
  tokeniser. The estimate now includes the system prompt and tool schemas, and a
  provider overflow error forces one retry, but it is still a heuristic.
- **Orchestrator and workers** subagents cannot themselves delegate past
  `subagent_depth`, and there is no shared scratchpad between siblings.
- **Agent-to-agent** delegation is off by default: `delegate.peers` is empty, so
  the `delegate` tool is not advertised until a peer is configured.
- **Brute force research** folds branch answers that say the same thing (case
  and whitespace aside) and says so in the header, but it has no semantic
  ranking; strong and weak branches still count equally.

# Reading the talk's loop against the code

| Loop box | Code |
|---|---|
| Context | `ConversationState` in `agent/context.rs` (messages + summary + notes) |
| Model | `LlmClient::stream` in `llm/client.rs` |
| Tool call | `ToolRegistry::execute` in `tools/mod.rs` |
| Result | `ToolOutcome` — clamped head-and-tail output |
| (back to Context) | the result is pushed as a `role: "tool"` message |

The harness boundary (the dashed box in the talk) is exactly the `agent` +
`tools` + `policy` layers. Nothing above it — the ACP client — is part of the
loop.
