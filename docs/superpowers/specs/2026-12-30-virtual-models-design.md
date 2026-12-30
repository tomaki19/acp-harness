# Virtual models: local first, remote when needed

Status: approved 2026-12-30

## Why

Cheap local models should do the work, and a costly remote model should be used
only when it is needed. Small specialised local models should make narrow
decisions, such as whether help is needed.

A **virtual model** combines several real models, from one or more backends, and
appears to the client as one selectable model.

## Goals

- Local by default; every call to the advisor has a reason, a limit, and is visible.
- Each role, and each kind of decision, can use its own model.
- Purely optional configuration.

## Not goals

- No general workflow language, and no user-defined roles.
- No price tracking. Limits count calls, and the chat shows tokens.
- No panel of models with a judge, and no remote model leading the work.
- No change of the default model for new sessions.

## Must not happen

- **Existing setups change.** Without `[[virtual_models]]`, one model does
  everything, and the harness sends exactly the requests it sends today.
- **A model grants a permission.** Decisions never reach the approval gate,
  containment, or the sandbox.
- **Hidden spending.** No advisor call happens without a line in the chat. (Giving
  another role a remote model is the user's own choice, and is not limited.)

## Approaches considered

| Approach | Trade-off |
|---|---|
| **A. Checkpoints in the harness (chosen)** | Predictable, testable, can be capped; decides only at built-in moments |
| B. The driver decides through a tool | Smallest change; small models often do not notice they are stuck |
| C. Configurable workflows | Most flexible; much more to build and hard to debug |

Chosen by the user: A. The `consult` tool from B is kept as an extra trigger.

## Configuration

```toml
[[backends]]
name = "remote"
base_url = "https://api.example.com/v1"
api_key = "..."

[[virtual_models]]
name = "local-first"                    # selectable as virtual/local-first
driver = "default/<local model>"        # the only required role
# Optional; each falls back to the driver.
subagent = "default/<small model>"      # task and research
summariser = "default/<small model>"
# Optional; the context window of the driver. Falls back to limits.context_budget.
context_budget = 131072

[virtual_models.decisions]              # leave out for no decision models
model = "default/<small model>"         # used for every decision not named below
# difficulty = "default/<specialist>"
# stuck = "default/<specialist>"
# review = "default/<specialist>"       # stage 2
timeout_secs = 10

[virtual_models.advisor]                # leave out to never escalate
model = "remote/<large model>"
max_calls_per_turn = 3
max_calls_per_session = 20
max_context_tokens = 6000               # most that one question may send
```

A model is named `backend/model`, as in the model list today. A definition that
names an unknown backend, reuses a name, or has no driver is skipped with a
warning. A model missing from its backend's list only causes a warning, because
some servers hide models. The backend name `virtual` is reserved once a virtual
model is defined.

## How a turn runs (stage 1)

1. **Difficulty.** Once per prompt, the decision model answers `easy` or `hard`.
   `hard` gets advice before the driver starts.
2. **The driver works** with the usual tools and approvals, plus
   `consult(question)` when an advisor is configured.
3. **Stuck.** Advice is fetched when
   - three tool calls in a row fail, or the same call is made three times, or
   - the decision model, asked every ten iterations, answers `stuck`.

   A call the user rejected is not a failure. After advice, the counters restart.
4. **The turn ends** as it does today.

### Decisions

One decision is one short request without tools: the user's request, the last
few steps cut to size, and the allowed answers. The reply must be one of those
answers. Anything else, an error, or a timeout means **stay local**. After three
failures in a row, decisions are off for the rest of the session and the chat
says so.

### Advice

The advisor gets no tools and not the full conversation. It receives a brief of
at most `max_context_tokens`: the user's request, the agent's notes, recent steps
and errors, and the question.

Advice requested by the harness is stored as if the driver had called `consult`:
one tool call and its result. The transcript stays valid for strict endpoints,
survives a session reload, and does not disturb the local prompt cache.

### Limits and failures

Limits count calls to the advisor. The session count is stored with the session,
so a restart does not reset it. When a limit is reached, or the advisor fails,
the driver is told that no advice is available and continues alone.

### What the user sees

- `Advice from <model>: <reason>` as a tool call, with the tokens used
  (estimated if the endpoint does not report them).
- Decisions as short notes in the thinking stream.
- One line when a limit is reached or decisions are switched off.

## Stage 2: review and takeover

Designed in outline here, and detailed after stage 1 has been used.

- **Review.** After a turn that changed something, the decision model answers
  `skip`, `local`, or `unsure`; `unsure` uses the advisor. Findings go back to
  the driver, at most twice.
- **Takeover.** If the driver is still stuck after advice, the remote model drives
  the rest of the turn, up to an iteration limit. It is off unless configured,
  because it sends the whole conversation. Reasoning text is removed first when
  the remote endpoint does not accept it.

## Changes in the code

| Where | What |
|---|---|
| `config.rs` | The settings above |
| `agent/models.rs` | Virtual entries in the catalog |
| `agent/roles.rs` (new) | Resolves a selection to one model per role. For a normal model, every role is that model |
| `agent/decide.rs` (new) | Asks one decision, parses it, applies the fallback |
| `agent/advise.rs` (new) | Builds the brief, calls the advisor, keeps the limits |
| `agent/mod.rs` | Checkpoints in the loop; uses the role's model for compaction and subagents |
| `agent/session.rs` | Stores the session's advice count |

`acp` needs no protocol change: a virtual model is one more entry in the
existing model selector.

Subagents and research branches run on the `subagent` model without decisions
or `consult`, so parallel work cannot multiply remote calls.

## Risks

- **Decision quality is unknown.** Before relying on any model, a script asks it
  about 20 labelled examples per decision and reports accuracy and speed. The
  defaults for the checkpoints follow from that.
- **Memory and loading time.** Several local models may not fit in memory
  together, and a server that swaps models will be slow. The documentation says
  to prefer small helper models that stay loaded.
- **Privacy.** Briefs can contain code and command output. The documentation says
  so next to the setting.
- **Keys.** Today a backend without its own `api_key` inherits the one from
  `[llm]`. That stays, but a virtual model that mixes such backends logs a
  warning, since one provider's key would be sent to another.

## Tests

- Without virtual models, recorded requests are the same as before.
- Local and remote mock endpoints: easy stays local; hard asks once; repeated
  failures ask once; a rejected permission does not.
- Limits hold within a turn, and across a restart.
- Invalid, slow, and failing decisions stay local. A failing advisor does not end
  the turn.
- Compaction and subagents use their role's model.
- A decision model's answer cannot skip an approval.

## Left to the builder

Prompt wording, how the brief is trimmed, and names inside the code. The numbers
(three failures, ten iterations, ten seconds) are starting values to adjust after
measuring.
