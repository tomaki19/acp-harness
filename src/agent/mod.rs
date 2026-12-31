//! The agent loop: model turn, tool execution, context upkeep.

pub mod advise;
pub mod context;
pub mod decide;
pub mod improve;
pub mod instructions;
pub mod models;
pub mod prompt;
pub mod roles;
pub mod session;
pub mod skills;

use std::sync::Arc;

use anyhow::Result;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, Limits, LlmConfig};
use crate::llm::{CANCELLED, ChatRequest, LlmClient, LlmEvent, Message, TokenLimit, ToolCall, Usage, UsageMeter};
use crate::policy::SessionMode;
use crate::tools::{Approver, ModeApprover, PROPOSE_PLAN, PlanAnswer, Tail, ToolOutcome, ToolRegistry};

use self::advise::{CONSULT, StuckDetector};
use self::context::{Compaction, ConversationState, maybe_compact};
use self::decide::{Question, Reviewer};
use self::instructions::ProjectInstructions;
use self::models::ModelCatalog;
use self::roles::{DecisionRoles, Roles};

/// How many tokens the summariser may use when the configuration does not say.
///
/// A fixed cap can be consumed entirely by reasoning on some models, leaving no
/// summary text and forcing the mechanical fallback, so this is deliberately
/// generous rather than minimal.
const SUMMARISER_MAX_TOKENS: u32 = 3000;

/// How often a decision model is asked whether the work still gets anywhere.
const CHECK_PROGRESS_EVERY: usize = 10;
const NO_PROGRESS: &str = "the work does not seem to get anywhere";

/// Coarse classification used by clients to render tool activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCategory {
    Read,
    Edit,
    Execute,
    Search,
    Fetch,
    Think,
    Other,
}

/// A tool call, as announced to the client before it runs.
#[derive(Debug, Clone)]
pub struct ToolCallView {
    pub id: String,
    pub name: String,
    pub title: String,
    pub category: ToolCategory,
    pub raw_input: Value,
}

/// Receives progress from the loop. Implemented by the ACP layer and by tests.
pub trait EventSink: Send + Sync {
    fn text(&self, delta: &str);
    fn reasoning(&self, delta: &str);
    fn tool_started(&self, call: &ToolCallView);
    fn tool_finished(&self, call: &ToolCallView, outcome: &ToolOutcome);
    /// Emitted when context was compacted, so the client can show it.
    fn compacted(&self, dropped: usize, summary_len: usize);
    /// The driver's context after a step: tokens in use, and the window.
    fn context_used(&self, used: u64, size: u64);
    /// Emitted when the agent replaced its notes.
    fn notes_updated(&self, notes: &str);
    /// The user approved a plan, and with it another mode.
    fn mode_changed(&self, _mode: SessionMode) {}
}

/// Discards everything. Used for subagents and tests.
pub struct NullSink;

impl EventSink for NullSink {
    fn text(&self, _delta: &str) {}
    fn reasoning(&self, _delta: &str) {}
    fn tool_started(&self, _call: &ToolCallView) {}
    fn tool_finished(&self, _call: &ToolCallView, _outcome: &ToolOutcome) {}
    fn compacted(&self, _dropped: usize, _summary_len: usize) {}
    fn context_used(&self, _used: u64, _size: u64) {}
    fn notes_updated(&self, _notes: &str) {}
}

/// A boxed drive future.
///
/// Named rather than inlined: `drive` recurses through the research fan-out
/// (drive -> fan_out -> run_branch -> drive), so the type has to be erased to
/// break the cycle, and spelling it out at the signature was unreadable.
pub type DriveFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<TurnResult>> + Send + 'a>,
>;

/// Why a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The model produced a final answer with no tool calls.
    EndTurn,
    /// The iteration budget ran out.
    MaxIterations,
    /// The model hit its output token limit mid-answer.
    MaxTokens,
    /// The connection to the model closed in the middle of an answer.
    Interrupted,
    /// The client cancelled.
    Cancelled,
    /// The endpoint refused.
    Refusal,
}

/// Result of one prompt turn.
#[derive(Debug, Clone)]
pub struct TurnResult {
    pub stop_reason: StopReason,
    /// Last assistant text of the turn.
    pub text: String,
    pub iterations: usize,
    /// Tokens of every model call of the turn, subagents included. Zero when
    /// no endpoint reported any.
    pub usage: Usage,
}

pub struct Agent {
    config: Arc<Config>,
    /// Models this build can drive, detected from the configured backends.
    /// Detection is async, so `new` ships the configured model only and
    /// [`Agent::with_detected_models`] fills the rest.
    catalog: ModelCatalog,
}

/// Everything needed to drive one turn against one backend. Self-contained so
/// a research branch can take a copy without borrowing the orchestrator.
#[derive(Clone)]
pub struct ModelBinding {
    pub client: LlmClient,
    /// The backend's request shape (base URL, key, field names, timeouts).
    pub llm: LlmConfig,
    /// The model id sent to the API.
    pub model: String,
}

impl ModelBinding {
    /// Binds a `backend/model` id. `None` when it cannot be used.
    pub fn resolve(config: &Config, id: &str) -> Option<Self> {
        let (llm, model) = config.split_model_id(id)?;
        match LlmClient::new(&llm) {
            Ok(client) => Some(Self { client, model: model.to_string(), llm }),
            Err(error) => {
                tracing::warn!(%error, model = id, "backend client unavailable");
                None
            }
        }
    }
}

impl Agent {
    pub fn new(config: Arc<Config>) -> Result<Self> {
        let catalog = ModelCatalog::configured_only(&config);
        Ok(Self { config, catalog })
    }

    /// Builds the agent with models detected from every configured backend.
    /// A backend that cannot be reached is skipped, never fatal.
    pub async fn with_detected_models(config: Arc<Config>) -> Self {
        let catalog = models::detect(&config).await;
        Self { config, catalog }
    }

    pub fn catalog(&self) -> &ModelCatalog {
        &self.catalog
    }

