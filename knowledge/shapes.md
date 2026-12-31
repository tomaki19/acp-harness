---
type: Design Mapping
title: Eight shapes coverage
description: How far acp-harness implements each of Yacine Mahdid's eight agent shapes, judged against what the talk means by them.
resource: https://ai.engineer/talks/QMtY2ZVLyUY-agent-shapes-from-long-horizon-open-ended
tags: [design, shapes, reference]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-31T09:57:00Z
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
| Continual harness | Top: around the whole loop |
| Externalized context | Input to Context |
| Compaction | Input to Context |
| Sandbox as harness | Input to Result |
| Orchestrator and workers | Input to Model |
| Agent-to-agent communication | Input to Model |
| Code as the interface | Input to Tool call |
| Brute force auto research | Bottom: drives the whole loop |

# Coverage in this codebase

Judged against what the talk means by each name, not against whether a feature with
a similar name exists.

| Shape | What the talk means | Here | Carried by |
|---|---|---|---|
| Compaction | Making room, at the right time | mostly | `agent/context.rs` |
| Externalized context | Material kept outside, of which slices are fetched | mostly | Saved tool output (`ToolRegistry::shorten`), notes |
| Sandbox as harness | Permissions define the task | mostly | `tools/shell.rs`, `policy.rs` |
| Orchestrator and workers | A fresh context per job | mostly | `task`, `research`, run in parallel |
| Brute force auto research | Repeated scored search that keeps the best | yes | `agent/improve.rs` |
| Agent-to-agent communication | Agents working through shared records | partly | `acp_client.rs` |
| Code as the interface | The model writes code that calls tools, and reuses it | partly | `run_command` |
| Continual harness | The agent improves its own harness from its logs | no, on purpose | – |

# Where they fall short

- **Compaction** happens at a size, not at a good moment such as the end of a step.
- **Externalized context** covers what was too long to show. Notes are one text that
  is rewritten as a whole, without retrieval.
- **Orchestrator and workers**: siblings share nothing but the workspace. Running
  them side by side saves time, not tokens.
- **Auto research** (`improve`) follows one line, always from the best so far. It does
  not try several directions at once. `research` is a different thing: it fans out
  questions, without a score and without a second round.
- **Agent-to-agent** is one request and one answer. There is no shared record, and the
  talk warns that a second agent's approval is weak evidence. Off until a peer is
  configured.
- **Code as the interface**: commands can process files and saved output, but cannot
  call the harness's tools.
- **Continual harness**: sessions survive a restart, which earlier versions of this
  page took for this shape. An agent that edits its own harness was left out. It needs
  a locked part of the prompt, a way back, and a measure that it cannot game, and
  the talk itself names reward hacking as its risk.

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
