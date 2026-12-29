//! The agent loop: model turn, tool execution, context upkeep.

pub mod context;
pub mod prompt;

use std::sync::Arc;

use anyhow::Result;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, Limits};
use crate::llm::{CANCELLED, ChatRequest, LlmClient, LlmEvent, Message, TokenLimit};
use crate::tools::{Approver, ToolOutcome, ToolRegistry};

use self::context::{Compaction, ConversationState, maybe_compact};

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
    /// Emitted when the agent replaced its notes.
    fn notes_updated(&self, notes: &str);
}

/// Discards everything. Used for subagents and tests.
pub struct NullSink;

impl EventSink for NullSink {
    fn text(&self, _delta: &str) {}
    fn reasoning(&self, _delta: &str) {}
    fn tool_started(&self, _call: &ToolCallView) {}
    fn tool_finished(&self, _call: &ToolCallView, _outcome: &ToolOutcome) {}
    fn compacted(&self, _dropped: usize, _summary_len: usize) {}
    fn notes_updated(&self, _notes: &str) {}
}

/// Why a turn ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The model produced a final answer with no tool calls.
    EndTurn,
    /// The iteration budget ran out.
    MaxIterations,
    /// The model hit its output token limit mid-answer.
    MaxTokens,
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
}

pub struct Agent {
    llm: LlmClient,
    config: Arc<Config>,
}

