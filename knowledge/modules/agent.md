---
type: Module Reference
title: agent module
description: The turn loop — model calls, tool dispatch, project instructions, skills, context compaction, notes, subagent delegation, peer delegation, and research fan-out.
resource: src/agent/
tags: [agent, loop, module]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-31T09:57:00Z
---

# Files

| File | Contents |
|---|---|
| `agent/mod.rs` | `Agent`, `run_turn`, `drive`, tool-call dispatch, subagents, peers, research |
| `agent/context.rs` | `ConversationState`, token estimation, `maybe_compact`, `is_context_overflow` |
| `agent/instructions.rs` | `ProjectInstructions` — `AGENTS.md` loading, root and nested |
| `agent/skills.rs` | `SkillCatalog` — skill discovery and the `skill` tool |
| `agent/models.rs` | `ModelCatalog` — detection of every model the configured backends serve |
| `agent/roles.rs` | `Roles` — which model does what in a turn |
| `agent/decide.rs` | Decisions by small models, and the check that measures them |
| `agent/advise.rs` | The `consult` tool, the brief, `StuckDetector` |
| `agent/prompt.rs` | The system prompt, assembled per turn |
| `agent/session.rs` | `SessionStore` — on-disk transcripts, and saved tool output |
| `agent/improve.rs` | The `improve` tool — scored search in scratch copies |

# Entry point

```rust
pub async fn run_turn(
    &self,
    state: &mut ConversationState,
    registry: &ToolRegistry,
    approver: Arc<dyn Approver>,
    prompt: &str,
    sink: &dyn EventSink,
    cancel: &CancellationToken,
    model: Option<&str>,
) -> Result<TurnResult>
```

`run_turn` pushes the user message, increments the turn counter, calls `drive`,
then persists the session **whatever the outcome** — a failed or cancelled turn's
partial work is still the truth about that session.

`drive` is shared by top-level turns and subagents so both behave identically.

# Model selection

Every turn runs against a `ModelBinding { client, llm, model }` resolved from a
selection id `backend/model` via `Agent::binding(selection)`. The catalog is
built once per process:

- `ModelCatalog::configured_only` is the synchronous fallback: just the
  `[llm]` model as `default/<model>`.
- `Agent::with_detected_models(config)` (used by `acp::serve`) probes
  `/models` on `default` and every `[[backends]]` entry concurrently, with a
  5 s timeout per backend; a backend that cannot be reached contributes no
  models. The configured default model is always present even when its
  endpoint hides it.
- An unknown selection never fails the turn — it falls back to the default.

`ModelBinding` is self-contained and `Clone` (reqwest clients are `Arc`
inside), so research branches and subagents take owned copies instead of
borrowing the orchestrator.

## Thinking level

`[llm].reasoning_levels` (or a backend's own, inherited like the other
request-shape keys) lists what an endpoint accepts as `reasoning_effort`, e.g.
`["low", "medium", "high"]`. When the list is non-empty, the ACP layer offers
a `thought_level` config option — the category Paseo renders as its thinking
picker — with the first level as the default. The client's choice is held per
session in its own lock, threaded through `run_turn` into `Roles`, and sent on
every request of the driver and its subagents. Decision models keep their own
`reasoning_effort` (`"none"` by default): they must answer in one word, not
think. An empty list means no selector and no field, exactly as before.

# Virtual models

`Agent::roles(selection)` turns a selection into `Roles`: driver, summariser,
subagent, and optionally decision models and an advisor. A normal model gives
`Roles::single`, where one model has every role and requests are unchanged.
`virtual/<name>` resolves a `[[virtual_models]]` entry; one with an unusable model
is left out of the catalog. `Roles::for_subagent` drops decisions and advisor, so
parallel work cannot multiply remote calls.

**Advice** (`advise.rs`). `consult` is offered only with an advisor. The harness
also fetches advice itself, through `advise::fetch`, which adds a `consult` call
and its result as if the driver had asked. This happens before the first step or
after a whole batch, never between results. Its ids are nine letters and digits,
the only form some endpoints accept. `brief` limits what is sent and favours the
newest steps. Calls count when sent, in `ConversationState::advice_calls`, which is
persisted. Any failure is a tool error, and the turn goes on.

