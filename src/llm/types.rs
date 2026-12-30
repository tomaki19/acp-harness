//! OpenAI chat-completions wire types.
//!
//! Kept deliberately close to the documented schema, plus `reasoning_content`,
//! which several local servers (llama.cpp, Lemonade, vLLM with reasoning
//! models) emit as an extension.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One entry of the conversation.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Message {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Non-standard extension; only ever set on assistant messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self { role: "system".into(), content: Some(text.into()), ..Default::default() }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self { role: "user".into(), content: Some(text.into()), ..Default::default() }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self { role: "assistant".into(), content: Some(text.into()), ..Default::default() }
    }

    pub fn tool_result(tool_call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: Some(text.into()),
            tool_call_id: Some(tool_call_id.into()),
            ..Default::default()
        }
    }

    /// Rough token estimate. Good enough for a compaction trigger; not a
    /// tokenizer. Four characters per token is the usual rule of thumb.
    pub fn estimated_tokens(&self) -> usize {
        let mut chars = self.content.as_ref().map_or(0, |c| c.len());
        chars += self.reasoning_content.as_ref().map_or(0, |c| c.len());
        chars += self.name.as_ref().map_or(0, |n| n.len());
        if let Some(calls) = &self.tool_calls {
            for call in calls {
                chars += call.function.name.len() + call.function.arguments.len() + 8;
            }
        }
        // Per-message overhead for role and framing tokens.
        chars / 4 + 6
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: FunctionCall,
}