    /// The reasoning levels the endpoint of a selection advertises, via
    /// `[llm].reasoning_levels` or a backend's own list. Empty when the
    /// endpoint supports none, in which case no selector is offered.
    ///
    /// Config only: this runs on every `set_config_option`, so it must not
    /// build the endpoint clients that [`Agent::roles`] does.
    pub fn reasoning_levels(&self, selection: &str) -> Vec<String> {
        let selected =
            if selection.is_empty() { self.catalog.default_value_id.as_str() } else { selection };
        // A virtual model's levels are its driver's.
        let driver = match self.catalog.find(selected) {
            Some(entry) if entry.backend == models::VIRTUAL => {
                self.config.virtual_models.iter().find(|d| d.name == entry.model)
                    .and_then(|d| self.config.split_model_id(&d.driver))
                    .map(|(llm, _)| llm)
                    .unwrap_or_else(|| self.config.llm.clone())
            }
            _ => self.binding_llm(selected),
        };
        driver.reasoning_levels
    }

    /// The endpoint config a selection resolves to, without building a client.
    fn binding_llm(&self, selection: &str) -> LlmConfig {
        let backend = match self.catalog.find(selection) {
            Some(entry) => entry.backend.as_str(),
            None => match selection.split_once('/') {
                Some(("default", _)) => "default",
                _ => return self.config.llm.clone(),
            },
        };
        if backend == "default" {
            return self.config.llm.clone();
        }
        self.config
            .backends
            .iter()
            .find(|b| b.name == backend)
            .map(|b| b.resolve(&self.config.llm))
            .unwrap_or_else(|| self.config.llm.clone())
    }

    /// Resolves a session's selection (`backend/model`) to a concrete binding.
    ///
    /// Unknown or missing selections fall back to the configured default
    /// rather than failing the turn: a stale client view must not break an
    /// otherwise working session.
    pub fn binding(&self, selection: Option<&str>) -> ModelBinding {
        let selected = selection.unwrap_or(&self.catalog.default_value_id);
        let entry = self.catalog.find(selected);
        let (backend, model) = match entry {
            Some(entry) => (entry.backend.as_str(), entry.model.as_str()),
            // Not a known selection: treat it as `default/<the string>` only
            // when it carries no backend prefix; otherwise fall back fully.
            None => match selected.split_once('/') {
                Some(("default", model)) => ("default", model),
                _ => ("default", self.config.llm.model.as_str()),
            },
        };
        let llm = if backend == "default" {
            self.config.llm.clone()
        } else {
            self.config
                .backends
                .iter()
                .find(|b| b.name == backend)
                .map(|b| b.resolve(&self.config.llm))
                .unwrap_or_else(|| self.config.llm.clone())
        };
        match LlmClient::new(&llm) {
            Ok(client) => ModelBinding { client, llm, model: model.to_string() },
            Err(error) => {
                tracing::warn!(%error, backend, "backend client unavailable; using the default");
                let llm = self.config.llm.clone();
                let client = LlmClient::new(&llm).expect("default backend must be valid");
                ModelBinding { client, llm, model: self.config.llm.model.clone() }
            }
        }
    }

