# Update Log

## 2027-01-01

* **Update**: Version 0.3.0: API keys can be stored once per server, with `login` and
  `logout`: [config](/modules/config.md#stored-keys). A review led to following redirects
  on the same server only, and to hiding configuration files that are links.

## 2026-12-31

* **Update**: A real session with `virtual/fast` made 57 calls and changed nothing. The
  advisor now knows what the driver can do, and a driver that ignores advice is reminded to
  get to a result: [agent](/modules/agent.md#virtual-models).
* **Update**: Version 0.2.1: auto and don't-ask modes, plan approval, a guard for commands
  that run unasked, and an optional model for auto mode. See
  [policy](/modules/policy.md#session-modes), [tools](/modules/tools.md#unattended-commands),
  [agent](/modules/agent.md), [acp](/modules/acp.md), [config](/modules/config.md),
  [invariants](/invariants.md#session-modes) and
  [open questions](/operations/open-questions.md). A review found that allowlisted
  commands and those with network lost the protection, and that a refusal could delete a
  file the command had only moved. Fixed with tests, except the network case.
* **Update**: Version 0.2.0, after a review for safety, efficiency and the agent shapes.
  Consent and the sandbox's home directory in [policy](/modules/policy.md),
  [tools](/modules/tools.md) and [invariants](/invariants.md); compaction, prompt cache,
  parallel calls and the new scored search in [agent](/modules/agent.md);
  settings in [config](/modules/config.md). A second review found six smaller gaps,
  fixed with tests.
* **Update**: Updated the dependencies, with `reqwest` 0.13, `toml` 1 and `walkdir` 3. What
  the HTTP clients trust is in [llm](/modules/llm.md).
* **Update**: Rewrote [eight shapes](/shapes.md): it called every shape done, although two
  meant something else in the talk.
* **Update**: Replaced the local-driver profile with `config-hybrid.toml` in
  [state](/state.md), and recorded the measurements behind it in
  [live endpoint](/operations/live-endpoint.md#local-or-remote).

## 2026-12-30

* **Create**: Added MCP servers from the client ([mcp](/modules/mcp.md)), session modes
  ([policy](/modules/policy.md#session-modes)) and skills as slash commands
  ([agent](/modules/agent.md#skills)). Also documented in [acp](/modules/acp.md),
  [tools](/modules/tools.md), [config](/modules/config.md),
  [invariants](/invariants.md) and [open questions](/operations/open-questions.md).

* **Update**: Fixed the 20 findings of a full review, each with a regression test
  where one was possible. Main changes: cut-off answers, keys and credentials,
  what approval prompts show, compaction keeping the task, and resuming with the
  same model. See [invariants](/invariants.md), [agent](/modules/agent.md),
  [llm](/modules/llm.md), [tools](/modules/tools.md), [acp](/modules/acp.md) and
  [config](/modules/config.md).
* **Create**: Added `.github/workflows/release.yml`: tests and packaging on
  every push to `main` and PR, and a GitHub release with the verified tarball
  and its checksum on a `v*` tag. It reuses `scripts/package.sh` rather than
  duplicating its staging and verification. The release job recovers from a
  cancelled first run (`gh release create` is not atomic: it drafts, uploads,
  then publishes, so a re-run clobbers and publishes the orphaned draft) and
  sets `GH_REPO` because the job has no checkout. Documented in
  [packaging](/operations/packaging.md) and the README's development section.
* **Update**: Context and token usage are reported to the client; see
  [acp](/modules/acp.md#usage).
* **Update**: Answers sent as a list of parts lost their first words; fixed and
  noted in [llm](/modules/llm.md#endpoint-quirks). Found with a remote advisor.
* **Create**: Added virtual models (`agent/roles.rs`, `agent/decide.rs`,
  `agent/advise.rs`, `--check-decisions`). Documented in
  [agent](/modules/agent.md#virtual-models), [config](/modules/config.md),
  [tools](/modules/tools.md), [architecture](/architecture.md),
  [invariants](/invariants.md) and [state](/state.md).
* **Update**: An independent review of virtual models found only low-severity
  points. Fixed: a refusal not ending a row of failures, a tiny brief without its
  question, and repeated successful checks after edits counting as stuck.
* **Create**: Added `AGENTS.md` support (`agent/instructions.rs`) and agent
  skills (`agent/skills.rs`, the `skill` tool). Documented in
  [agent](/modules/agent.md#project-instructions), [tools](/modules/tools.md),
  [config](/modules/config.md), [policy](/modules/policy.md),
  [architecture](/architecture.md) and [invariants](/invariants.md).
* **Update**: Recorded the two open choices behind them in
  [open questions](/operations/open-questions.md).
* **Update**: An independent review of the change found no containment or approval
  escape. Fixed: subagents not inheriting nested instructions, a huge `AGENTS.md`
  being read whole, and empty blocks once the size limit was reached.
* **Update**: Committed the above as `fceb946`.
* **Update**: Migrated the bundle from OKF v0.1 to v0.3. Pages not edited since
  are marked `generated.by: process:okf-migrate`, as their author was not recorded.
* **Update**: Separated log entries that had run together on one line.

## 2026-12-29

* **Create**: Established the knowledge bundle for `acp-harness`: the project
  overview, architecture, the eight agent shapes, invariants, pitfalls, the six
  module references, and four operational runbooks.
* **Create**: Added the [review record](/operations/review-2026-12-29.md) for an
  independent review of the gap-closing pass — 18 findings, six high-severity or
  above, one critical.
* **Update**: Recorded that the gap-closing pass was uncommitted on `main`.
* **Update**: Strengthened the path-containment and compaction rules in
  [invariants](/invariants.md) after the review showed the original wording
  allowed the failures it was meant to prevent.
* **Update**: Fixed all 18 findings in `e823033` and `ea751cc`, each with a test
  that fails without the fix, and marked the record resolved.
* **Update**: Recorded the two environment traps that let real bugs survive a
  green suite — tests run on tmpfs, and this checkout is not under `$HOME` — in
  [pitfalls](/pitfalls.md) and [build and test](/operations/build-and-test.md).
* **Update**: Refreshed [state](/state.md), the module references, and
  [open questions](/operations/open-questions.md) to match the fixed code:
  110 tests passing, one pre-existing clippy warning, live ACP turn verified.
* **Create**: Added `tests/acp_integration.rs` — a hermetic integration suite
  that drives the real binary over ACP stdio against a scripted endpoint,
  covering approval, cancel, replay, and overflow recovery.
* **Update**: `research` now folds duplicate branch answers; noted in
  [shapes](/shapes.md) and [agent](/modules/agent.md).
* **Create**: Added `scripts/package.sh` and its runbook: a release build packaged
  as a versioned, sha256-stamped .tar.gz with an install script, verified by
  installing to a scratch prefix.
* **Update**: Recorded the machine-local installation: `~/.local/bin/acp-harness`,
  the Lemonade default profile, and a Mistral profile whose API key is a
  placeholder for the user to fill.
* **Update**: Registered the harness in Paseo as two providers and made it
  tolerate `session/set_model` and `session/set_mode`, which newer clients send
  at launch.
* **Create**: Added multi-backend model detection (`agent/models.rs`) in
  `ad8964b`: `/models` probed on `[llm]` and every `[[backends]]` entry at
  startup, merged into a `backend/model` catalog, advertised as a `model`
  select in `session/new`'s `config_options`, and switchable per session with
  `session/set_config_option`. Documented in
  [agent](/modules/agent.md#model-selection), [acp](/modules/acp.md), and
  [config](/modules/config.md#backends).
* **Update**: Refreshed [state](/state.md): 116 unit + 5 integration tests,
  `models=9` verified live through `paseo provider diagnostic`; the Paseo
  providers' static `additionalModels` placeholders were removed because the
  agent now advertises its own catalog.
