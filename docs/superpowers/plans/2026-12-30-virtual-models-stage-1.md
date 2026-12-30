# Virtual Models, Stage 1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Offer a named set of models as one selectable model: a local driver, small decision models, and a remote advisor used only when needed.

**Architecture:** A selection resolves to `Roles`, one `ModelBinding` per role; for a normal model every role is the same binding. The turn loop gets checkpoints that ask a decision model or count failures, and may fetch advice, which is recorded as a `consult` tool call. ACP code is unchanged.

**Tech Stack:** Rust 2024, tokio, reqwest, serde. No new dependencies.

**Spec:** `docs/superpowers/specs/2026-12-30-virtual-models-design.md`

## Global Constraints

- Without `[[virtual_models]]`, requests to the endpoint are the same as before.
- A decision never reaches the approval gate, containment, or the sandbox.
- Invalid, slow, or failed decision: stay local. Three failures in a row switch decisions off for the session.
- No advisor call without a visible tool call that names the model, the reason, and the tokens.
- Defaults: `timeout_secs = 10`, `max_calls_per_turn = 3`, `max_calls_per_session = 20`, `max_context_tokens = 6000`.
- Checkpoints: three failed calls in a row; the same call three times; the decision model every ten iterations.
- Subagents and research branches get no decisions and no `consult`.
- Config structs keep `#[serde(default, deny_unknown_fields)]`.
- Commands need `export PATH="$HOME/.cargo/bin:$PATH"`. Clippy stays at its 3 known warnings.

## Refinements of the spec

- "The same call three times" means **with the same result**. Running the tests again after each edit is normal work, not being stuck.
- The accuracy check is a command, `--check-decisions`, not a separate script, so it tests the prompts the harness really sends.

## Review Focus

1. `cargo test` run after every edit, with changing output: must not count as stuck (Task 4).
2. A decision model that thinks aloud or answers `Hard.`: still understood (Task 3).
3. Cancelling while a decision or advice is pending: the turn ends at once (Tasks 4 and 5).
4. A very long prompt with multi-byte text: the brief stays within its limit and does not panic (Task 4).
5. The advisor answers with nothing: the driver is told there is no advice and continues (Task 4).

---

### Task 1: Configuration and catalog

**Files:** Modify `src/config.rs`, `src/agent/models.rs`, `src/main.rs` (redaction, example config)

**Interfaces — produces:**
- `Config.virtual_models: Vec<VirtualModelConfig>`
- `VirtualModelConfig { name: String, driver: String, subagent: Option<String>, summariser: Option<String>, context_budget: Option<usize>, decisions: Option<DecisionsConfig>, advisor: Option<AdvisorConfig> }`
- `DecisionsConfig { model: String, difficulty: Option<String>, stuck: Option<String>, timeout_secs: u64 }`
- `AdvisorConfig { model: String, max_calls_per_turn: usize, max_calls_per_session: usize, max_context_tokens: usize }`
- `Config::split_model_id<'a>(&self, id: &'a str) -> Option<(LlmConfig, &'a str)>`: `None` when the backend is unknown; splits at the first `/` only, since model names can contain one
- `Config::redacted(&self) -> Config`
- Catalog entries with `backend = "virtual"`, `value_id = "virtual/<name>"`

- [ ] **Step 1: Write failing tests**
  - `config`: the TOML from the spec parses with the defaults above; `split_model_id("b/org/model")` gives model `org/model`; an unknown backend gives `None`.
  - `config`: `redacted()` hides `llm.api_key` **and** every `backends[].api_key`. Today `--print-config` shows backend keys in full.
  - `models`: a valid definition appears as `virtual/local-first`; one with an unknown backend, an empty driver, or a repeated name does not; `default_value_id` is unchanged.
  - `models`: with no definitions, the catalog equals today's.
- [ ] **Step 2:** Run `cargo test config models`. Expected: compile errors for the new names.
- [ ] **Step 3:** Implement. In `detect`, add virtual entries after probing. Warn when a role's model is not in its backend's list, and when a role would use a key inherited from `[llm]` for a different `base_url`. A backend named `virtual` is skipped with a warning only if virtual models are defined.
- [ ] **Step 4:** Add a commented-out example to `EXAMPLE_CONFIG`. Run `cargo test`. Expected: all pass.
- [ ] **Step 5:** Commit: `Add virtual model configuration and list them as models`

### Task 2: Roles in the turn loop

**Files:** Create `src/agent/roles.rs`. Modify `src/agent/mod.rs`. Test `tests/acp_integration.rs`