    /// Resolves a session's selection to one model per role. Anything but a
    /// virtual model does everything itself.
    pub fn roles(&self, selection: Option<&str>) -> Roles {
        let selected = selection.unwrap_or(&self.catalog.default_value_id);
        // Through the catalog, so only definitions that were found usable count.
        if let Some(entry) = self.catalog.find(selected)
            && entry.backend == models::VIRTUAL
            && let Some(definition) =
                self.config.virtual_models.iter().find(|definition| definition.name == entry.model)
        {
            if let Some(roles) = Roles::of_virtual(&self.config, definition) {
                return roles;
            }
            tracing::warn!(model = selected, "virtual model unavailable; using the default model");
            return Roles::single(self.binding(None), self.config.limits.context_budget);
        }
        Roles::single(self.binding(selection), self.config.limits.context_budget)
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Adds a user prompt and runs the loop until the model stops asking for
    /// tools, the budget is exhausted, or the caller cancels.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_turn(
        &self,
        state: &mut ConversationState,
        registry: &ToolRegistry,
        approver: Arc<dyn Approver>,
        prompt: &str,
        sink: &dyn EventSink,
        cancel: &CancellationToken,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Result<TurnResult> {
        state.push(Message::user(prompt));
        state.turns += 1;
        state.model = model.map(str::to_string);
        state.reasoning_effort = reasoning_effort.map(str::to_string);
        state.mode = Some(registry.mode().id().to_string());
        self.load_invoked_skill(state, registry, prompt, sink).await;
        let meter = UsageMeter::default();
        let mut roles = self.roles(model);
        roles.reasoning_effort = reasoning_effort.map(str::to_string);
        let roles = roles.metered(&meter);
        self.set_reviewer(state, registry, &meter, cancel);
        let mut result = self.drive(state, registry, approver, sink, cancel, &roles).await;
        if let Ok(turn) = &mut result {
            turn.usage = meter.total();
        }

        // Persist whatever happened, including a failed or cancelled turn: the
        // partial work is still the truth about this session.
        if let Some(store) = self.config.session_store() {
            let id = registry.session_id();
            if let Err(error) = store.save(id, registry.workspace().primary(), state).await {
                tracing::warn!(%error, session = %id, "could not persist session");
            }
        }
        result
    }

    /// Lets the model of `[auto]` judge the actions of this turn.
    fn set_reviewer(
        &self,
        state: &ConversationState,
        registry: &ToolRegistry,
        meter: &UsageMeter,
        cancel: &CancellationToken,
    ) {
        let Some(decisions) = self.config.auto.decisions() else { return };
        match DecisionRoles::resolve(&self.config, &decisions) {
            Some(roles) => {
                let reviewer = Reviewer::new(roles.metered(meter), state, cancel.clone());
                registry.set_reviewer(Arc::new(reviewer));
            }
            None => tracing::warn!(model = decisions.model, "unusable in [auto]; the user is asked"),
        }
    }

    /// Loads the skill of a prompt such as `/review src`, as if the model had
    /// asked for it. The user named it, so that is not left to the model, and
    /// needs no approval.
    async fn load_invoked_skill(
        &self,
        state: &mut ConversationState,
        registry: &ToolRegistry,
        prompt: &str,
        sink: &dyn EventSink,
    ) {
        let Some((name, arguments)) = registry.skills().invoked(prompt) else { return };
        let args = serde_json::json!({ "name": name });
        let call = crate::llm::ToolCall::made_here("skill", &args);
        let view = describe_call(&call);
        sink.tool_started(&view);
        let outcome = registry
            .skills()
            .load(&args)
            .await
            .clamp(registry.output_limit(), Tail::Light, None);
        sink.tool_finished(&view, &outcome);
        let body = if outcome.is_error {
            format!("[error] {}", outcome.output)
        } else {
            format!(
                "{}\n\n[harness: the user started this skill with /{name}. Follow it now. \
                 Arguments: {}]",
                outcome.output,
                if arguments.is_empty() { "none" } else { arguments }
            )
        };
        let id = call.id.clone();
        state.push(Message { role: "assistant".into(), tool_calls: Some(vec![call]), ..Default::default() });
        state.push(Message::tool_result(id, body));
    }

    /// The loop itself. Shared by top-level turns and subagents so both behave
    /// identically.
    fn drive<'a>(
        &'a self,
        state: &'a mut ConversationState,
        registry: &'a ToolRegistry,
        approver: Arc<dyn Approver>,
        sink: &'a dyn EventSink,
        cancel: &'a CancellationToken,
        roles: &'a Roles,
    ) -> DriveFuture<'a> {
        Box::pin(self.drive_inner(state, registry, approver, sink, cancel, roles))
    }

    async fn drive_inner(
        &self,
        state: &mut ConversationState,
        registry: &ToolRegistry,
        approver: Arc<dyn Approver>,
        sink: &dyn EventSink,
        cancel: &CancellationToken,
        roles: &Roles,
    ) -> Result<TurnResult> {
        let limits = &Limits { context_budget: roles.context_budget, ..self.config.limits.clone() };
        registry.set_window(limits.context_budget);
        let binding = &roles.driver;
        let mut iterations = 0usize;
        let mut last_text = String::new();
        let mut detector = StuckDetector::default();
        let mut advice_used = 0usize;
        let mut limit_shown = false;
        // Whether there was advice during the work, and no edit since. Advice on
        // a hard request, before the first step, does not count.
        let mut advice_ignored = false;
        let mut next_reminder = 0usize;
        // Loaded here rather than by the caller, so subagents and research
        // branches follow the same instructions as the top level.
        let mut instructions =
            ProjectInstructions::load(registry.workspace(), &self.config, &state.instruction_dirs);

        // A decision is only worth asking for while it can lead to advice.
        if let (Some(decisions), Some(advisor)) = (&roles.decisions, &roles.advisor)
            && advise::limit_reached(advisor, state, advice_used).is_none()
            && decide::needs_help(decisions, state, Question::Difficulty, sink, cancel).await
        {
            let reason = "the request looks hard";
            let abilities = advise::abilities(registry);
            advise::fetch(advisor, state, &mut advice_used, reason, &abilities, sink, cancel).await;
        }

        loop {
            if cancel.is_cancelled() {
                return Ok(TurnResult {
                    stop_reason: StopReason::Cancelled,
                    text: last_text,
                    iterations,
                    usage: Usage::default(),
                });
            }
            if iterations >= limits.max_iterations {
                sink.text(&format!(
                    "\n[stopping: reached the limit of {} steps for this turn. Say \"continue\" to go on, or raise limits.max_iterations]\n",
                    limits.max_iterations
                ));
                return Ok(TurnResult {
                    stop_reason: StopReason::MaxIterations,
                    text: last_text,
                    iterations,
                    usage: Usage::default(),
                });
            }
            iterations += 1;

            // Context upkeep happens before the call, so the request we build
            // is the one that was measured. The system prompt and tool schemas
            // are counted too: they are sent on every request and are not part
            // of the message list. Tracing is dropped first, so what is
            // measured is what will be sent.
            context::trim_reasoning(state, limits.keep_reasoning_messages);
            let tools = offered_tools(registry, roles);
            let overhead = system_message(state, registry, &instructions)
                .estimated_tokens()
                + serde_json::to_string(&tools).map(|json| json.len() / 4).unwrap_or(0);

            // The summariser is a chat completion like any other: it must use
            // its endpoint's token-limit field, or servers that reject
            // `max_tokens` would silently fall back to the mechanical digest.
            let summariser = context::SummariserSettings {
                max_tokens_field: roles.summariser.llm.max_tokens_field.as_str(),
                max_tokens: roles.summariser.llm.max_tokens.unwrap_or(SUMMARISER_MAX_TOKENS),
                temperature: roles.summariser.llm.temperature,
            };
            match maybe_compact(
                state,
                limits,
                &roles.summariser.client,
                &roles.summariser.model,
                overhead,
                summariser,
                cancel,
            )
            .await
            {
                Ok(Compaction::NotNeeded) | Ok(Compaction::Cancelled) => {}
                Ok(Compaction::Compacted { dropped, summary_len }) => {
                    tracing::info!(dropped, summary_len, "compacted context");
                    sink.compacted(dropped, summary_len);
                }
                Err(error) => {
                    // Compaction failure must not end the run.
                    tracing::warn!(%error, "compaction failed; continuing with full context");
                }
            }

            let request = self.build_request(
                binding,
                state,
                registry,
                &instructions,
                tools,
                roles,
            );

            // The client has already seen these deltas. A retry after this point
            // would replay them, so overflow recovery is only safe while nothing
            // was emitted.
            let mut emitted = false;
            let mut streamed = binding
                .client
                .stream(&request, cancel, &mut |event| {
                    emitted = true;
                    match event {
                        LlmEvent::Text(delta) => sink.text(&delta),
                        LlmEvent::Reasoning(delta) => sink.reasoning(&delta),
                    }
                })
                .await;

            // The estimate is a heuristic, so the endpoint is the authority on
            // whether the context fits. Recover once by compacting harder.
            let overflowed = match &streamed {
                Err(error) => context::is_context_overflow(error),
                Ok(_) => false,
            };
            if overflowed {
                let error = match streamed {
                    Err(error) => error,
                    Ok(_) => unreachable!("checked above"),
                };
                if emitted {
                    // Part of the answer is already on the client's screen;
                    // replaying the turn after compaction would duplicate it.
                    return Err(error.context(
                        "context overflow after output had started; not retrying, because the \
                         partial answer was already sent",
                    ));
                }
                tracing::warn!(%error, "context overflow reported by the endpoint; compacting and retrying");
                let harder = Limits {
                    compact_threshold: 0.0,
                    keep_recent_messages: limits.keep_recent_messages.min(4),
                    ..limits.clone()
                };
                match maybe_compact(
                    state,
                    &harder,
                    &roles.summariser.client,
                    &roles.summariser.model,
                    overhead,
                    summariser,
                    cancel,
                )
                .await
                {
                    Ok(Compaction::Compacted { dropped, summary_len }) => {
                        sink.compacted(dropped, summary_len);
                        let retry = self.build_request(
                            binding,
                            state,
                            registry,
                            &instructions,
                            offered_tools(registry, roles),
                            roles,
                        );
                        streamed = binding
                            .client
                            .stream(&retry, cancel, &mut |event| match event {
                                LlmEvent::Text(delta) => sink.text(&delta),
                                LlmEvent::Reasoning(delta) => sink.reasoning(&delta),
                            })
                            .await;
                    }
                    // Cancelled while compacting: the user is ending the turn,
                    // so report that rather than a context error.
                    Ok(Compaction::Cancelled) => {
                        return Ok(TurnResult {
                            stop_reason: StopReason::Cancelled,
                            text: last_text,
                            iterations,
                            usage: Usage::default(),
                        });
                    }
                    Ok(Compaction::NotNeeded) => {
                        return Err(error.context(
                            "context is full but nothing further can be compacted",
                        ));
                    }
                    Err(compact_error) => {
                        return Err(error.context(format!(
                            "context overflow, and re-compaction failed: {compact_error}"
                        )));
                    }
                }
                // `streamed` now holds the retry's result and falls through.
            }

            let turn = match streamed {
                Ok(turn) => turn,
                Err(error) if error.to_string() == CANCELLED => {
                    return Ok(TurnResult {
                        stop_reason: StopReason::Cancelled,
                        text: last_text,
                        iterations,
                        usage: Usage::default(),
                    });
                }
                Err(error) => return Err(error),
            };

            // The endpoint's own count, or the estimate that compaction uses.
            let used = turn.usage.map_or_else(
                || state.estimated_tokens(overhead) as u64,
                |usage| usage.total_tokens,
            );
            sink.context_used(used, limits.context_budget as u64);

            if !turn.content.trim().is_empty() {
                last_text = turn.content.clone();
            }
            // Endings that mean the answer is cut short, not complete.
            let cut_short = match turn.finish_reason.as_deref() {
                _ if turn.interrupted => {
                    Some((StopReason::Interrupted, "the connection to the model closed early"))
                }
                Some("length") => {
                    Some((StopReason::MaxTokens, "the model hit its output token limit"))
                }
                Some("content_filter") => {
                    Some((StopReason::Refusal, "the response was filtered by the provider"))
                }
                _ => None,
            };
            if let Some((stop_reason, why)) = cut_short {
                state.push(turn.into_cut_short_message(binding.llm.echo_reasoning));
                sink.text(&format!("\n[stopping: {why}]\n"));
                return Ok(TurnResult {
                    stop_reason,
                    text: last_text,
                    iterations,
                    usage: Usage::default(),
                });
            }

            let calls = turn.tool_calls.clone();
            let has_text = !turn.content.trim().is_empty();
            state.push(turn.into_message_with(binding.llm.echo_reasoning));

            if calls.is_empty() {
                if !has_text {
                    sink.text("[the model returned an empty response]\n");
                }
                return Ok(TurnResult {
                    stop_reason: StopReason::EndTurn,
                    text: last_text,
                    iterations,
                    usage: Usage::default(),
                });
            }

            let mut stuck = None;
            let mut index = 0;
            while index < calls.len() {
                if cancel.is_cancelled() {
                    // Every call the assistant message announced needs an
                    // answer, or the transcript is malformed and strict
                    // endpoints reject every later request in the session.
                    answer_unexecuted(state, &calls[index..], "cancelled before it ran");
                    return Ok(TurnResult {
                        stop_reason: StopReason::Cancelled,
                        text: last_text,
                        iterations,
                        usage: Usage::default(),
                    });
                }
                let group = &calls[index..index + side_by_side(&calls[index..])];
                index += group.len();
                if group.len() > 1 {
                    let done = self
                        .execute_together(
                            group,
                            &state.instruction_dirs,
                            registry,
                            &approver,
                            cancel,
                            sink,
                            roles,
                        )
                        .await;
                    for (call, (view, outcome)) in group.iter().zip(done) {
                        advice_ignored &= outcome.is_error || !advise::changes_files(call);
                        stuck = detector.record(call, &outcome).or(stuck);
                        add_result(state, call, &view, outcome, registry, &mut instructions).await;
                    }
                    continue;
                }
                let call = &group[0];
                let mut view = describe_call(call);
                // Without an advisor the name is unknown, like any other.
                let advisor = roles.advisor.as_ref().filter(|_| view.name == CONSULT);
                let outcome = if let Some(role) = advisor {
                    let question = view.raw_input.get("question").and_then(Value::as_str);
                    let question = question.unwrap_or_default().trim().to_string();
                    view.title = advise::title(role, &question);
                    sink.tool_started(&view);
                    if question.is_empty() {
                        ToolOutcome::err("missing required argument: question")
                    } else {
                        let abilities = advise::abilities(registry);
                        let used = &mut advice_used;
                        let outcome =
                            advise::consult(role, state, used, &question, &abilities, cancel).await;
                        if !outcome.is_error {
                            detector.reset();
                            stuck = None;
                        }
                        outcome
                    }
                } else {
                    sink.tool_started(&view);
                    let outcome = if view.name == "update_notes" {
                        update_notes(call, state, sink)
                    } else {
                        let dirs = &state.instruction_dirs;
                        self.execute_call(call, dirs, registry, approver.clone(), cancel, sink, roles)
                            .await
                    };
                    stuck = detector.record(call, &outcome).or(stuck);
                    advice_ignored &= outcome.is_error || !advise::changes_files(call);
                    outcome
                };
                sink.tool_finished(&view, &outcome);
                add_result(state, call, &view, outcome, registry, &mut instructions).await;
            }

            // Only after the whole batch, whose results must stay together, and
            // only if the driver gets another step to use the advice.
            if let Some(role) = &roles.advisor
                && iterations < limits.max_iterations
                && !cancel.is_cancelled()
            {
                let limit = advise::limit_reached(role, state, advice_used);
                if stuck.is_none()
                    && iterations.is_multiple_of(CHECK_PROGRESS_EVERY)
                    && let Some(decisions) = &roles.decisions
                    && decide::needs_help(decisions, state, Question::Stuck, sink, cancel).await
                {
                    stuck = Some(NO_PROGRESS);
                }
                let Some(reason) = stuck else { continue };
                detector.reset();
                // The same question again would get the same answer. New errors
                // are a new question.
                let ignored = advice_ignored && reason == NO_PROGRESS;
                let remind = (limit.is_some() || ignored) && iterations >= next_reminder;
                match limit {
                    None if ignored => {}
                    None => {
                        let abilities = advise::abilities(registry);
                        let used = &mut advice_used;
                        advice_ignored =
                            advise::fetch(role, state, used, reason, &abilities, sink, cancel).await;
                    }
                    Some(limit) if !limit_shown => {
                        limit_shown = true;
                        sink.text(&format!(
                            "\n[no advice from {}: {limit} is reached; continuing without]\n",
                            role.binding.model
                        ));
                    }
                    Some(_) => {}
                }
                if remind {
                    advise::remind(state, reason, sink);
                    next_reminder = iterations + CHECK_PROGRESS_EVERY;
                }
            }
        }
    }

    /// Runs calls that do not affect each other at the same time. The results
    /// come back in the order of the calls.
    #[allow(clippy::too_many_arguments)]
    async fn execute_together(
        &self,
        calls: &[ToolCall],
        instruction_dirs: &[std::path::PathBuf],
        registry: &ToolRegistry,
        approver: &Arc<dyn Approver>,
        cancel: &CancellationToken,
        sink: &dyn EventSink,
        roles: &Roles,
    ) -> Vec<(ToolCallView, ToolOutcome)> {
        // Subagents share the limit that keeps `research` from flooding an endpoint.
        let gate = tokio::sync::Semaphore::new(self.config.research.concurrency.max(1));
        let runs = calls.iter().map(|call| {
            let gate = &gate;
            async move {
                let _permit = match call.function.name.as_str() {
                    "task" => gate.acquire().await.ok(),
                    _ => None,
                };
                let view = describe_call(call);
                if cancel.is_cancelled() {
                    let outcome = ToolOutcome::err("cancelled before it ran");
                    return (view, outcome);
                }
                sink.tool_started(&view);
                let outcome = self
                    .execute_call(
                        call,
                        instruction_dirs,
                        registry,
                        approver.clone(),
                        cancel,
                        sink,
                        roles,
                    )
                    .await;
                sink.tool_finished(&view, &outcome);
                (view, outcome)
            }
        });
        futures_util::future::join_all(runs).await
    }

    /// Executes one tool call, including the tools the loop owns.
    #[allow(clippy::too_many_arguments)]
    async fn execute_call(
        &self,
        call: &ToolCall,
        instruction_dirs: &[std::path::PathBuf],
        registry: &ToolRegistry,
        approver: Arc<dyn Approver>,
        cancel: &CancellationToken,
        sink: &dyn EventSink,
        roles: &Roles,
    ) -> ToolOutcome {
        let args = match parse_arguments(call) {
            Ok(args) => args,
            Err(refusal) => return refusal,
        };

        match call.function.name.as_str() {
            "delegate" if registry.refused_by_mode("delegate").is_some() => {
                ToolOutcome::err("delegate is not available in plan mode, which only reads.")
            }
            "delegate" => {
                let approver = Arc::new(ModeApprover { user: approver, mode: registry.mode_cell() });
                self.delegate_to_peer(&args, registry, approver, cancel).await
            }
            PROPOSE_PLAN
                if registry.depth() == 0 && registry.refused_by_mode(PROPOSE_PLAN).is_none() =>
            {
                propose_plan(&args, &call.id, registry, approver, sink).await
            }
            "research" => {
                self.fan_out(&args, registry, approver.clone(), cancel, roles, instruction_dirs)
                    .await
            },
            "improve" if registry.depth() == 0 && registry.refused_by_mode("improve").is_none() => {
                improve::run(&args, &call.id, registry, approver, cancel, sink, roles).await
            }
            "task" => {
                let Some(prompt) = args.get("prompt").and_then(Value::as_str) else {
                    return ToolOutcome::err("missing required argument: prompt");
                };
                if registry.depth() >= self.config.limits.subagent_depth {
                    return ToolOutcome::err(format!(
                        "delegation depth limit reached ({})",
                        self.config.limits.subagent_depth
                    ));
                }
                match self
                    .spawn_subagent(
                        prompt,
                        registry,
                        approver,
                        cancel,
                        roles,
                        instruction_dirs,
                    )
                    .await
                {
                    // A subagent that ran out of budget or was cancelled did
                    // NOT finish. Reporting its partial text as a plain result
                    // is how a harness ends up with fabricated success, so the
                    // incomplete status is carried into the tool result.
                    Ok((text, stop)) if stop != StopReason::EndTurn => {
                        ToolOutcome::err(format!(
                            "[subagent did not finish: {stop:?}. Its partial output is below and \
                             must not be treated as a completed result.\n\n{text}]"
                        ))
                    }
                    Ok((text, _)) if text.trim().is_empty() => {
                        ToolOutcome::err("subagent finished without producing any text")
                    }
                    Ok((text, _)) => ToolOutcome::ok(text),
                    Err(error) => ToolOutcome::err(format!("subagent failed: {error:#}")),
                }
            }
            _ => registry.execute(&call.function.name, &args, &call.id, cancel).await,
        }
    }

    fn spawn_subagent<'a>(
        &'a self,
        prompt: &'a str,
        registry: &'a ToolRegistry,
        approver: Arc<dyn Approver>,
        cancel: &'a CancellationToken,
        roles: &'a Roles,
        instruction_dirs: &'a [std::path::PathBuf],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(String, StopReason)>> + Send + 'a>,
    > {
        Box::pin(async move {
            let sub_registry = registry.for_subagent()?;
            let brief = format!(
                "You are a subagent working on one self-contained subtask for a parent agent. \
                 You share its workspace and tools but not its context. Do the work, then reply \
                 with your findings only — the parent sees nothing else you produce.\n\n\
                 Subtask:\n{prompt}"
            );
            let roles = roles.for_subagent(self.config.limits.context_budget);
            let mut sub_state = ConversationState::new();
            // Rules the parent already found apply from the first step.
            sub_state.instruction_dirs = instruction_dirs.to_vec();
            sub_state.push(Message::user(brief));

            let result = self
                .drive(&mut sub_state, &sub_registry, approver, &NullSink, cancel, &roles)
                .await?;
            Ok((result.text, result.stop_reason))
        })
    }

    /// Builds the request sent to the model. The session's reasoning level is
    /// sent only when the endpoint advertises levels.
    fn build_request(
        &self,
        binding: &ModelBinding,
        state: &ConversationState,
        registry: &ToolRegistry,
        instructions: &ProjectInstructions,
        tools: Vec<crate::llm::ToolDefinition>,
        roles: &Roles,
    ) -> ChatRequest {
        // The advertised default is the first level, so a session that has not
        // picked one sends exactly what the selector shows.
        let reasoning_effort = roles
            .reasoning_effort
            .as_deref()
            .filter(|level| binding.llm.reasoning_levels.iter().any(|l| l == level))
            .or_else(|| binding.llm.reasoning_levels.first().map(String::as_str));
        ChatRequest {
            model: binding.model.clone(),
            messages: assemble(state, registry, instructions),
            tools,
            stream: true,
            reasoning_effort: reasoning_effort.map(str::to_string),
            temperature: binding.llm.temperature,
            token_limit: binding
                .llm
                .max_tokens
                .map(|tokens| TokenLimit::named(&binding.llm.max_tokens_field, tokens)),
        }
    }

    /// Hands a sub-task to a *different* agent over ACP (§ agent-to-agent).
    async fn delegate_to_peer(
        &self,
        args: &Value,
        registry: &ToolRegistry,
        approver: Arc<dyn Approver>,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        let Some(peer_name) = args.get("peer").and_then(Value::as_str) else {
            return ToolOutcome::err("missing required argument: peer");
        };
        let Some(prompt) = args.get("prompt").and_then(Value::as_str) else {
            return ToolOutcome::err("missing required argument: prompt");
        };
        let Some(peer) = self.config.delegate.peers.iter().find(|p| p.name == peer_name) else {
            let known: Vec<&str> =
                self.config.delegate.peers.iter().map(|p| p.name.as_str()).collect();
            return ToolOutcome::err(format!(
                "unknown peer {peer_name:?}; configured peers: {known:?}"
            ));
        };

        let outcome = crate::acp_client::delegate(
            &peer.command,
            &peer.args,
            // The session's project, not wherever the harness was started.
            registry.workspace().primary(),
            prompt,
            approver,
            std::time::Duration::from_secs(self.config.delegate.timeout_secs),
            cancel,
        )
        .await;

        match outcome {
            // A peer that stopped for any reason other than finishing is not a
            // completed result, and must not be presented as one.
            Ok(outcome) if outcome.stop_reason != "end_turn" => ToolOutcome::err(format!(
                "[peer {peer_name} did not finish (stop reason: {}); its partial output is below \
                 and must not be treated as complete]\n\n{}",
                outcome.stop_reason, outcome.text
            )),
            Ok(outcome) if outcome.text.trim().is_empty() => {
                ToolOutcome::err(format!("peer {peer_name} returned no text"))
            }
            Ok(outcome) => ToolOutcome::ok(format!("[from {peer_name}]\n{}", outcome.text)),
            Err(error) => ToolOutcome::err(format!("delegating to {peer_name} failed: {error:#}")),
        }
    }

    /// Runs many independent sub-investigations at once and collates them
    /// (§ brute-force automated research).
    ///
    /// Breadth is what makes this different from `task`: each question gets its
    /// own context and they run concurrently, so wall-clock cost is the slowest
    /// branch rather than the sum. The parent receives a compact digest, not the
    /// full transcripts.
    async fn fan_out(
        &self,
        args: &Value,
        registry: &ToolRegistry,
        approver: Arc<dyn Approver>,
        cancel: &CancellationToken,
        roles: &Roles,
        instruction_dirs: &[std::path::PathBuf],
    ) -> ToolOutcome {
        let Some(questions) = args.get("questions").and_then(Value::as_array) else {
            return ToolOutcome::err("missing required argument: questions (array of strings)");
        };
        let mut questions: Vec<String> = questions
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_owned)
            .collect();

        if questions.is_empty() {
            return ToolOutcome::err("questions was empty");
        }
        let limit = self.config.research.max_branches.max(1);
        let dropped = questions.len().saturating_sub(limit);
        questions.truncate(limit);

        let concurrency = self.config.research.concurrency.clamp(1, limit);
        let excerpt = self.config.research.branch_excerpt_chars;
        let branch_timeout = std::time::Duration::from_secs(
            self.config.research.branch_timeout_secs.clamp(30, 1800),
        );

        // One shared semaphore bounds how many branches run at once: fanning
        // out to N is not the same as running N subagents concurrently.
        let gate = Arc::new(tokio::sync::Semaphore::new(concurrency));
        let mut tasks = Vec::with_capacity(questions.len());

        for (position, question) in questions.into_iter().enumerate() {
            let gate = gate.clone();
            let approver = approver.clone();
            let brief = format!(
                "You are one branch of a parallel investigation. Answer only this question, \
                 concisely and with evidence from the workspace. Only the first {excerpt} \
                 characters of your answer are read, so begin with the conclusion. If you cannot answer it, say \
                 what you found and what blocked you.\n\nQuestion: {question}"
            );
            let sub_registry = match registry.for_subagent() {
                Ok(registry) => registry,
                Err(error) => {
                    return ToolOutcome::err(format!("cannot start branch: {error}"));
                }
            };
            let cancel = cancel.clone();
            // Each task takes an owned copy.
            let roles = roles.for_subagent(self.config.limits.context_budget);
            let instruction_dirs = instruction_dirs.to_vec();

            tasks.push(tokio::spawn(async move {
                let _permit = match gate.acquire_owned().await {
                    Ok(permit) => permit,
                    Err(_) => return (position, question, Err("investigation cancelled".into())),
                };
                let mut state = ConversationState::new();
                state.instruction_dirs = instruction_dirs;
                state.push(Message::user(brief));

                let outcome = tokio::time::timeout(
                    branch_timeout,
                    run_branch(&sub_registry, approver, &mut state, &cancel, roles),
                )
                .await;
                let result = match outcome {
                    Ok(Ok(answer)) => Ok(answer),
                    Ok(Err(error)) => Err(format!("{error:#}")),
                    Err(_) => Err(format!("timed out after {}s", branch_timeout.as_secs())),
                };
                (position, question, result)
            }));
        }

        let mut results = Vec::with_capacity(tasks.len());
        for task in tasks {
            match task.await {
                Ok(entry) => results.push(entry),
                Err(error) => results.push((usize::MAX, String::from("?"), Err(format!("{error}")))),
            }
        }
        results.sort_by_key(|(position, _, _)| *position);

        // Branches that answer the same thing are presented once. Without
        // this, two branches reaching one conclusion read as two findings, and
        // the model over-weights whatever was investigated twice.
        let mut seen: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut duplicates = 0usize;

        let mut report = String::new();
        let mut failures = 0usize;
        let mut incomplete = 0usize;
        for (index, (_, question, outcome)) in results.iter().enumerate() {
            report.push_str(&format!("\n### {}. {question}\n", index + 1));
            match outcome {
                Ok((text, stop)) => {
                    let text = text.trim();
                    if text.is_empty() {
                        failures += 1;
                        report.push_str("(no answer)\n");
                    } else if *stop != StopReason::EndTurn {
                        incomplete += 1;
                        report.push_str(&format!(
                            "(incomplete: {stop:?}; do not treat this as a finding)\n{}\n",
                            truncate_chars(text, excerpt)
                        ));
                    } else if let Some(&first) = seen.get(&normalise_answer(text)) {
                        duplicates += 1;
                        report.push_str(&format!("(duplicate of branch {}'s answer)\n", first + 1));
                    } else {
                        seen.insert(normalise_answer(text), index);
                        report.push_str(&truncate_chars(text, excerpt));
                        report.push('\n');
                    }
                }
                Err(error) => {
                    failures += 1;
                    report.push_str(&format!("(failed: {error})\n"));
                }
            }
        }

        let header = format!(
            "Investigated {} question(s) in parallel; {} failed.{}",
            results.len(),
            failures,
            if dropped > 0 {
                format!(" {dropped} question(s) were not attempted (branch limit).")
            } else {
                String::new()
            }
        );
        let header = if duplicates > 0 {
            format!("{header} {duplicates} answer(s) duplicated another branch and were folded.")
        } else {
            header
        };
        let header = if incomplete > 0 {
            format!("{header} {incomplete} did not finish; their partial output is marked.")
        } else {
            header
        };
        let combined = format!("{header}\n{report}");

        // Partial answers are still useful, but the caller must know they are
        // partial rather than treat a gap as a finding of "nothing there".
        if failures + incomplete == results.len() {
            return ToolOutcome::err(combined);
        }
        ToolOutcome::ok(combined)
    }

    pub fn limits(&self) -> &Limits {
        &self.config.limits
    }
}

