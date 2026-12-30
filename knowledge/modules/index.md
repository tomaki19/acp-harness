# Modules

Source-level reference. Each file describes one module's public surface, the
contracts it must honour, and the tests that pin them.

* [acp](/modules/acp.md) - The ACP server adapter: sessions, prompts, permission requests, streaming updates, session load.
* [agent](/modules/agent.md) - The turn loop, `AGENTS.md` and skills, context compaction, notes, subagent delegation, peer delegation, and research fan-out.
* [llm](/modules/llm.md) - The OpenAI-protocol client: SSE streaming, retries, cancellation, and endpoint quirks.
* [tools](/modules/tools.md) - The tool registry and every tool's contract, plus the approval gate and output clamping.
* [mcp](/modules/mcp.md) - The client's MCP servers: connecting, naming, calling, and stopping them.
* [policy](/modules/policy.md) - Workspace containment, path resolution, the approval policy, and the command allowlist.
* [config](/modules/config.md) - Every configuration knob, its default, and why the default is what it is.