**Triggers.** `StuckDetector` needs no model: three failures in a row, or the same
call with the *same result* three times. A successful file change forgets successful
results, so tests that pass again after each edit do not count; the same error does.
A refusal by the user is not a failure.
`decide::needs_help` asks for the difficulty once per prompt, and for progress
after every tenth iteration, also when no advice is left.

**Reminder** (`advise::remind`). When progress advice was not followed by a file change, or
a limit is reached, the harness writes the `consult` result itself: edit now, answer now,
or ask the user. At most once in ten steps. New errors, and advice that failed to
arrive, still go to the advisor. Without the reminder, a driver that ignored two pieces of advice used up the limit and
then searched on unchecked. Edits made by a command are not noticed, so the text also fits
work that has begun.

**Abilities** (`advise::abilities`). The advisor is told the driver's tools and, unless
`console.allow_network` is set, that its commands have no network. It used to suggest `curl` and `git push`, which had to fail.

**Decisions** (`decide.rs`). Two allowed answers, the local one first. Anything else
is a failure and stays local; three in a row switch decisions off until the
process restarts (`decision_failures` is not stored). `reasoning_effort = "none"`
matters: a local model at 7 tokens/s thought for 45 s before its one-word answer.
The question is repeated after the quoted situation, because small models otherwise
follow the request they should judge ("answer in three sentences").

# Project instructions

`ProjectInstructions::load` runs at the start of `drive_inner`, not in
`run_turn`, so it also covers subagents and research branches. They
start with the directories the parent has found. What they find themselves is not
handed back: the parent loads a directory's file when it works there. After every
tool call, `discover` looks for files between the workspace root and the path
the call touched. Directories found that way are kept in
`ConversationState::instruction_dirs` and persisted, then re-validated on load.

Only paths passed to a tool count: `path` for the file tools and `cwd` for
`run_command`. A path inside a shell command line is not parsed.

Rendered text goes into the system prompt, so compaction cannot drop it, and
`system_message` is used both to measure and to send it. Files are re-read each
turn; an edit made mid-turn applies from the next one.

# Skills

`SkillCatalog::discover` runs once per turn in `ToolRegistry::new`; subagents
share the result. Only names and descriptions enter the prompt. `load` opens
files through a `Workspace` rooted at the skill's own folder. The frontmatter
reader handles top-level strings only; it is not a YAML parser.

`disable-model-invocation: true` keeps a skill out of the prompt, `user-invocable:
false` out of the client's commands. A prompt starting with `/name` of a command is
handled by `load_invoked_skill`: it adds a `skill` call and its result to the
conversation before the first model request, without approval, because the user named
the skill. Any other text after a slash, such as a path, is an ordinary prompt.

# The loop

Per iteration, up to `limits.max_iterations` (default 80):

0. Before the first iteration only: the difficulty decision, if configured.
1. `context::maybe_compact` — summarise old messages if over budget.
2. `build_request` — system prompt (with notes and summary) plus history, plus
   tool definitions.
3. `llm.stream` — text and reasoning deltas go to the sink as they arrive.
   A context-overflow error is caught here and retried once (below).
4. If the turn carries tool calls, dispatch each one and push the results as
   `role: "tool"` messages; loop again. A call that never runs — because the turn
   was cancelled mid-batch — gets a synthetic result, so the transcript stays
   well-formed.
   After the batch, fetch advice if the turn looks stuck.
5. Otherwise return with the stop reason.

Finish reasons are handled before tool calls: `length` returns `MaxTokens`,
`content_filter` returns `Refusal`, and a lost connection returns `Interrupted`.
All push the partial message through `into_cut_short_message`, which drops the
unanswered tool calls and adds a note.

## Batching

A batch is one iteration. The loop counts model calls, not tool calls, so the
calls of one assistant message are all answered before the next request and
together cost one step of `max_iterations`. Neighbouring calls that only read, and
`task` calls, run at the same time (`side_by_side`, `execute_together`); the rest runs
one after the other. Results always keep the order of the calls.