/// The tools the driver sees: the registry's, and `consult` if it has an advisor.
fn offered_tools(registry: &ToolRegistry, roles: &Roles) -> Vec<crate::llm::ToolDefinition> {
    let mut tools = registry.definitions();
    tools.extend(roles.advisor.is_some().then(advise::consult_tool));
    tools
}

/// The system prompt as sent, and as measured for compaction.
fn system_message(
    state: &ConversationState,
    registry: &ToolRegistry,
    instructions: &ProjectInstructions,
) -> Message {
    Message::system(prompt::system_prompt(prompt::PromptParts {
        workspace_root: registry.workspace().primary(),
        instructions: &instructions.render(registry.workspace()),
        skills: &registry.skills().render(),
        mode: registry.mode(),
        notes: state.shown_notes.as_deref(),
        summary: state.summary.as_deref(),
    }))
}

/// Builds the message list: the system prompt, then history.
fn assemble(
    state: &ConversationState,
    registry: &ToolRegistry,
    instructions: &ProjectInstructions,
) -> Vec<Message> {
    let mut messages = Vec::with_capacity(state.messages.len() + 1);
    messages.push(system_message(state, registry, instructions));
    messages.extend(state.messages.iter().cloned());
    messages
}

/// Runs one research branch to a final answer.
///
/// Kept separate from [`Agent::spawn_subagent`] so branches can run concurrently
/// on their own state without borrowing the orchestrator.
async fn run_branch(
    registry: &ToolRegistry,
    approver: Arc<dyn Approver>,
    state: &mut ConversationState,
    cancel: &CancellationToken,
    roles: Roles,
) -> Result<(String, StopReason)> {
    let agent = Agent::new(Arc::new(registry.config().clone()))?;
    let result = agent.drive(state, registry, approver, &NullSink, cancel, &roles).await?;
    Ok((result.text, result.stop_reason))
}