impl ToolCall {
    /// A call the harness makes on the model's behalf.
    pub fn made_here(name: &str, arguments: &serde_json::Value) -> Self {
        Self {
            // Nine letters and digits: some endpoints accept no other form of id.
            id: uuid::Uuid::new_v4().simple().to_string()[..9].to_string(),
            kind: "function".into(),
            function: FunctionCall { name: name.into(), arguments: arguments.to_string() },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: String,
}

/// A tool advertised to the model.
#[derive(Debug, Clone, Serialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: FunctionDefinition,
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolDefinition {
    pub fn new(name: &str, description: &str, parameters: Value) -> Self {
        Self {
            kind: "function",
            function: FunctionDefinition {
                name: name.into(),
                description: description.into(),
                parameters,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDefinition>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Output token limit, serialised under its real wire name. The field name
    /// differs by model family (`max_tokens` vs `max_completion_tokens`), so it
    /// cannot be a fixed struct field.
    #[serde(skip_serializing_if = "Option::is_none", flatten)]
    pub token_limit: Option<TokenLimit>,
    /// How much a model may think first. Only sent for decisions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// The output token limit under its configured wire name.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct TokenLimit(std::collections::BTreeMap<String, u32>);

impl TokenLimit {
    /// Builds the limit using the configured field name.
    pub fn named(field: &str, tokens: u32) -> Self {
        let mut map = std::collections::BTreeMap::new();
        map.insert(field.to_string(), tokens);
        Self(map)
    }

    pub fn field(&self) -> Option<(&str, u32)> {
        self.0.iter().next().map(|(name, tokens)| (name.as_str(), *tokens))
    }
}

/// What one assistant turn produced, after streaming is reassembled.
#[derive(Debug, Clone, Default)]
pub struct AssistantTurn {
    pub content: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: Option<String>,
    pub usage: Option<Usage>,
    /// The connection closed before the endpoint said the answer was complete.
    pub interrupted: bool,
}

impl AssistantTurn {
    /// The history message for an answer that was cut short.
    ///
    /// Calls it announced are dropped: their arguments may be incomplete, they
    /// never run, and a call without a result makes strict endpoints reject
    /// every later request.
    pub fn into_cut_short_message(mut self, keep_reasoning: bool) -> Message {
        if !self.tool_calls.is_empty() {
            self.tool_calls.clear();
            self.content.push_str("\n[harness: a tool call was cut off and did not run]");
        } else if self.content.trim().is_empty() {
            self.content = "[harness: the answer was cut off before any text]".into();
        }
        self.into_message_with(keep_reasoning)
    }

    /// Converts to a history message, optionally dropping the reasoning text
    /// for endpoints that reject an assistant message carrying it.
    pub fn into_message_with(self, keep_reasoning: bool) -> Message {
        let mut message = self.into_message();
        if !keep_reasoning {
            message.reasoning_content = None;
        }
        message
    }

    pub fn into_message(self) -> Message {
        Message {
            role: "assistant".into(),
            content: if self.content.is_empty() { Some(String::new()) } else { Some(self.content) },
            tool_calls: if self.tool_calls.is_empty() { None } else { Some(self.tool_calls) },
            reasoning_content: if self.reasoning.is_empty() { None } else { Some(self.reasoning) },
            ..Default::default()
        }
    }
}

/// Token counts as the endpoint reports them, or a sum of several.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// All input, including `cached_tokens`.
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cached_tokens: u64,
}

impl Usage {
    /// Reads a `usage` object. `None` when it holds no counts: servers add
    /// fields and nulls of their own, which must never fail a response.
    pub(crate) fn from_json(value: &Value) -> Option<Self> {
        let count = |path: &str| value.pointer(path).and_then(Value::as_u64).unwrap_or(0);
        let (prompt, completion) = (count("/prompt_tokens"), count("/completion_tokens"));
        let usage = Self {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: count("/total_tokens").max(prompt + completion),
            cached_tokens: count("/prompt_tokens_details/cached_tokens"),
        };
        (usage.total_tokens > 0).then_some(usage)
    }
}

impl std::ops::AddAssign for Usage {
    fn add_assign(&mut self, other: Self) {
        self.prompt_tokens += other.prompt_tokens;
        self.completion_tokens += other.completion_tokens;
        self.total_tokens += other.total_tokens;
        self.cached_tokens += other.cached_tokens;
    }
}

fn lenient_usage<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Option<Usage>, D::Error> {
    Ok(Usage::from_json(&Value::deserialize(from)?))
}

// ---- Streaming chunk shapes ----

#[derive(Debug, Deserialize)]
pub struct ChatChunk {
    #[serde(default)]
    pub choices: Vec<ChunkChoice>,
    #[serde(default, deserialize_with = "lenient_usage")]
    pub usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
pub struct ChunkChoice {
    #[serde(default)]
    pub delta: Delta,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(from = "WireDelta")]
pub struct Delta {
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
    pub tool_calls: Option<Vec<DeltaToolCall>>,
}

/// A delta as sent. `content` is a string or a list of typed parts.
#[derive(Deserialize)]
struct WireDelta {
    #[serde(default)]
    content: Value,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<DeltaToolCall>>,
}

impl From<WireDelta> for Delta {
    fn from(wire: WireDelta) -> Self {
        let (text, thinking) = split_content(&wire.content);
        let some = |text: String| (!text.is_empty()).then_some(text);
        Self {
            content: some(text),
            reasoning_content: wire.reasoning_content.or(some(thinking)),
            tool_calls: wire.tool_calls,
        }
    }
}

/// Splits message content into text and thinking.
///
/// Some reasoning models answer in parts: `{"type": "text", "text": ..}` and
/// `{"type": "thinking", "thinking": [..text parts..]}`, both in one list.
pub(crate) fn split_content(content: &Value) -> (String, String) {
    let (mut text, mut thinking) = (String::new(), String::new());
    match content {
        Value::String(whole) => text.push_str(whole),
        Value::Array(parts) => {
            for part in parts {
                if let Some(inner) = part.get("thinking") {
                    let (inner, nested) = split_content(inner);
                    thinking.push_str(&inner);
                    thinking.push_str(&nested);
                } else if let Some(inner) = part.get("text").and_then(Value::as_str) {
                    text.push_str(inner);
                }
            }
        }
        _ => {}
    }
    (text, thinking)
}

#[derive(Debug, Deserialize)]
pub struct DeltaToolCall {
    /// Position of this call within the assistant message. Optional because
    /// some servers omit it, in which case calls are keyed by `id` instead.
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub function: Option<DeltaFunction>,
}

#[derive(Debug, Deserialize)]
pub struct DeltaFunction {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
}

/// Accumulates streamed deltas into a single [`AssistantTurn`].
#[derive(Debug)]
pub struct TurnAccumulator {
    turn: AssistantTurn,
    /// Tool calls in arrival order. Fragments are matched to a slot by index
    /// when the server supplies one, and by id otherwise; the two are kept in
    /// one list so ordering is the order the model asked for them.
    tool_calls: Vec<PartialToolCall>,
    /// Upper bound on parallel calls, so a malformed stream cannot allocate
    /// unboundedly.
    max_tool_calls: usize,
}

/// A tool call being assembled from streamed fragments.
#[derive(Debug, Default)]
struct PartialToolCall {
    index: Option<usize>,
    id: String,
    name: String,
    arguments: String,
}

impl PartialToolCall {
    fn new(index: Option<usize>) -> Self {
        Self { index, ..Default::default() }
    }
}

impl Default for TurnAccumulator {
    fn default() -> Self {
        Self {
            turn: AssistantTurn::default(),
            tool_calls: Vec::new(),
            max_tool_calls: 128,
        }
    }
}

impl TurnAccumulator {
    pub fn apply(&mut self, chunk: ChatChunk) {
        if let Some(usage) = chunk.usage {
            self.turn.usage = Some(usage);
        }
        for choice in chunk.choices {
            if let Some(reasoning) = choice.delta.reasoning_content {
                self.turn.reasoning.push_str(&reasoning);
            }
            if let Some(content) = choice.delta.content {
                self.turn.content.push_str(&content);
            }
            if let Some(fragments) = choice.delta.tool_calls {
                for fragment in fragments {
                    self.apply_fragment(fragment);
                }
            }
            if let Some(reason) = choice.finish_reason {
                self.turn.finish_reason = Some(reason);
            }
        }
    }

    fn apply_fragment(&mut self, fragment: DeltaToolCall) {
        let slot = self.slot_for(&fragment);

        if let Some(id) = fragment.id
            && !id.is_empty()
        {
            // A repeated id is the same call; a repeated full name in a later
            // fragment is a server quirk and must not be concatenated.
            slot.id = id;
        }
        if let Some(function) = fragment.function {
            if let Some(name) = function.name
                && !name.is_empty()
                && slot.name.is_empty()
            {
                slot.name = name;
            }
            if let Some(args) = function.arguments {
                slot.arguments.push_str(&args);
            }
        }
    }

    /// Finds the slot a fragment belongs to, creating one if needed.
    ///
    /// Servers differ in what they send: some give a stable `index`, some only
    /// an `id` on the first fragment, some neither. The rules below are
    /// ordered so that a fragment carrying a new `id` always starts a new call,
    /// which is the only interpretation that cannot merge unrelated calls.
    fn slot_for(&mut self, fragment: &DeltaToolCall) -> &mut PartialToolCall {
        let id = fragment.id.as_deref().filter(|id| !id.is_empty());

        // 1. A known id continues its own call.
        if let Some(id) = id
            && let Some(position) = self.tool_calls.iter().position(|call| call.id == id)
        {
            return &mut self.tool_calls[position];
        }

        // 2. A known index continues its own call, provided the fragment is not
        //    announcing a different id for it.
        if let Some(index) = fragment.index
            && let Some(position) = self
                .tool_calls
                .iter()
                .position(|call| call.index == Some(index))
        {
            let compatible = match (id, self.tool_calls[position].id.as_str()) {
                (Some(new), existing) => existing.is_empty() || existing == new,
                (None, _) => true,
            };
            if compatible {
                return &mut self.tool_calls[position];
            }
        }

        // 3. An id we have not seen, or an unseen index, starts a new call.
        let starts_new = id.is_some() || fragment.index.is_some();
        if starts_new && self.tool_calls.len() < self.max_tool_calls {
            self.tool_calls.push(PartialToolCall::new(fragment.index));
            return self.tool_calls.last_mut().expect("just pushed");
        }

        // 4. No identifying information: continue the most recent call, since
        //    this is a continuation of one call's streamed fragments.
        if self.tool_calls.is_empty() {
            self.tool_calls.push(PartialToolCall::new(fragment.index));
        }
        self.tool_calls.last_mut().expect("non-empty")
    }

    pub fn finish(mut self) -> AssistantTurn {
        let mut seen_ids: Vec<String> = Vec::new();
        let mut calls: Vec<ToolCall> = Vec::new();

        for partial in self.tool_calls {
            // A call with no name never materialised; drop it rather than send
            // an unusable entry to the model's history.
            if partial.name.is_empty() {
                continue;
            }
            // The protocol requires a unique, non-empty id on every call,
            // because tool results are correlated by it. A repeat cannot occur
            // here (a repeat is folded into the same call), so this is a
            // belt-and-braces guard against a malformed stream.
            let mut id = partial.id;
            if id.is_empty() || seen_ids.contains(&id) {
                id = format!("call_{}", seen_ids.len() + 1);
            }
            seen_ids.push(id.clone());
            calls.push(ToolCall {
                id,
                kind: "function".into(),
                function: FunctionCall {
                    name: partial.name,
                    arguments: partial.arguments,
                },
            });
        }

        self.turn.tool_calls = calls;
        self.turn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a chunk carrying tool-call fragments.
    fn chunk(fragments: Vec<DeltaToolCall>) -> ChatChunk {
        ChatChunk {
            choices: vec![ChunkChoice {
                delta: Delta { tool_calls: Some(fragments), ..Default::default() },
                finish_reason: None,
            }],
            usage: None,
        }
    }

    fn fragment(
        index: Option<usize>,
        id: Option<&str>,
        name: Option<&str>,
        args: Option<&str>,
    ) -> DeltaToolCall {
        DeltaToolCall {
            index,
            id: id.map(str::to_owned),
            function: Some(DeltaFunction {
                name: name.map(str::to_owned),
                arguments: args.map(str::to_owned),
            }),
        }
    }

    #[test]
    fn odd_usage_never_costs_the_chunk_it_came_with() {
        for (usage, total) in [
            (r#"null"#, None),
            (r#"{}"#, None),
            (r#"{"prompt_tokens": null, "completion_tokens": 3}"#, Some(3)),
            (r#"{"prompt_tokens": 5, "completion_tokens": 3, "prompt_tokens_details": null}"#, Some(8)),
            (r#""none""#, None),
        ] {
            let chunk = format!(r#"{{"choices": [{{"delta": {{"content": "hi"}}}}], "usage": {usage}}}"#);
            let chunk: ChatChunk = serde_json::from_str(&chunk).expect(usage);
            assert_eq!(chunk.usage.map(|usage| usage.total_tokens), total, "{usage}");
            assert_eq!(chunk.choices[0].delta.content.as_deref(), Some("hi"));
        }
    }

    /// Seen live: the part list that ends the thinking also starts the answer,
    /// so skipping it cut off the first words.
    #[test]
    fn content_parts_are_split_into_text_and_thinking() {
        let mut acc = TurnAccumulator::default();
        for delta in [
            r#"{"content": ""}"#,
            r#"{"content": [{"type": "thinking", "thinking": [{"type": "text", "text": "hm"}]}]}"#,
            r#"{"content": [{"type": "thinking", "thinking": [{"type": "text", "text": "."}]},
                            {"type": "text", "text": "Hi! How"}]}"#,
            r#"{"content": " are you?"}"#,
            r#"{"content": null}"#,
        ] {
            let chunk = format!(r#"{{"choices": [{{"delta": {delta}}}]}}"#);
            acc.apply(serde_json::from_str(&chunk).unwrap());
        }
        let turn = acc.finish();
        assert_eq!(turn.content, "Hi! How are you?");
        assert_eq!(turn.reasoning, "hm.");
    }

    #[test]
    fn accumulates_text_reasoning_and_interleaved_tool_calls() {
        let mut acc = TurnAccumulator::default();
        acc.apply(ChatChunk {
            choices: vec![ChunkChoice {
                delta: Delta { reasoning_content: Some("think".into()), ..Default::default() },
                finish_reason: None,
            }],
            usage: None,
        });
        acc.apply(ChatChunk {
            choices: vec![ChunkChoice {
                delta: Delta {
                    content: Some("Hello".into()),
                    tool_calls: Some(vec![
                        fragment(Some(0), Some("call_a"), Some("read_file"), Some("{\"pa")),
                        fragment(Some(1), Some("call_b"), Some("list_dir"), Some("{}")),
                    ]),
                    ..Default::default()
                },
                finish_reason: None,
            }],
            usage: None,
        });
        acc.apply(ChatChunk {
            choices: vec![ChunkChoice {
                delta: Delta {
                    tool_calls: Some(vec![fragment(Some(0), None, None, Some("th\":\"a\"}"))]),
                    ..Default::default()
                },
                finish_reason: Some("tool_calls".into()),
            }],
            usage: Some(Usage { total_tokens: 9, ..Default::default() }),
        });

        let turn = acc.finish();
        assert_eq!(turn.content, "Hello");
        assert_eq!(turn.reasoning, "think");
        assert_eq!(turn.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(turn.tool_calls.len(), 2);
        assert_eq!(turn.tool_calls[0].id, "call_a");
        assert_eq!(turn.tool_calls[0].function.name, "read_file");
        assert_eq!(turn.tool_calls[0].function.arguments, "{\"path\":\"a\"}");
        assert_eq!(turn.tool_calls[1].function.name, "list_dir");
        assert_eq!(turn.usage.unwrap().total_tokens, 9);
    }

    #[test]
    fn missing_index_does_not_merge_parallel_calls() {
        // Two distinct calls, neither carrying an index.
        let mut acc = TurnAccumulator::default();
        acc.apply(chunk(vec![
            fragment(None, Some("a"), Some("read_file"), Some("{}")),
            fragment(None, Some("b"), Some("list_dir"), Some("{}")),
        ]));
        let turn = acc.finish();
        assert_eq!(turn.tool_calls.len(), 2, "{:?}", turn.tool_calls);
        assert_eq!(turn.tool_calls[0].function.name, "read_file");
        assert_eq!(turn.tool_calls[1].function.name, "list_dir");
    }

    #[test]
    fn fragments_without_index_or_id_continue_the_same_call() {
        let mut acc = TurnAccumulator::default();
        acc.apply(chunk(vec![fragment(None, Some("x"), Some("write_file"), Some("{\"pa"))]));
        acc.apply(chunk(vec![fragment(None, None, None, Some("th\":\"a\"}"))]));
        let turn = acc.finish();
        assert_eq!(turn.tool_calls.len(), 1, "{:?}", turn.tool_calls);
        assert_eq!(turn.tool_calls[0].function.arguments, "{\"path\":\"a\"}");
    }

    #[test]
    fn repeated_full_name_is_not_concatenated() {
        let mut acc = TurnAccumulator::default();
        acc.apply(chunk(vec![fragment(Some(0), Some("c1"), Some("read_file"), Some("{}"))]));
        acc.apply(chunk(vec![fragment(Some(0), None, Some("read_file"), None)]));
        let turn = acc.finish();
        assert_eq!(turn.tool_calls[0].function.name, "read_file");
    }

    #[test]
    fn missing_ids_get_unique_generated_ids() {
        let mut acc = TurnAccumulator::default();
        acc.apply(chunk(vec![
            fragment(Some(0), None, Some("read_file"), Some("{}")),
            fragment(Some(1), None, Some("list_dir"), Some("{}")),
        ]));
        let turn = acc.finish();
        assert_eq!(turn.tool_calls.len(), 2);
        assert!(!turn.tool_calls[0].id.is_empty());
        assert_ne!(turn.tool_calls[0].id, turn.tool_calls[1].id);
    }

    #[test]
    fn a_repeated_id_is_treated_as_the_same_call() {
        // The id is the call's identity: the same id on two indices is one call
        // whose fragments arrived under different indices, not two calls. Tool
        // results are correlated by id, so this is the safe reading.
        let mut acc = TurnAccumulator::default();
        acc.apply(chunk(vec![
            fragment(Some(0), Some("same"), Some("read_file"), Some("{\"a\":")),
            fragment(Some(1), Some("same"), None, Some("1}")),
        ]));
        let turn = acc.finish();
        assert_eq!(turn.tool_calls.len(), 1, "{:?}", turn.tool_calls);
        assert_eq!(turn.tool_calls[0].function.name, "read_file");
        assert_eq!(turn.tool_calls[0].function.arguments, "{\"a\":1}");
    }

    #[test]
    fn a_huge_index_cannot_exhaust_memory() {
        let mut acc = TurnAccumulator::default();
        acc.apply(chunk(vec![fragment(
            Some(usize::MAX),
            Some("c1"),
            Some("read_file"),
            Some("{}"),
        )]));
        // Exactly one call, not usize::MAX placeholders.
        assert_eq!(acc.finish().tool_calls.len(), 1);
    }

    #[test]
    fn nameless_calls_are_dropped() {
        let mut acc = TurnAccumulator::default();
        acc.apply(chunk(vec![fragment(Some(0), Some("c1"), None, Some("{}"))]));
        assert!(acc.finish().tool_calls.is_empty());
    }

    fn request(temperature: Option<f32>, limit: Option<TokenLimit>) -> ChatRequest {
        ChatRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            stream: true,
            reasoning_effort: None,
            temperature,
            token_limit: limit,
        }
    }

    #[test]
    fn token_limit_uses_the_configured_field_name() {
        let legacy = serde_json::to_value(request(None, Some(TokenLimit::named("max_tokens", 99))))
            .unwrap();
        assert_eq!(legacy["max_tokens"], 99);
        assert!(legacy.get("max_completion_tokens").is_none());

        // OpenAI reasoning models refuse `max_tokens`.
        let reasoning = serde_json::to_value(request(
            None,
            Some(TokenLimit::named("max_completion_tokens", 99)),
        ))
        .unwrap();
        assert_eq!(reasoning["max_completion_tokens"], 99);
        assert!(reasoning.get("max_tokens").is_none());
    }

    #[test]
    fn omitting_temperature_omits_the_field() {
        // Reasoning models reject a non-default temperature, so `None` must
        // mean "not sent" rather than "send the default".
        let json = serde_json::to_value(request(None, None)).unwrap();
        assert!(json.get("temperature").is_none());
        assert!(json.get("max_tokens").is_none());

        let json = serde_json::to_value(request(Some(0.0), None)).unwrap();
        assert_eq!(json["temperature"], 0.0);
    }

    #[test]
    fn reasoning_can_be_dropped_from_history() {
        let turn = AssistantTurn { content: "hi".into(), reasoning: "thinking".into(), ..Default::default() };
        let kept = turn.clone().into_message_with(true);
        assert_eq!(kept.reasoning_content.as_deref(), Some("thinking"));
        let dropped = turn.into_message_with(false);
        assert!(dropped.reasoning_content.is_none());
        assert_eq!(dropped.content.as_deref(), Some("hi"));
    }

    #[test]
    fn assistant_message_omits_empty_fields() {
        let msg = AssistantTurn { content: "hi".into(), ..Default::default() }.into_message();
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["role"], "assistant");
        assert_eq!(json["content"], "hi");
        assert!(json.get("tool_calls").is_none());
        assert!(json.get("reasoning_content").is_none());
    }
}