That is why `agent/prompt.rs` asks the model to batch independent steps instead
of keeping each call alone: a turn that serialises its reads and its checks runs
out of budget on work that would have fit. The shape is held in place by
`a_batch_of_calls_costs_one_iteration_and_keeps_their_order` in
`tests/acp_integration.rs`.

## Per-request cost

Everything in the message list is re-sent on every request, so two things are
kept small on purpose:

- **Reasoning traces.** `context::trim_reasoning` runs at the top of each
  iteration and keeps the trace of the last `limits.keep_reasoning_messages`
  (default 1) assistant messages. A thinking model's chain can cost as much as
  the answer it led to, and an old one is dead weight: the model continues from
  the newest message, not from what it thought five calls ago. `0` drops every
  trace, for endpoints that reject `reasoning_content` in the request.
  `[llm].echo_reasoning` still decides whether traces are stored at all.
- **Results the agent produces itself.** [`ToolOutcome::clamp`] covers what the
  registry runs (files, commands, fetches). `task`, `research`, `delegate`,
  `improve` and `consult` bypass it, so `add_result` shortens them the same way. Without it a subagent's answer or a research digest entered
  history at any size and was re-sent for the rest of the session.

# Compaction

See the `context.rs` section below and
[invariants](/invariants.md#context).

- Triggers when `estimated_tokens(fixed_overhead) > context_budget * compact_threshold`
  (default 65% of 131072).
- `fixed_overhead` is the system prompt plus every tool schema. Omitting it made
  the estimate wrong by thousands of tokens.
- The split point never lands inside a tool exchange: `safe_split_index` walks
  back past `role: "tool"` messages, then forward by whole exchanges while the tail is
  larger than half of the room below the threshold. With files of 30 KB per step and a
  32k window this cut 24 summaries in 30 steps to 9.
- The summariser sees the start and the end of long results.
- Dropped messages are summarised by the model into a handover note; if
  summarisation fails, a mechanical digest is used instead, because losing the run
  is worse than a terse summary.
- On cancellation the messages are **restored** and the function returns
  `Cancelled`: cancellation is a turn ending, not a summariser failure, and the
  caller must not report a full context as an error.
- The latest user request is put back at the front if it was dropped (or a short
  "continue" message if there is none), so the task survives and the history opens
  on a user message.

## Overflow retry

The estimate is a heuristic; the endpoint is the authority. If the endpoint
reports a context-overflow error, the loop compacts once with
`compact_threshold: 0.0` and `keep_recent_messages.min(4)`, then retries the
request a single time. If nothing further can be dropped, it returns the original
error with an explanation. It does not loop.

Servers word this differently ("context length", "maximum context", "context
size", "prompt is too long"), because the response is cheap and safe. It
deliberately **excludes rate limits**: those mention tokens too, and compacting to
fix one throws context away for nothing.

The retry happens only if **nothing has been emitted**. Once a delta reached the
client, replaying the turn would duplicate it.

# Tool dispatch

`update_notes`, `delegate`, `research`, `task`, `improve`, and `consult` are handled inside the agent
because they need conversation state or the registry. Everything else goes to
`ToolRegistry::execute`.

Malformed JSON in `call.function.arguments` becomes a tool *error* with the raw
arguments attached, not a turn failure — the model can correct itself.

## `update_notes` — externalised context

Replaces `state.notes`. The system prompt shows `state.shown_notes`, which is brought up
to date when messages are dropped and when a session is loaded. Until then the call
itself is in the history. A change of the prompt would cost the cache of all that
follows: measured with GLM 5.3, 896 instead of 5248 cached tokens.

## `propose_plan` — the end of plan mode

Only in plan mode, and only for the main agent. The plan goes out as text, since not
every client shows what a question is about, and `Approver::approve_plan` asks. On
approval the mode changes and the same turn carries the plan out with the tools of the
new mode.

## `Reviewer` — the model of `[auto]`

`run_turn` hands the registry a `Reviewer` (`src/agent/decide.rs`) with the user's
messages, and subagents share it. It asks `Question::Risk` for one action at a time, with
the last five messages. An action over 8000 bytes, or three failures in a row, go to the
user. Compaction can remove an older "do not push" from what it sees.

## `task` — orchestrator and workers

Spawns a subagent via `registry.for_subagent()` (depth + 1) with its own empty
`ConversationState`, a brief, and a `NullSink`. Refused at
`limits.subagent_depth` (default 2).

**A subagent that stopped for any reason other than `EndTurn` did not finish.**
Its output is returned as a tool *error* with the partial text clearly marked as
not a completed result. Silently reporting partial text is how a harness
manufactures fake success.

## `delegate` — agent-to-agent

Prompts another ACP agent as a peer subprocess (`src/acp_client.rs`) with the
peer's `command` + `args`, forwarding permission requests. Off by default:
`delegate.peers` is empty, so no peer is advertised. Same rule as `task` — a peer
whose stop reason is not `end_turn` is reported as an error.

## `research` — brute-force fan-out

`fan_out` sends model-written sub-questions in parallel (`research.concurrency`,
default 4), bounded by `research.max_branches` (default 4) and
`research.branch_timeout_secs` (default 240), and collates an excerpt
(`branch_excerpt_chars`, default 1200) from each. A branch that fails is reported
as a failure, never as a finding of "nothing there". Branch answers that are
identical after normalisation are folded into a pointer to the first branch, so
two branches reaching one conclusion do not read as two findings. A branch that
stopped early is labelled incomplete.

## `improve` — scored search

`improve::run` checks the task, asks once, and calls `search`. `programs` finds what the
score command runs, through `cd`, wrappers such as `env`, `sh -c`, `python -m` and `make`; a
changeable file among it is refused. That stops mistakes, not intent: see
[open questions](/operations/open-questions.md). Two `Tree`s are copied
into `$XDG_CACHE_HOME/acp-harness/improve/<uuid>`: `trial` for the attempts, `scoring`
for the score command. The best files are held in memory (`Files`) and put back into
`trial` before each attempt. Each attempt is a `run_branch` with a registry on `trial`,
at depth 1, without MCP servers and peers, and with a `ScratchApprover`.

After each score, `Tree::fixed` compares what must not change, by inode and time of last
status change; files the first run of the command wrote itself, and build folders, do
not count. New files are removed. The score is the last number of the last line, and the
median of `runs`. `Found::apply` writes the result through the registry.

The copies are removed when the search ends, by `remove_copies` when the harness ends,
and after a day if it was killed. See [invariants](/invariants.md#scored-search).

# context.rs

| Item | Notes |
|---|---|
| `ConversationState { messages, summary, notes, shown_notes, turns, .. }` | `summary` and `notes` live outside `messages` |
| `estimated_tokens(fixed_overhead)` | character-based estimate plus the fixed overhead |
| `maybe_compact(state, limits, llm, model, fixed_overhead, summariser, cancel)` | returns `NotNeeded`, `Cancelled`, or `Compacted { dropped, summary_len }` |
| `SummariserSettings { max_tokens_field, max_tokens, temperature }` | the endpoint's request shape, so the summariser does not hardcode `max_tokens` |
| `is_context_overflow(&anyhow::Error) -> bool` | broad needle match on the error text, never for status 429 |
| `safe_split_index(messages, keep, max_tokens)` | never splits a tool exchange |

# session.rs

`SessionStore` writes `SessionRecord` + `PersistedState` (messages, summary,
notes, turns, advice calls, model, thinking level, mode, cwd) to `$XDG_STATE_HOME/acp-harness/sessions` by default. `save` is
best-effort (a warning, not a failure), `load` returns the state plus cwd and
message count, and `list` powers session discovery. Files are 0600
and a folder it creates is 0700. Gated by
`session.persist` (default true); `initialize` advertises `load_session` with the
same flag.

# Tests

Unit tests in `agent/` cover compaction boundaries, cancellation restore,
overflow detection, prompt assembly, and session round-trips. Live behaviour is
exercised by `scripts/acp_smoke.py`.

# Related

- [LLM module](/modules/llm.md) — the client `stream` calls.
- [Tools module](/modules/tools.md) — what `execute` gates and runs.