/// How many calls at the start of `calls` can run at the same time: those that
/// only read, and subagents, which share nothing with each other. At least one.
fn side_by_side(calls: &[ToolCall]) -> usize {
    const INDEPENDENT: [&str; 6] =
        ["read_file", "list_dir", "search_files", "fetch_url", "skill", "task"];
    let together = calls.iter().take_while(|c| INDEPENDENT.contains(&c.function.name.as_str()));
    together.count().max(1)
}

fn parse_arguments(call: &ToolCall) -> Result<Value, ToolOutcome> {
    let raw = call.function.arguments.trim();
    if raw.is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    serde_json::from_str(raw).map_err(|error| {
        ToolOutcome::err(format!(
            "arguments were not valid JSON ({error}). Raw arguments: {}",
            call.function.arguments
        ))
    })
}

/// Has the user decide about the plan. The mode changes with the answer, and the
/// turn goes on with the tools of the new one.
async fn propose_plan(
    args: &Value,
    call_id: &str,
    registry: &ToolRegistry,
    approver: Arc<dyn Approver>,
    sink: &dyn EventSink,
) -> ToolOutcome {
    let plan = args.get("plan").and_then(Value::as_str).unwrap_or_default().trim();
    if plan.is_empty() {
        return ToolOutcome::err("missing required argument: plan");
    }
    // Not every client shows what a question is about.
    sink.text(&format!("{plan}\n"));
    match approver.approve_plan(plan, call_id).await {
        PlanAnswer::Start(mode) => {
            // Unless the user picked another one in the meantime.
            if registry.mode() == SessionMode::Plan {
                registry.mode_cell().set(mode);
                sink.mode_changed(mode);
            }
            ToolOutcome::ok("The user approved the plan. Plan mode is over: carry it out now.")
        }
        PlanAnswer::KeepPlanning => ToolOutcome {
            rejected: true,
            ..ToolOutcome::err(
                "The user did not approve the plan and stays in plan mode. End your turn with one \
                 short question about what to change.",
            )
        },
    }
}

