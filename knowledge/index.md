---
okf_version: "0.3"
title: acp-harness
description: Project knowledge for acp-harness, a sandboxed ACP agent harness in Rust.
---

# Start here

* [Project overview](/overview.md) - What acp-harness is, what it is built on, and how to run it in one page.
* [Current state](/state.md) - Branch, commit, test status, and what is genuinely left. Read this before touching anything.
* [Architecture](/architecture.md) - How ACP, the agent loop, the LLM client, tools, and policy fit together.

# The eight agent shapes

* [Eight shapes coverage](/shapes.md) - Which of Yacine Mahdid's eight agent shapes are implemented, and where the code for each lives.

# Design rules that must not be broken

* [Invariants](/invariants.md) - Hard-won constraints. Violating one of these re-introduces a bug that was already fixed.
* [Known pitfalls](/pitfalls.md) - Traps that cost real debugging time: ACP routing, serde shapes, sandbox mounts, test infrastructure.

# Module reference

* [acp module](/modules/acp.md) - The ACP server: sessions, prompts, permission requests, streaming updates.
* [agent module](/modules/agent.md) - The turn loop, `AGENTS.md` and skills, compaction, notes, delegation, and research fan-out.
* [llm module](/modules/llm.md) - The OpenAI-protocol client, streaming, retries, cancellation, and endpoint quirks.
* [tools module](/modules/tools.md) - Tool registry, approval gate, output clamping, and every tool's contract.
* [mcp module](/modules/mcp.md) - The client's MCP servers: connecting, naming, calling, and stopping them.
* [policy module](/modules/policy.md) - Workspace containment, path resolution, approval policy, and the command allowlist.
* [config module](/modules/config.md) - Every configuration knob, its default, and why the default is what it is.

# Working on it

* [Build and test](/operations/build-and-test.md) - Commands, expected output, and the one environment quirk (rustup PATH).
* [Live endpoint](/operations/live-endpoint.md) - The local Lemonade server used for end-to-end checks, including which models work.
* [Packaging and installation](/operations/packaging.md) - Building the distributable .tar.gz, what it contains, and how to install it.
* [Review process](/operations/review.md) - How to commission and collect an independent review from a Claude agent.
* [Review record, 2026-12-29](/operations/review-2026-12-29.md) - The independent verdict on the six-fix pass: 18 findings, all since fixed. Read it when a similar bug shape appears.
* [Open questions](/operations/open-questions.md) - Unresolved decisions and things worth investigating next.