**Interfaces:**
- Consumes: Task 1.
- Produces: `Roles { driver, summariser, subagent: ModelBinding, context_budget: usize, decisions: Option<DecisionRoles>, advisor: Option<AdvisorRole> }`; `DecisionRoles { difficulty, stuck: ModelBinding, timeout: Duration }`; `AdvisorRole { binding: ModelBinding, limits: AdvisorConfig }`; `Roles::single(ModelBinding, usize) -> Roles`; `Agent::roles(&self, Option<&str>) -> Roles`, replacing the use of `Agent::binding` in `run_turn`

- [ ] **Step 1: Write failing integration tests**, with one mock endpoint per backend
  - `virtual_model_uses_each_role`: driver requests reach the first mock with the driver's model name; the `task` child and the summariser request (`stream: false`) reach the second with theirs.
  - `requests_are_unchanged_without_virtual_models`: the bodies of a scripted turn (tool call, then answer) have exactly the keys `model, messages, tools, stream`, the same tool names as today, and every request uses `mock-model`.
- [ ] **Step 2:** Run `cargo test --test acp_integration virtual`. Expected: FAIL, `virtual/...` is resolved to the default model.
- [ ] **Step 3:** Implement. `drive`, `drive_inner`, `execute_call` take `&Roles`. Compaction uses `roles.summariser` and `roles.context_budget`. `task` and `research` run with `Roles::single(roles.subagent.clone(), limits.context_budget)`.
- [ ] **Step 4:** Run `cargo test`. Expected: all pass.
- [ ] **Step 5:** Commit: `Resolve a selected model to one model per role`

### Task 3: Decisions

**Files:** Create `src/agent/decide.rs`

**Interfaces — produces:**
- `enum Question { Difficulty, Stuck }`, with `Question::answers(self) -> [&'static str; 2]`: `["easy", "hard"]`, `["progressing", "stuck"]`. The first answer is the one that stays local.
- `async fn ask(binding: &ModelBinding, question: Question, situation: &str, timeout: Duration, cancel: &CancellationToken) -> Result<&'static str>`
- `fn parse_answer(text: &str, answers: [&'static str; 2]) -> Option<&'static str>`

- [ ] **Step 1: Write failing tests**
  - `parse_answer`: `"hard"`, `" Hard.\n"`, `"**hard**"` and `"<think>easy?</think>hard"` give `hard`. `"it is hard or easy"`, `""` and `"maybe"` give `None`.
  - `ask` against a local test server: a valid answer; a server that never replies gives an error within the timeout; a cancelled token returns at once.
- [ ] **Step 2:** Run `cargo test decide`. Expected: compile errors.
- [ ] **Step 3:** Implement: no tools, `stream: false`, output limit 512 tokens under the backend's field name, temperature as the summariser does it. After removing `<think>` blocks, only a single-word answer counts; surrounding punctuation is ignored.
- [ ] **Step 4:** Run `cargo test decide`. Expected: PASS.
- [ ] **Step 5:** Commit: `Ask small models narrow decisions`

### Task 4: Advice and the consult tool

**Files:** Create `src/agent/advise.rs`. Modify `src/agent/mod.rs`, `src/agent/context.rs`, `src/agent/session.rs`, `src/tools/mod.rs`. Test `tests/acp_integration.rs`

**Interfaces:**
- Consumes: `AdvisorRole` (Task 2).
- Produces:
  - `ConversationState.advice_calls: usize`, stored with the session, `#[serde(default)]`
  - `ToolOutcome.rejected: bool` and `ToolOutcome::rejected(reason)`, used by every "rejected by user" path
  - `fn brief(state: &ConversationState, question: &str, max_tokens: usize) -> String`
  - `async fn consult(role: &AdvisorRole, state: &mut ConversationState, used_this_turn: &mut usize, question: &str, cancel: &CancellationToken) -> ToolOutcome`
  - `struct StuckDetector`, with `fn record(&mut self, call: &ToolCall, outcome: &ToolOutcome) -> Option<&'static str>` (the reason) and `fn reset(&mut self)`

- [ ] **Step 1: Write failing unit tests**
  - `StuckDetector`: three errors in a row give a reason; error, success, error, error does not; three rejections do not; the same call with the same output three times does; the same call with different output does not; `reset` starts over.
  - `brief`: contains the question, the latest user request, the notes and the last error; for a 1 MB prompt of `é` its estimate is at most `max_tokens`.
