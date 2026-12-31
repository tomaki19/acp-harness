//! Conversation state and context management.
//!
//! Two mechanisms keep a long run alive inside a fixed context window:
//!
//! * **externalised context** — the agent's notes live outside the message
//!   list and are re-injected into the system prompt, so compaction never
//!   loses them;
//! * **compaction** — once estimated usage crosses the threshold, older
//!   messages are summarised into a single summary block and dropped.

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use crate::config::Limits;
use crate::llm::{ChatRequest, LlmClient, LlmError, Message};

/// Everything a session accumulates.
#[derive(Debug, Default)]
pub struct ConversationState {
    pub messages: Vec<Message>,
    /// Dense notes the agent maintains for itself. Survives compaction.
    pub notes: Option<String>,
    /// The notes as the system prompt shows them. Brought up to date only when
    /// messages are dropped: until then the call that wrote the newer notes is
    /// in the history, and a changed prompt would lose the endpoint's cache of
    /// everything after it.
    pub shown_notes: Option<String>,
    /// Rolling summary of messages that were compacted away.
    pub summary: Option<String>,
    /// Subdirectories whose project instructions are in force, so they still
    /// apply on later turns and after compaction.
    pub instruction_dirs: Vec<std::path::PathBuf>,
    /// Calls made to the advisor of a virtual model, for its session limit.
    pub advice_calls: usize,
    /// Decisions in a row that gave no usable answer. Not stored on disk: a
    /// restart is a good moment to try again.
    pub decision_failures: usize,
    /// Number of prompt turns served, for diagnostics.
    pub turns: usize,
    /// The model selection and reasoning level of the last turn, so that a
    /// resumed session continues with them.
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    /// The session mode of the last turn, by its id.
    pub mode: Option<String>,
}

impl ConversationState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rough token usage of everything sent on every request.
    ///
    /// `fixed_overhead` is the system prompt plus the tool schemas. Notes and
    /// the summary are *in* the system prompt, so they are part of that figure
    /// and must not be added again here — counting them twice made compaction
    /// fire early and summarise more than it needed to.
    pub fn estimated_tokens(&self, fixed_overhead: usize) -> usize {
        fixed_overhead
            + self.messages.iter().map(Message::estimated_tokens).sum::<usize>()
    }

    pub fn push(&mut self, message: Message) {
        self.messages.push(message);
    }

    /// Drops everything. Used when a client starts a fresh session.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Drops reasoning traces that the model no longer works from.
///
/// A trace earns its tokens while the agent is still acting on it — the message
/// the model continues from after a tool result. Every earlier one is re-sent on
/// every request and can cost as much as the answers it led to, and thinking
/// models emit long ones. `keep` counts assistant messages, not turns: `0`
/// leaves no trace in history at all, which is what an endpoint that rejects
/// `reasoning_content` needs.
///
/// `[llm].echo_reasoning` decides whether traces are stored in the first place;
/// this only decides how long they survive.
pub fn trim_reasoning(state: &mut ConversationState, keep: usize) {
    let mut kept = 0usize;
    for message in state.messages.iter_mut().rev() {
        if message.reasoning_content.is_none() {
            continue;
        }
        kept += 1;
        if kept > keep {
            message.reasoning_content = None;
        }
    }
}

/// Outcome of a compaction attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compaction {
    /// Nothing to do.
    NotNeeded,
    /// The turn was cancelled while compacting. Distinct from `NotNeeded`
    /// because the caller must end the turn quietly rather than treat a full
    /// context as an error.
    Cancelled,
    /// Messages were folded into the summary.
    Compacted { dropped: usize, summary_len: usize },
}

/// What the summariser request must look like for this endpoint.
///
/// The summariser is a normal chat completion, so it inherits the endpoint's
/// quirks: some servers reject `max_tokens` in favour of
/// `max_completion_tokens`, and some reject any temperature but their default.
#[derive(Debug, Clone, Copy)]
pub struct SummariserSettings<'a> {
    pub max_tokens_field: &'a str,
    pub max_tokens: u32,
    pub temperature: Option<f32>,
}

