---
type: Module Reference
title: mcp module
description: The client for MCP servers an ACP client passes in — connecting, naming, calling, and stopping them.
resource: src/mcp.rs
tags: [mcp, tools, module]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-30T17:11:37Z
---

# Purpose

An ACP client may name MCP servers in `session/new` and `session/load`.
`src/mcp.rs` connects them and offers their tools to the model. It uses `rmcp`, the
official Rust SDK, with the TLS library the other HTTP client already uses.

# `McpTools`

| Method | Contract |
|---|---|
| `connect(servers, cwd, config)` | Connects all at once, each within `connect_timeout_secs`. Never fails as a whole |
| `problems()` | Servers and tools that cannot be used, and why. Shown to the user once |
| `definitions()` | Tool definitions for the model |
| `find(name)` | The server and its own tool name behind a function name |
| `call(name, args, timeout, cancel)` | One call, as a `ToolOutcome`. Asks nobody: the registry's gate does |

Dropping `McpTools` stops its servers; `stop_all()` stops all of them at the end of
the process.

# Transports

| Transport | Behaviour |
|---|---|
| stdio | Started in the workspace, outside the sandbox, as leader of its own process group. Its stderr is dropped |
| streamable HTTP | With the client's headers. An invalid header value is reported without showing it |
| SSE | Reported as unsupported |

# Names and descriptions

`mcp__server__tool`, at most 64 characters of letters, digits, `_` and `-`. A name
that had to be changed ends in a hash of the original, so that two never become one.
Descriptions are cut at 4096 bytes. `type` and `properties` are added to a schema that
lacks them, because some endpoints reject it otherwise.

# Results

Text parts are joined. Images, audio and binary resources become a short note. The
structured content is used only when there is no text. The registry then clamps the
result like any other.

# Tests

Unit tests cover names and unreachable servers. `tests/acp_integration.rs` covers a
stdio server, headers over HTTP, plan mode, and that servers end with the harness.

# Related

- [Invariants](/invariants.md#mcp-servers) — the rules this must keep.
- [Tools module](/modules/tools.md#the-approval-gate) — where calls are approved.
- [Config module](/modules/config.md#mcp) — the settings.
- [Open questions](/operations/open-questions.md) — what is left out.