- [ ] **Step 2: Write failing integration tests**
  - `the_driver_can_consult_the_advisor`: `consult` is offered; its result contains the advice; the advisor's request has no `tools`.
  - `repeated_failures_fetch_advice_once`: three failing `read_file` calls lead to one advisor request, and the next driver request contains a `consult` call with its result.
  - `advice_limits_hold_across_a_restart`: with `max_calls_per_session = 1`, the second consult is refused, also after `session/load`.
  - `a_failing_advisor_does_not_end_the_turn`: HTTP 400 and an empty answer both end in `end_turn`.
  - `subagents_cannot_consult`: the child's request does not offer `consult`.
- [ ] **Step 3:** Run both. Expected: FAIL.
- [ ] **Step 4:** Implement. `consult` is offered only when `registry.depth() == 0` and an advisor is set; build the tool list in one helper, also used by the overflow retry. Advice fetched by the harness is added after all results of the current batch, as an assistant message with one `consult` call (id `advice-<uuid>`) and its result, and reported through `tool_started` and `tool_finished`. A call counts against the limits when it is sent. Title: `Advice from <model>: <reason>`. The result ends with `[<model>, N tokens]`, prefixed `about` when estimated.
- [ ] **Step 5:** Run `cargo test`. Expected: all pass.
- [ ] **Step 6:** Commit: `Let a turn ask a remote advisor, within limits`

### Task 5: Decision checkpoints

**Files:** Modify `src/agent/mod.rs`, `src/agent/context.rs` (`decision_failures: usize`, not stored on disk). Test `tests/acp_integration.rs`

**Interfaces — consumes:** `decide::ask`, `advise::consult`, `StuckDetector::reset`

- [ ] **Step 1: Write failing integration tests**, with a third mock for decisions
  - `an_easy_prompt_stays_local`: no advisor request.
  - `a_hard_prompt_gets_advice_first`: one advisor request, before the first driver request.
  - `an_unclear_decision_stays_local`: answer `maybe`; no advisor request; the turn ends normally.
  - `decisions_switch_off_after_three_failures`: the fourth prompt sends no decision request, and the chat says so once.
  - `the_stuck_question_is_asked_every_ten_iterations`: with twelve successful tool calls, exactly one `stuck` question.
  - `cancelling_a_pending_decision_ends_the_turn`: stop reason `cancelled` in under 5 seconds.
  - `decisions_do_not_replace_approval`: after `easy`, a `write_file` still asks for permission.
- [ ] **Step 2:** Run them. Expected: FAIL.
- [ ] **Step 3:** Implement at the two points in the loop. Decisions appear through `sink.reasoning` as `[<question>: <answer>, decided by <model>]`. Without an advisor, no decisions are asked, because nothing would follow from them.
- [ ] **Step 4:** Run `cargo test`. Expected: all pass.
- [ ] **Step 5:** Commit: `Decide with small models when to ask for advice`

### Task 6: Measure decision models

**Files:** Create `src/agent/decision_examples.json` (20 per question, half per answer). Modify `src/agent/decide.rs`, `src/main.rs`

**Interfaces — produces:** `--check-decisions <MODEL_ID>` (repeatable), which prints per model and question: correct out of 20, unclear answers, median and slowest time

- [ ] **Step 1: Write a failing test:** the examples load, with 10 per answer.
- [ ] **Step 2:** Implement with `include_str!`. Run examples one after another per model, so times are realistic.
- [ ] **Step 3:** Measure `granite-4.2-8b-GGUF-Q4_K_M` and `qwen3.5-4b-FLM`, one at a time. If both score under 15 of 20 on a question, stop and discuss the prompt or the checkpoint before continuing.
- [ ] **Step 4:** Commit: `Add a check for how well models decide`

### Task 7: Documentation and live test

**Files:** Modify `README.md`, `knowledge/` (agent, config, tools, invariants, architecture, state, log)

- [ ] **Step 1:** Document configuration, triggers, limits, what the advisor receives, and the advice to use small models that stay loaded. The README names no particular client, server, or model.
- [ ] **Step 2:** Validate `knowledge/` with `/okf-skills:validate knowledge --strict`. Expected: no issues.
- [ ] **Step 3:** Run one turn against the live local endpoint, with local models in every role, including the advisor. Expected: `end_turn`, with a visible decision.
- [ ] **Step 4:** Run `cargo test` and clippy. Commit: `Document virtual models`
- [ ] **Step 5:** Review by GLM 5.3 Flash through Mistral Vibe; check and fix its findings.