/// Compacts `state` when it exceeds the configured threshold.
pub async fn maybe_compact(
    state: &mut ConversationState,
    limits: &Limits,
    llm: &LlmClient,
    model: &str,
    fixed_overhead: usize,
    summariser: SummariserSettings<'_>,
    cancel: &CancellationToken,
) -> Result<Compaction> {
    let used = state.estimated_tokens(fixed_overhead);
    let trigger = (limits.context_budget as f32 * limits.compact_threshold) as usize;
    if used <= trigger {
        return Ok(Compaction::NotNeeded);
    }

    // The kept messages get half of the room, so that the next few steps fit
    // before it is needed again. Without a trigger the endpoint refused the
    // request, and half of what it was is the best guess.
    let room = if trigger > 0 { trigger } else { used };
    let keep = limits.keep_recent_messages.max(2);
    let split =
        safe_split_index(&state.messages, keep, room.saturating_sub(fixed_overhead) / 2);
    if split == 0 {
        return Ok(Compaction::NotNeeded);
    }
    // Some chat templates reject a conversation that does not open with a user
    // turn, and in a long run the only one is the request at the very start. It
    // is kept verbatim in front of the tail: it is the task, after all.
    let mut kept_request = None;
    let opening = if state.messages[split].role == "user" {
        None
    } else {
        kept_request = state.messages[..split].iter().rposition(|m| m.role == "user");
        Some(match kept_request {
            Some(index) => state.messages[index].clone(),
            None => Message::user("Continue the work described in your handover note."),
        })
    };
    let dropped_count = split - usize::from(kept_request.is_some());
    if dropped_count == 0 {
        return Ok(Compaction::NotNeeded);
    }

    let dropped: Vec<Message> = state.messages.drain(..split).collect();

    let summary = match summarise(llm, model, &dropped, state.summary.as_deref(), summariser, cancel)
        .await
    {
        Ok(summary) => summary,
        Err(error) if error.to_string() == crate::llm::CANCELLED => {
            // The user cancelled. Put the messages back: this is not a failure
            // to fall back from, it is a turn that is ending.
            let restored = state.summary.clone();
            let mut messages = dropped;
            messages.extend(std::mem::take(&mut state.messages));
            state.messages = messages;
            state.summary = restored;
            return Ok(Compaction::Cancelled);
        }
        Err(error) => {
            // Never lose the run because the summariser failed: fall back to a
            // mechanical digest and keep going.
            tracing::warn!(%error, "summarisation failed; using mechanical digest");
            mechanical_digest(&dropped, state.summary.as_deref())
        }
    };

    if let Some(opening) = opening {
        state.messages.insert(0, opening);
    }
    state.summary = Some(summary.clone());
    state.shown_notes = state.notes.clone();
    Ok(Compaction::Compacted { dropped: dropped_count, summary_len: summary.len() })
}

