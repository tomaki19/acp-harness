---
type: Runbook
title: Live endpoint
description: The local Lemonade server used for end-to-end verification, the models it serves, and how to configure the harness against it.
tags: [runbook, endpoint, testing]
generated:
  by: process:okf-migrate
  at: 2026-12-29T19:25:00Z
---

# The test endpoint

A local Lemonade server on `http://127.0.0.1:13305/v1`, no API key. This is the
default in [config](/modules/config.md#llm), so no configuration is needed to use
it.

```sh
./target/debug/acp-harness --check
```

# Available models

Read from `/v1/models`:

| Model id | Notes |
|---|---|
| `Inkling-2-Mini-GGUF-modelscope-UD-Q4_K_XL` | **The default.** Small, fast, completes the smoke test |
| `qwen3.5-4b-FLM` | A reasoning model — useful for exercising `reasoning_content` streaming |
| `inkling-2-mini-FLM`, `inkling-2-dflash2-mini-FLM` | Other Inkling builds |
| `granite-4.2-8b-GGUF-Q4_K_M` | |
| `Ornith-1.5-9B-GGUF-Q4_K_M-ornith-ai` | |
| `Qwen4-35B-A3B-GGUF-UD-Q4_K_XL` | Larger; slower on CPU |
| `NVIDIA-Nemotron-3.5-Lightning-30B-A3B-GGUF` | |
| `embed-gemma-300m-FLM` | Embeddings only — not a chat model |

Point at another model without editing the file:

```sh
HARNESS_MODEL=qwen3.5-4b-FLM ./target/debug/acp-harness --check
```

# Installed profiles on this machine

The binary is at `~/.local/bin/acp-harness` and the default configuration at
`~/.config/acp-harness/config.toml` already targets this server, so a bare
`acp-harness` uses it. A second profile for the Mistral cloud API lives at
`~/.config/acp-harness/config-mistral.toml`; see [state](/state.md).

# Testing a reasoning model

Reasoning models tend to disagree with OpenAI's newer rules. For one of those:

```toml
[llm]
temperature = 0.2                  # omit for OpenAI reasoning models
max_tokens_field = "max_completion_tokens"
echo_reasoning = false
```

Local Lemonade models accept the defaults. See
[LLM module](/modules/llm.md#endpoint-quirks).

# What a healthy smoke run looks like

```
$ python3 scripts/acp_smoke.py
22 notes.txt
hello from the harness
   [tool_call] in_progress Run od -c notes.txt
   [permission] Run: od -c notes.txt -> allow_once
   [tool_call_update] completed
prompt finished: stopReason=end_turn
permission prompts: 4
```

The turn takes a couple of minutes on a small local model; the log line
`turn finished ... iterations=6 stop=EndTurn` confirms the loop terminated on its
own rather than hitting `max_iterations`.

# Verifying a specific fix

| Fix | How to see it live |
|---|---|
| Compaction | Set `limits.context_budget` low (e.g. 8000) and run a long prompt; watch for a compaction update and a coherent continuation |
| Truncation | Run a command with large output (e.g. `seq 1 100000`); the tail must be present |
| Sandbox | Ask the model to run `ls /run` and `ip a`; `/run` is a fresh tmpfs and there is no network |
| Approval | Every mutating tool call must produce a `[permission]` line |
| Browser | `fetch_url` on a public page; a `127.0.0.1` or `[::1]` target must be refused |
| Persistence | Run a prompt, note the session id, then `session/load` in a new process |

# If the endpoint is down

`--check` reports a connection failure. The smoke script will fail during the
first turn. Nothing about the harness itself is broken — restart the server before
investigating.

# Related

- [Build and test](/operations/build-and-test.md) — the surrounding commands.
