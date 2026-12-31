---
type: Module Reference
title: llm module
description: The OpenAI chat-completions client — SSE streaming, retries, cancellation, and the endpoint quirks each model family demands.
resource: src/llm/
tags: [llm, openai, module, http]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-30T17:00:00Z
---

# Files

| File | Contents |
|---|---|
| `llm/client.rs` | `LlmClient`, `stream`, `complete`, `complete_cancellable`, SSE parsing, retries, `CANCELLED` |
| `llm/types.rs` | Wire types: `Message`, `ToolCall`, `ToolDefinition`, `ChatRequest`, `TokenLimit`, `AssistantTurn`, `Usage`, `ChatChunk`, `Delta`, `TurnAccumulator` |

# Public surface

| Method | Use |
|---|---|
| `LlmClient::new(&LlmConfig)` | Builds the `reqwest` client: timeouts, extra headers, optional bearer key. Built on `http::client`, which sets the TLS provider and trusts the bundled certificates, not those of the system: without any there, `reqwest` builds no client at all |
| `stream(&ChatRequest, &CancellationToken, &mut impl FnMut(LlmEvent))` | Streaming turn; deltas arrive as `LlmEvent::Text` / `LlmEvent::Reasoning` |
| `complete(&ChatRequest)` | Non-streaming convenience wrapper |
| `complete_cancellable(&ChatRequest, &CancellationToken)` | What `maybe_compact` uses for summarisation |
| `list_models()` | Backs `--check` |

# Streaming

The response is SSE. `find_frame_end` handles both `\n\n` and `\r\n\r\n`; a
frame whose payload is `[DONE]` ends the stream. A stream that ends without a
finish reason or `[DONE]` returns what accumulated with `AssistantTurn::interrupted`
set, and the agent ends the turn as `StopReason::Interrupted`. A last frame without
a blank line after it still counts.

`reasoning_content` is captured separately from `content` so a reasoning model's
thinking can be streamed to the client without polluting the answer. Whether it is
echoed back in later requests is `llm.echo_reasoning`.

# Cancellation

`CANCELLED` (`"__harness_cancelled__"`) is a distinct error string, not a variant,
so callers can tell "the user cancelled" from "this failed". The token is checked
between chunks; cancelling mid-stream yields `CANCELLED` and the agent turns that
into `StopReason::Cancelled`, not an error.

# Retries

Retryable means: transport failure (timeout, connect, request), HTTP 429, or 5xx —
and only **before any output has been emitted**. The agent's overflow recovery
follows the same rule, for the same reason. Retrying after partial output
would duplicate text on the client. Backoff is 0.5s, 1s, 2s, 4s, capped at 8s, for
`llm.max_retries` (default 3). A `Retry-After` header is waited out up to
`MAX_RETRY_AFTER` (120 s); a longer one fails at once.

Failures are a typed `LlmError` (message, status, `transient`, `retry_after`) in the
anyhow chain. Classify by its fields, not by the text.

# Endpoint quirks

**Content may be a list of parts.** Some reasoning models send `thinking` and `text`
parts instead of a string. `split_content` handles both forms, streamed or not. The
part list that ends the thinking also holds the first words of the answer, so skipping
it loses them.

Model families disagree about what they accept. These are configuration, not
detection — the harness does not probe for the right combination.

| Knob | Why |
|---|---|
| `api_key` | Optional. Sent as `Authorization: Bearer`. Local servers usually need none |
| `temperature` | Defaults to `None` (omitted). OpenAI reasoning models reject any value but their default |
| `max_tokens_field` | `max_tokens` for older/local servers, `max_completion_tokens` for OpenAI reasoning models. `TokenLimit::named` carries the name into the body |
| `echo_reasoning` | Some endpoints reject an assistant message that carries `reasoning_content` back |
| `extra_headers` | Gateways that need routing hints |
| `request_timeout_secs` | Whole request. Default 3600, because a long local generation can exceed any sane request timeout |
| `read_timeout_secs` | Maximum gap between chunks. Default 120. The useful knob for slow local models |

# Base URL convention

`base_url` **includes** the API prefix, e.g. `http://127.0.0.1:13305/v1`.
`completions_url()` and `models_url()` append `/chat/completions` and `/models`.

# Tests

`client.rs` unit tests cover frame-boundary detection (`\n\n` and `\r\n\r\n`), the
`[DONE]` marker, `reasoning_content` capture, empty-delta-with-finish-reason,
retry classification, and backoff growth.

# Related

- [Config module](/modules/config.md) — `LlmConfig` defaults.
- [Live endpoint](/operations/live-endpoint.md) — the local server these defaults target.
