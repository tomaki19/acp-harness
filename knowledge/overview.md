---
type: Project Overview
title: acp-harness
description: A local, sandboxed AI agent harness in Rust that speaks ACP, talks any OpenAI-compatible endpoint, and implements the eight agent shapes.
resource: https://ai.engineer/talks/QMtY2ZVLyUY-agent-shapes-from-long-horizon-open-ended
tags: [overview, rust, acp, agent-harness]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-30T12:59:49Z
---

# What it is

`acp-harness` is a standalone binary that an ACP client (Paseo, Zed, or the
bundled `acp_smoke.py`) spawns over stdio. The client owns the UI; the harness
owns the model loop, the tools, and the policy between them.

Three requirements shape every decision:

1. **It speaks ACP.** Sessions, prompts, streamed updates, cancellation, and
   human approval all travel over the Agent Client Protocol, so any ACP client
   works without a bespoke integration.
2. **It talks to any OpenAI-protocol endpoint**, local or remote, with an
   optional API key. There is no provider SDK and no vendor lock.
3. **It is safe.** Filesystem access is confined to workspace roots, the console
   runs inside a bubblewrap sandbox, the browser refuses private addresses, and
   mutating operations require human approval.

The design target is the eight agent shapes from Yacine Mahdid's talk
[Agent Shapes: From Long-Horizon to Open-Ended](https://ai.engineer/talks/QMtY2ZVLyUY-agent-shapes-from-long-horizon-open-ended).
Coverage is tracked in [eight shapes coverage](/shapes.md).

# Layers

```
ACP client (Paseo)
      │  stdio, JSON-RPC
      ▼
acp module           ← protocol adapter, the only ACP-aware layer
      ▼
agent module         ← turn loop, context, delegation, research
      ▼
llm module           ← OpenAI-protocol client, streaming, retries
tools module         ← registry, approval gate, output clamping
      ▼
policy module        ← workspace containment, allowlist, approval policy
```

The agent, tools, and policy layers are protocol-agnostic on purpose. That is
what lets the loop be driven from a unit test with no client and no socket.
See [architecture](/architecture.md) for the call flow.

# Running it

```sh
cargo build
./target/debug/acp-harness --check              # probe the endpoint and model
./target/debug/acp-harness --print-config       # effective config, key redacted
./target/debug/acp-harness                      # serve ACP on stdio
./target/debug/acp-harness --init-config        # write a commented example config
./target/debug/acp-harness login <base_url>     # store an API key for all profiles
```

Config lives at `$XDG_CONFIG_HOME/acp-harness/config.toml` unless `--config`
(or `HARNESS_CONFIG`) says otherwise. Every knob is documented in
[config](/modules/config.md).

It follows the project's `AGENTS.md` files and offers agent skills to the model;
see [agent module](/modules/agent.md#project-instructions).

# What it is not

- Not a headless browser. `fetch_url` retrieves and reduces text; it does not run
  JavaScript or render.
- Not a sandbox for arbitrary code. The console sandbox contains commands, but it
  is not a security boundary against a determined attacker with a kernel exploit.
- Not a search engine. `research` fans out model-written questions; it has no
  crawler and no ranking.

Details and limits: [known pitfalls](/pitfalls.md), [open questions](/operations/open-questions.md).