/// Whether an error means the request exceeded the model's context window.
///
/// Servers word this differently; the check is deliberately broad because the
/// response to it (compact harder, retry once) is safe and cheap.
pub fn is_context_overflow(error: &anyhow::Error) -> bool {
    // The status settles it. Looking for "429" in the text would also match a
    // token count such as 142937.
    if error.downcast_ref::<LlmError>().and_then(|e| e.status) == Some(429) {
        return false;
    }
    let text = format!("{error:#}").to_ascii_lowercase();

    // A rate limit is not an overflow, but its wording overlaps ("too many
    // tokens"). Retrying it with a lossy compaction would throw context away to
    // fix nothing, so exclude it first.
    let rate_limited = text.contains("rate limit")
        || text.contains("rate_limit")
        || text.contains("quota");
    if rate_limited {
        return false;
    }

    [
        "context length",
        "context_length_exceeded",
        "exceed_context_size",
        // llama.cpp / llama-server wording, which local endpoints surface
        // verbatim rather than translating.
        "context size",
        "n_ctx",
        "maximum context",
        "context window",
        "too many tokens",
        "reduce the length",
        "prompt is too long",
        "input is too long",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// Index at which the tail may be kept without orphaning a tool result.
///
/// A `tool` message is only meaningful next to the assistant message that
/// requested it, so the boundary never lands inside a tool exchange.
///
/// At most `keep` messages stay, and fewer if they take more than `max_tokens`:
/// ten messages can be ten large files. The last exchange always stays.
fn safe_split_index(messages: &[Message], keep: usize, max_tokens: usize) -> usize {
    // Walk back off any tool results: a `tool` message is only meaningful next
    // to the assistant message that requested it, so the kept tail must not
    // open on one.
    //
    // Walking back past *whole* tool exchanges is deliberately not done here.
    // An assistant message that issued calls already keeps its results, because
    // those results come after it, so stepping over them is unnecessary — and on
    // a tool-heavy run every boundary is a tool exchange, which walks the index
    // all the way to 0 and makes compaction impossible.
    let mut index = messages.len().saturating_sub(keep);
    while index > 0 && messages[index].role == "tool" {
        index -= 1;
    }
    let mut tokens: usize = messages[index..].iter().map(Message::estimated_tokens).sum();
    while tokens > max_tokens {
        let next = (index + 1..messages.len()).find(|&next| messages[next].role != "tool");
        let Some(next) = next else { break };
        tokens -= messages[index..next].iter().map(Message::estimated_tokens).sum::<usize>();
        index = next;
    }
    index
}

async fn summarise(
    llm: &LlmClient,
    model: &str,
    dropped: &[Message],
    previous: Option<&str>,
    settings: SummariserSettings<'_>,
    cancel: &CancellationToken,
) -> Result<String> {
    let mut transcript = String::new();
    for message in dropped {
        transcript.push_str(&render_for_summary(message));
        transcript.push('\n');
    }

    let mut instruction = String::from(
        "You are compacting the transcript of an autonomous coding agent so it can keep working \
         without the original messages.\n\nProduce a dense handover note with these sections:\n\
         ## Goal\n## Decisions and findings\n## Files and symbols touched\n## Commands and results \
         that matter\n## Open questions and next steps\n\nKeep concrete identifiers, paths, and \
         error text verbatim. Omit pleasantries and anything the agent can re-derive. Write for \
         the agent itself, in the second person.",
    );
    if let Some(previous) = previous {
        instruction.push_str(&format!(
            "\n\nAn earlier summary already exists; merge it into your note:\n<previous_summary>\n{previous}\n</previous_summary>"
        ));
    }

    let request = ChatRequest {
        model: model.to_string(),
        messages: vec![
            Message::system(instruction),
            Message::user(format!("<transcript>\n{transcript}\n</transcript>")),
        ],
        tools: Vec::new(),
        stream: false,
        reasoning_effort: None,
        // The summariser talks to the same endpoint as the agent, so it must
        // respect the same request shape. Hardcoding `max_tokens` here meant
        // every endpoint that requires `max_completion_tokens` silently fell
        // back to the mechanical digest, and so did a temperature of 0 with
        // models that accept only their default.
        temperature: settings.temperature,
        token_limit: Some(crate::llm::TokenLimit::named(
            settings.max_tokens_field,
            settings.max_tokens,
        )),
    };
    // A fixed cap can be consumed entirely by reasoning on some models, which
    // would leave no summary text and force the mechanical fallback. Give the
    // summariser room, and require text rather than accepting an empty turn.
    let turn = llm.complete_cancellable(&request, cancel).await?;
    let text = turn.content.trim().to_string();
    if text.is_empty() {
        anyhow::bail!("summariser returned no text");
    }
    Ok(text)
}

fn render_for_summary(message: &Message) -> String {
    let mut out = format!("{}:", message.role);
    if let Some(content) = &message.content
        && !content.trim().is_empty()
    {
        // Both ends: the reason of a failure is in the last lines.
        out.push_str(&format!("\n{}", super::advise::clip(content, 4000)));
    }
    if let Some(calls) = &message.tool_calls {
        for call in calls {
            out.push_str(&format!(
                "\n[called {} {}]",
                call.function.name,
                truncate(&call.function.arguments, 500)
            ));
        }
    }
    if let Some(id) = &message.tool_call_id {
        out.push_str(&format!("\n[result for {id}]"));
    }
    out
}

fn mechanical_digest(dropped: &[Message], previous: Option<&str>) -> String {
    let mut out = String::from("## Goal\n(see earlier summary)\n\n## Digest\n");
    if let Some(previous) = previous {
        out.push_str(previous);
        out.push_str("\n\n");
    }
    for message in dropped {
        match message.role.as_str() {
            "assistant" => {
                if let Some(content) = &message.content
                    && !content.trim().is_empty()
                {
                    out.push_str(&format!("- said: {}\n", truncate(content, 300)));
                }
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        out.push_str(&format!(
                            "- ran {} {}\n",
                            call.function.name,
                            truncate(&call.function.arguments, 200)
                        ));
                    }
                }
            }
            "user" => {
                if let Some(content) = &message.content {
                    out.push_str(&format!("- asked: {}\n", truncate(content, 300)));
                }
            }
            _ => {}
        }
    }
    out
}

fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{FunctionCall, ToolCall};

    fn assistant_with_calls(id: &str) -> Message {
        Message {
            role: "assistant".into(),
            content: Some(String::new()),
            tool_calls: Some(vec![ToolCall {
                id: id.into(),
                kind: "function".into(),
                function: FunctionCall { name: "read_file".into(), arguments: "{}".into() },
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn split_never_orphans_a_tool_result() {
        // user, assistant(tool_calls), tool, assistant
        let messages = vec![
            Message::user("question"),
            assistant_with_calls("c1"),
            Message::tool_result("c1", "output"),
            Message::assistant("answer"),
        ];
        // keep=2 would land on the tool result; it must move back.
        let index = safe_split_index(&messages, 2, usize::MAX);
        assert!(index <= 1, "index {index}");
        assert_ne!(messages[index].role, "tool");
    }

    #[test]
    fn split_of_short_history_is_zero() {
        let messages = vec![Message::user("a")];
        assert_eq!(safe_split_index(&messages, 10, usize::MAX), 0);
    }

    #[test]
    fn the_kept_tail_is_limited_by_size_too() {
        let mut messages = vec![Message::user("go")];
        for i in 0..5 {
            messages.push(assistant_with_calls(&format!("c{i}")));
            messages.push(Message::tool_result(format!("c{i}"), "x".repeat(4000)));
        }
        assert_eq!(safe_split_index(&messages, 10, usize::MAX), 1);
        // Two results of about 1000 tokens fit, three do not.
        assert_eq!(safe_split_index(&messages, 10, 2500), 7);
        // Also when there are fewer messages than would be kept.
        assert_eq!(safe_split_index(&messages, 50, 2500), 7);
        // The last exchange stays whole, however large.
        assert_eq!(safe_split_index(&messages, 10, 0), 9);
    }

    #[test]
    fn the_summariser_sees_the_end_of_a_long_result() {
        let log = format!("$ make{}error: missing symbol", " ok".repeat(4000));
        let shown = render_for_summary(&Message::tool_result("c", log));
        assert!(shown.contains("$ make") && shown.contains("error: missing symbol"));
        assert!(shown.len() < 4200);
    }

    #[tokio::test]
    async fn the_prompt_shows_new_notes_only_after_compaction() {
        let mut state = ConversationState::new();
        state.shown_notes = Some("old".into());
        state.notes = Some("new".into());
        state.push(Message::user("go"));
        for i in 0..20 {
            state.push(assistant_with_calls(&format!("c{i}")));
            state.push(Message::tool_result(format!("c{i}"), "output"));
        }
        assert_eq!(state.shown_notes.as_deref(), Some("old"));
        assert!(matches!(compact_all(&mut state).await, Compaction::Compacted { .. }));
        assert_eq!(state.shown_notes.as_deref(), Some("new"));
    }

    #[test]
    fn split_keeps_plain_tail() {
        let messages = vec![
            Message::user("a"),
            Message::assistant("b"),
            Message::user("c"),
            Message::assistant("d"),
        ];
        assert_eq!(safe_split_index(&messages, 2, usize::MAX), 2);
    }

    #[test]
    fn a_tool_only_run_can_still_be_compacted() {
        // One user turn then 40 tool exchanges: the shape a long-horizon run
        // actually has. The split must be non-zero or compaction never fires.
        let mut messages = vec![Message::user("do the thing")];
        for i in 0..40 {
            messages.push(assistant_with_calls(&format!("c{i}")));
            messages.push(Message::tool_result(format!("c{i}"), "output"));
        }
        for keep in [4usize, 10] {
            let index = safe_split_index(&messages, keep, usize::MAX);
            assert!(
                index > 0,
                "keep={keep}: split 0 on {} messages makes compaction impossible",
                messages.len()
            );
            assert_ne!(messages[index].role, "tool", "keep={keep}: landing on a tool result");
        }
    }

    #[test]
    fn a_split_never_strands_a_tool_result() {
        // Every boundary that would land on a `tool` message must step back.
        let mut messages = vec![Message::user("start")];
        for i in 0..6 {
            messages.push(assistant_with_calls(&format!("c{i}")));
            messages.push(Message::tool_result(format!("c{i}"), "output"));
        }
        for keep in 2..messages.len() {
            let index = safe_split_index(&messages, keep, usize::MAX);
            assert_ne!(messages[index].role, "tool", "keep={keep}");
        }
    }

    #[test]
    fn mechanical_digest_includes_tool_activity() {
        let digest = mechanical_digest(
            &[Message::user("do it"), assistant_with_calls("c9")],
            Some("earlier"),
        );
        assert!(digest.contains("do it"));
        assert!(digest.contains("read_file"));
        assert!(digest.contains("earlier"));
    }

    #[test]
    fn overflow_detection_covers_llamacpp_and_excludes_rate_limits() {
        let overflow = |text: &str| is_context_overflow(&anyhow::anyhow!("{text}"));

        // Server wordings that mean the prompt did not fit.
        assert!(overflow("the prompt exceeds the available context size"));
        assert!(overflow("exceed_context_size"));
        assert!(overflow("This model's maximum context length is 8192 tokens"));
        assert!(overflow("context_length_exceeded"));
        assert!(overflow("the input is too long for this model"));

        // "429" inside a token count is not a rate limit.
        assert!(overflow("maximum context length is 131072 tokens, got 142937 tokens"));

        // A rate limit mentions tokens too, and must not trigger a lossy
        // compaction that would discard context to fix nothing.
        assert!(!overflow("429 Too Many Requests: rate limit reached"));
        assert!(!overflow("you have exceeded your quota of tokens"));
        assert!(!overflow("connection reset by peer"));
    }

    #[test]
    fn the_estimate_does_not_count_notes_and_summary_twice() {
        // Notes and the summary are rendered into the system prompt, which the
        // caller passes as `fixed_overhead`. Counting them again here made
        // compaction fire far too early.
        let mut state = ConversationState::new();
        state.push(Message::user("hello"));
        let without = state.estimated_tokens(1000);

        state.notes = Some("x".repeat(4000));
        state.summary = Some("y".repeat(4000));
        let with = state.estimated_tokens(1000);

        assert_eq!(without, with, "notes and summary must be counted once, in the overhead");
    }

    #[test]
    fn only_the_newest_reasoning_traces_are_kept() {
        let traced = |text: &str, trace: &str| Message {
            reasoning_content: Some(trace.to_string()),
            ..Message::assistant(text)
        };
        let build = || {
            let mut state = ConversationState::new();
            state.push(Message::user("go"));
            state.push(traced("first", "t1"));
            state.push(Message::tool_result("c1", "out"));
            state.push(traced("second", "t2"));
            state.push(Message::tool_result("c2", "out"));
            state.push(traced("third", "t3"));
            state
        };
        let traces = |state: &ConversationState| {
            state
                .messages
                .iter()
                .filter_map(|message| message.reasoning_content.clone())
                .collect::<Vec<_>>()
        };

        // The default keeps the trace of the message the model continues from.
        let mut state = build();
        trim_reasoning(&mut state, 1);
        assert_eq!(traces(&state), vec!["t3"]);

        // A deeper history is a knob, not a fixed rule.
        let mut state = build();
        trim_reasoning(&mut state, 2);
        assert_eq!(traces(&state), vec!["t2", "t3"]);

        // 0 is for endpoints that reject reasoning_content in the request.
        let mut state = build();
        trim_reasoning(&mut state, 0);
        assert!(traces(&state).is_empty());
    }

    #[test]
    fn trimming_reasoning_shrinks_the_estimate() {
        // The estimate has to follow the trim, or compaction fires on tokens
        // the endpoint never sees.
        let mut state = ConversationState::new();
        state.push(Message::user("go"));
        state.push(Message {
            reasoning_content: Some("a".repeat(4000)),
            ..Message::assistant("one")
        });
        state.push(Message::tool_result("c1", "out"));
        state.push(Message {
            reasoning_content: Some("b".repeat(4000)),
            ..Message::assistant("two")
        });

        let before = state.estimated_tokens(0);
        trim_reasoning(&mut state, 1);
        let after = state.estimated_tokens(0);
        assert_eq!(before - after, 1000, "4000 chars of trace is about 1000 tokens");
    }

    #[tokio::test]
    async fn no_compaction_below_threshold() {
        let mut state = ConversationState::new();
        state.push(Message::user("hi"));
        let limits = Limits { context_budget: 100_000, ..Limits::default() };
        // A client that would fail if called.
        let llm = LlmClient::new(&crate::config::LlmConfig::default()).unwrap();
        let result = maybe_compact(
            &mut state,
            &limits,
            &llm,
            "m",
            0,
            SummariserSettings {
                max_tokens_field: "max_tokens",
                max_tokens: 3000,
                temperature: None,
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(result, Compaction::NotNeeded);
        assert_eq!(state.messages.len(), 1);
    }

    /// Compacts everything it may, with a summariser that cannot be reached.
    async fn compact_all(state: &mut ConversationState) -> Compaction {
        let config = crate::config::LlmConfig {
            base_url: "http://127.0.0.1:1/v1".into(),
            ..crate::config::LlmConfig::default()
        };
        let limits = Limits { compact_threshold: 0.0, ..Limits::default() };
        let settings = SummariserSettings {
            max_tokens_field: "max_tokens",
            max_tokens: 3000,
            temperature: None,
        };
        let llm = LlmClient::new(&config).unwrap();
        maybe_compact(state, &limits, &llm, "m", 0, settings, &CancellationToken::new())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn compacting_a_long_run_keeps_the_request_in_front() {
        let mut state = ConversationState::new();
        state.push(Message::user("THE TASK"));
        let mut step = 0;
        // Twice, since the second pass meets the history the first one left.
        for _ in 0..2 {
            for _ in 0..20 {
                step += 1;
                state.push(assistant_with_calls(&format!("c{step}")));
                state.push(Message::tool_result(format!("c{step}"), "output"));
            }
            assert!(matches!(compact_all(&mut state).await, Compaction::Compacted { .. }));
            assert_eq!(state.messages[0], Message::user("THE TASK"));
            assert_eq!(state.messages[1].role, "assistant");
            assert_eq!(state.messages.iter().filter(|m| m.role == "user").count(), 1);
            assert!(state.messages.len() <= 12, "{}", state.messages.len());
        }
    }

    #[tokio::test]
    async fn compaction_does_not_claim_progress_by_moving_the_request() {
        // Only the request lies before the split, and it would be put back.
        let mut state = ConversationState::new();
        state.push(Message::user("THE TASK"));
        state.push(assistant_with_calls("c1"));
        state.push(Message::tool_result("c1", "output"));
        assert_eq!(compact_all(&mut state).await, Compaction::NotNeeded);
        assert_eq!(state.messages.len(), 3);
    }
}