impl Agent {
    pub fn new(config: Arc<Config>) -> Result<Self> {
        let llm = LlmClient::new(&config.llm)?;
        Ok(Self { llm, config })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Adds a user prompt and runs the loop until the model stops asking for
    /// tools, the budget is exhausted, or the caller cancels.
    pub async fn run_turn(
        &self,
        state: &mut ConversationState,
        registry: &ToolRegistry,
        approver: Arc<dyn Approver>,
        prompt: &str,
        sink: &dyn EventSink,
        cancel: &CancellationToken,
    ) -> Result<TurnResult> {
        state.push(Message::user(prompt));
        state.turns += 1;
        self.drive(state, registry, approver, sink, cancel).await
    }

    /// The loop itself. Shared by top-level turns and subagents so both behave
    /// identically.
    async fn drive(
        &self,
        state: &mut ConversationState,
        registry: &ToolRegistry,
        approver: Arc<dyn Approver>,
        sink: &dyn EventSink,
        cancel: &CancellationToken,
    ) -> Result<TurnResult> {
        let limits = &self.config.limits;
        let mut iterations = 0usize;
        let mut last_text = String::new();

        loop {
            if cancel.is_cancelled() {
                return Ok(TurnResult {
                    stop_reason: StopReason::Cancelled,
                    text: last_text,
                    iterations,
                });
            }
            if iterations >= limits.max_iterations {
                sink.text(&format!(
                    "\n[stopping: reached the {} iteration budget for this turn]\n",
                    limits.max_iterations
                ));
                return Ok(TurnResult {
                    stop_reason: StopReason::MaxIterations,
                    text: last_text,
                    iterations,
                });
            }
            iterations += 1;

            // Context upkeep happens before the call, so the request we build
            // is the one that was measured.
            match maybe_compact(state, limits, &self.llm, &self.config.llm.model).await {
                Ok(Compaction::NotNeeded) => {}
                Ok(Compaction::Compacted { dropped, summary_len }) => {
                    tracing::info!(dropped, summary_len, "compacted context");
                    sink.compacted(dropped, summary_len);
                }
                Err(error) => {
                    // Compaction failure must not end the run.
                    tracing::warn!(%error, "compaction failed; continuing with full context");
                }
            }

            let request = ChatRequest {
                model: self.config.llm.model.clone(),
                messages: self.assemble(state, registry),
                tools: registry.definitions(),
                stream: true,
                temperature: self.config.llm.temperature,
                token_limit: self
                    .config
                    .llm
                    .max_tokens
                    .map(|tokens| TokenLimit::named(&self.config.llm.max_tokens_field, tokens)),
            };

            let streamed = self
                .llm
                .stream(&request, cancel, &mut |event| match event {
                    LlmEvent::Text(delta) => sink.text(&delta),
                    LlmEvent::Reasoning(delta) => sink.reasoning(&delta),
                })
                .await;

            let turn = match streamed {
                Ok(turn) => turn,
                Err(error) if error.to_string() == CANCELLED => {
                    return Ok(TurnResult {
                        stop_reason: StopReason::Cancelled,
                        text: last_text,
                        iterations,
                    });
                }
                Err(error) => return Err(error),
            };

            if !turn.content.trim().is_empty() {
                last_text = turn.content.clone();
            }
            // Terminators that mean the answer is cut short, not complete.
            match turn.finish_reason.as_deref() {
                Some("length") => {
                    state.push(turn.into_message_with(self.config.llm.echo_reasoning));
                    sink.text("\n[stopping: the model hit its output token limit]\n");
                    return Ok(TurnResult {
                        stop_reason: StopReason::MaxTokens,
                        text: last_text,
                        iterations,
                    });
                }
                Some("content_filter") => {
                    state.push(turn.into_message_with(self.config.llm.echo_reasoning));
                    sink.text("\n[stopping: the response was filtered by the provider]\n");
                    return Ok(TurnResult {
                        stop_reason: StopReason::Refusal,
                        text: last_text,
                        iterations,
                    });
                }
                _ => {}
            }

            let calls = turn.tool_calls.clone();
            let has_text = !turn.content.trim().is_empty();
            state.push(turn.into_message_with(self.config.llm.echo_reasoning));

            if calls.is_empty() {
                if !has_text {
                    sink.text("[the model returned an empty response]\n");
                }
                return Ok(TurnResult {
                    stop_reason: StopReason::EndTurn,
                    text: last_text,
                    iterations,
                });
            }

            for call in calls {
                if cancel.is_cancelled() {
                    return Ok(TurnResult {
                        stop_reason: StopReason::Cancelled,
                        text: last_text,
                        iterations,
                    });
                }
                let view = describe_call(&call);
                sink.tool_started(&view);

                let outcome = self
                    .execute_call(&call, state, registry, approver.clone(), cancel, sink)
                    .await;
                sink.tool_finished(&view, &outcome);

                let body = if outcome.is_error {
                    format!("[error] {}", outcome.output)
                } else {
                    outcome.output
                };
                state.push(Message::tool_result(call.id, body));
            }
        }
    }

    /// Executes one tool call, including the two tools the loop owns.
    async fn execute_call(
        &self,
        call: &crate::llm::ToolCall,
        state: &mut ConversationState,
        registry: &ToolRegistry,
        approver: Arc<dyn Approver>,
        cancel: &CancellationToken,
        sink: &dyn EventSink,
    ) -> ToolOutcome {
        let raw_args = call.function.arguments.trim();
        let args: Value = if raw_args.is_empty() {
            Value::Object(Default::default())
        } else {
            match serde_json::from_str(raw_args) {
                Ok(value) => value,
                Err(error) => {
                    return ToolOutcome::err(format!(
                        "arguments were not valid JSON ({error}). Raw arguments: {}",
                        call.function.arguments
                    ));
                }
            }
        };

        match call.function.name.as_str() {
            "update_notes" => {
                let Some(content) = args.get("content").and_then(Value::as_str) else {
                    return ToolOutcome::err("missing required argument: content");
                };
                state.notes = Some(content.to_string());
                sink.notes_updated(content);
                ToolOutcome::ok(format!("notes replaced ({} bytes)", content.len()))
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
                match self.spawn_subagent(prompt, registry, approver, cancel).await {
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
                    Err(error) => ToolOutcome::err(format!("subagent failed: {error}")),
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
            let mut sub_state = ConversationState::new();
            sub_state.push(Message::user(brief));

            let result = self
                .drive(&mut sub_state, &sub_registry, approver, &NullSink, cancel)
                .await?;
            Ok((result.text, result.stop_reason))
        })
    }

    /// Builds the message list: system prompt (with notes and summary) then
    /// history.
    fn assemble(&self, state: &ConversationState, registry: &ToolRegistry) -> Vec<Message> {
        let system = prompt::system_prompt(
            registry.workspace().primary(),
            state.notes.as_deref(),
            state.summary.as_deref(),
        );
        let mut messages = Vec::with_capacity(state.messages.len() + 1);
        messages.push(Message::system(system));
        messages.extend(state.messages.iter().cloned());
        messages
    }

    pub fn limits(&self) -> &Limits {
        &self.config.limits
    }
}

/// Human-readable summary of a tool call, used for the title shown in clients.
fn describe_call(call: &crate::llm::ToolCall) -> ToolCallView {
    let raw_input: Value = serde_json::from_str(&call.function.arguments)
        .unwrap_or_else(|_| Value::String(call.function.arguments.clone()));
    let name = call.function.name.clone();
    let category = match name.as_str() {
        "read_file" | "list_dir" => ToolCategory::Read,
        "write_file" | "edit_file" | "remove_path" => ToolCategory::Edit,
        "run_command" => ToolCategory::Execute,
        "search_files" => ToolCategory::Search,
        "fetch_url" => ToolCategory::Fetch,
        "update_notes" => ToolCategory::Think,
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
        "task" => "Delegate subtask".to_string(),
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
}