fn update_notes(call: &ToolCall, state: &mut ConversationState, sink: &dyn EventSink) -> ToolOutcome {
    let args = match parse_arguments(call) {
        Ok(args) => args,
        Err(refusal) => return refusal,
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return ToolOutcome::err("missing required argument: content");
    };
    state.notes = Some(content.to_string());
    sink.notes_updated(content);
    ToolOutcome::ok(format!("notes replaced ({} bytes)", content.len()))
}

/// Puts a call's result into the history.
async fn add_result(
    state: &mut ConversationState,
    call: &ToolCall,
    view: &ToolCallView,
    mut outcome: ToolOutcome,
    registry: &ToolRegistry,
    instructions: &mut ProjectInstructions,
) {
    // The registry shortens what it runs. A subagent's answer, a digest, and an
    // advisor's reply are produced by the loop instead, and every later request
    // in the session pays for them again.
    if matches!(view.name.as_str(), "task" | "research" | "delegate" | "improve" | CONSULT) {
        outcome = registry.shorten(outcome, Tail::Unpaged).await;
    }
    let mut body = if outcome.is_error {
        format!("[error] {}", outcome.output)
    } else {
        outcome.output
    };
    if let Some(path) = instructions::touched_path(&view.name, &view.raw_input) {
        let found = instructions.discover(registry.workspace(), path);
        if !found.is_empty() {
            // A write may be the first contact with a directory, so the model
            // is told to check what it just did.
            body.push_str(
                "\n\n[harness: this directory has its own project instructions, now \
                 listed in your system prompt. Follow them from here on, and correct this \
                 step if it does not.]",
            );
            state.instruction_dirs.extend(found);
        }
    }
    state.push(Message::tool_result(call.id.clone(), body));
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Answers tool calls that will never run, so the message list stays valid.
///
/// An assistant message that announces calls must be followed by one result per
/// call. Returning from the middle of a batch leaves the rest unanswered, and a
/// strict endpoint then rejects every subsequent request in the session — the
/// failure surfaces much later than its cause.
fn answer_unexecuted(state: &mut ConversationState, calls: &[ToolCall], reason: &str) {
    for call in calls {
        state.push(Message::tool_result(
            call.id.clone(),
            format!("[not run] {} was {reason}", call.function.name),
        ));
    }
}

/// Two branch answers are the same finding when they differ only in case and
/// whitespace.
fn normalise_answer(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Human-readable summary of a tool call, used for the title shown in clients.
fn describe_call(call: &ToolCall) -> ToolCallView {
    let raw_input: Value = serde_json::from_str(&call.function.arguments)
        .unwrap_or_else(|_| Value::String(call.function.arguments.clone()));
    let name = call.function.name.clone();
    let category = match name.as_str() {
        "read_file" | "list_dir" | "skill" => ToolCategory::Read,
        "write_file" | "edit_file" | "remove_path" => ToolCategory::Edit,
        "run_command" => ToolCategory::Execute,
        "search_files" => ToolCategory::Search,
        "fetch_url" => ToolCategory::Fetch,
        "update_notes" | CONSULT | PROPOSE_PLAN => ToolCategory::Think,
        _ => ToolCategory::Other,
    };

    let target = raw_input
        .get("path")
        .or_else(|| raw_input.get("command"))
        .or_else(|| raw_input.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    let title = match name.as_str() {
        "read_file" => format!("Read {target}"),
        "write_file" => format!("Write {target}"),
        "edit_file" => format!("Edit {target}"),
        "list_dir" => format!("List {target}"),
        "remove_path" => format!("Delete {target}"),
        "search_files" => format!("Search {target}"),
        "run_command" => format!("Run {target}"),
        "fetch_url" => format!("Fetch {target}"),
        "update_notes" => "Update notes".to_string(),
        CONSULT => "Ask for advice".to_string(),
        "skill" => format!(
            "Load skill {}",
            raw_input.get("name").and_then(Value::as_str).unwrap_or_default()
        ),
        "task" => "Delegate subtask".to_string(),
        PROPOSE_PLAN => "Propose the plan".to_string(),
        "improve" => format!(
            "Improve: {}",
            raw_input.get("goal").and_then(Value::as_str).unwrap_or_default()
        ),
        other if other.starts_with(crate::mcp::PREFIX) => {
            other[crate::mcp::PREFIX.len()..].replacen("__", ": ", 1)
        }
        other => other.to_string(),
    };

    ToolCallView {
        id: call.id.clone(),
        name,
        title,
        category,
        raw_input,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::FunctionCall;

    #[test]
    fn describes_titles_and_categories() {
        let call = crate::llm::ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: FunctionCall {
                name: "run_command".into(),
                arguments: r#"{"command":"cargo test"}"#.into(),
            },
        };
        let view = describe_call(&call);
        assert_eq!(view.category, ToolCategory::Execute);
        assert_eq!(view.title, "Run cargo test");
        assert_eq!(view.id, "c1");
    }

    #[test]
    fn tolerates_invalid_argument_json() {
        let call = crate::llm::ToolCall {
            id: "c2".into(),
            kind: "function".into(),
            function: FunctionCall { name: "task".into(), arguments: "{nope".into() },
        };
        let view = describe_call(&call);
        assert_eq!(view.category, ToolCategory::Other);
        assert_eq!(view.title, "Delegate subtask");
    }

    #[test]
    fn only_neighbouring_independent_calls_run_together() {
        let calls = |names: &[&str]| -> Vec<ToolCall> {
            names.iter().map(|name| ToolCall::made_here(name, &serde_json::json!({}))).collect()
        };
        assert_eq!(side_by_side(&calls(&["task", "read_file", "task", "write_file", "task"])), 3);
        assert_eq!(side_by_side(&calls(&["write_file", "read_file"])), 1);
        assert_eq!(side_by_side(&calls(&["run_command"])), 1);
        assert_eq!(side_by_side(&calls(&["mcp__a__b", "mcp__a__c"])), 1);
    }

    #[test]
    fn identical_branch_answers_are_folded() {
        // Two branches that reached the same conclusion read as one finding,
        // whatever case or spacing differences their prose has.
        assert_eq!(
            normalise_answer("The build\n uses  GCC 12."),
            normalise_answer("the build uses gcc 12.")
        );
        assert_ne!(
            normalise_answer("branch one says this"),
            normalise_answer("branch two says that")
        );
    }
}
