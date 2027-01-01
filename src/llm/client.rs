//! HTTP client for OpenAI-protocol chat completions.
//!
//! Only the subset this harness needs: streaming chat completions, a
//! non-streaming call for summarisation, and a model listing for diagnostics.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::config::LlmConfig;
use crate::llm::types::{
    AssistantTurn, ChatChunk, ChatRequest, TurnAccumulator, Usage, split_content,
};

/// Incremental model output, delivered while the response streams in.
#[derive(Debug, Clone, PartialEq)]
pub enum LlmEvent {
    /// Visible assistant text.
    Text(String),
    /// Reasoning tokens, when the server exposes them.
    Reasoning(String),
}

/// Cheap to clone: the HTTP client is an `Arc` internally.
#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    config: LlmConfig,
    meter: UsageMeter,
}

/// Adds up the tokens of every call made with it. Clones share the count.
#[derive(Debug, Clone, Default)]
pub struct UsageMeter(Arc<Mutex<Usage>>);

impl UsageMeter {
    fn record(&self, turn: &AssistantTurn) {
        if let Some(usage) = turn.usage {
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) += usage;
        }
    }

    pub fn total(&self) -> Usage {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A streamed request, which must ask for token counts to get them.
#[derive(Serialize)]
struct Streamed<'a> {
    #[serde(flatten)]
    request: &'a ChatRequest,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_options: Option<serde_json::Value>,
}

impl LlmClient {
    pub fn new(config: &LlmConfig) -> Result<Self> {
        let http = crate::http::client()
            .timeout(Duration::from_secs(config.request_timeout_secs))
            .read_timeout(Duration::from_secs(config.read_timeout_secs))
            .connect_timeout(Duration::from_secs(15))
            .redirect(same_server_redirects())
            .build()
            .context("building HTTP client")?;
        Ok(Self { http, config: config.clone(), meter: UsageMeter::default() })
    }

    /// Counts the tokens of this client's calls on `meter`.
    pub fn metered(mut self, meter: &UsageMeter) -> Self {
        self.meter = meter.clone();
        self
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.config.base_url.trim_end_matches('/'))
    }

    fn decorate(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let mut builder = builder;
        if let Some(key) = self.config.api_key.as_ref().filter(|key| !key.is_empty()) {
            builder = builder.bearer_auth(key);
        }
        for (name, value) in &self.config.extra_headers {
            builder = builder.header(name, value);
        }
        builder
    }

    /// Names of models the endpoint reports. Used at startup for a clear error
    /// when the configured model is missing.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        let url = format!("{}/models", self.config.base_url.trim_end_matches('/'));
        let response = self
            .decorate(self.http.get(&url))
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            // Some servers repeat the key they refuse. Before the cut, which
            // could leave a part of it.
            let body = match self.config.api_key.as_deref().filter(|key| !key.is_empty()) {
                Some(key) => body.replace(key, "<key>"),
                None => body,
            };
            bail!("GET {url} returned {status}: {}", truncate(&body, 500));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&body).context("parsing /models response")?;
        Ok(parsed
            .get("data")
            .and_then(|data| data.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("id").and_then(|id| id.as_str()).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// One blocking completion. Used for compaction summaries, where streaming
    /// would only add noise.
    pub async fn complete(&self, request: &ChatRequest) -> Result<AssistantTurn> {
        self.complete_cancellable(request, &CancellationToken::new()).await
    }

    /// As [`LlmClient::complete`], but abortable.
    ///
    /// Compaction runs inside a turn, so it must respect the same cancellation:
    /// a user who cancels should not wait for a summariser that has no idea.
    pub async fn complete_cancellable(
        &self,
        request: &ChatRequest,
        cancel: &CancellationToken,
    ) -> Result<AssistantTurn> {
        let mut request = request.clone();
        request.stream = false;
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled()),
            result = self
                .decorate(self.http.post(self.endpoint()))
                .json(&request)
                .send() => result.with_context(|| format!("POST {}", self.endpoint()))?,
        };
        let status = response.status();
        // Servers may send the head at once and the body when it is done.
        let body = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled()),
            body = response.text() => body.unwrap_or_default(),
        };
        if !status.is_success() {
            return Err(LlmError::from_status(status, &body, None).into());
        }
        let value: serde_json::Value =
            serde_json::from_str(&body).context("parsing completion response")?;
        let message = value
            .pointer("/choices/0/message")
            .context("completion response had no choices[0].message")?;

        let mut turn = AssistantTurn::default();
        let (content, thinking) = split_content(&message["content"]);
        turn.content = content;
        turn.reasoning = message
            .get("reasoning_content")
            .and_then(|c| c.as_str())
            .map_or(thinking, str::to_string);
        turn.finish_reason = value
            .pointer("/choices/0/finish_reason")
            .and_then(|r| r.as_str())
            .map(str::to_owned);
        if let Some(calls) = message.get("tool_calls").and_then(|c| c.as_array()) {
            for call in calls {
                let name = call
                    .pointer("/function/name")
                    .and_then(|n| n.as_str())
                    .unwrap_or_default();
                let arguments = call
                    .pointer("/function/arguments")
                    .and_then(|a| a.as_str())
                    .unwrap_or("{}");
                turn.tool_calls.push(crate::llm::types::ToolCall {
                    id: call.get("id").and_then(|i| i.as_str()).unwrap_or_default().to_string(),
                    kind: "function".into(),
                    function: crate::llm::types::FunctionCall {
                        name: name.to_string(),
                        arguments: arguments.to_string(),
                    },
                });
            }
        }
        turn.usage = value.get("usage").and_then(Usage::from_json);
        self.meter.record(&turn);
        Ok(turn)
    }

    /// Streams a chat completion, invoking `on_event` as tokens arrive.
    ///
    /// Cancelling `cancel` aborts the request and returns whatever was
    /// accumulated; the caller decides whether that is a partial turn.
    pub async fn stream(
        &self,
        request: &ChatRequest,
        cancel: &CancellationToken,
        on_event: &mut (dyn FnMut(LlmEvent) + Send),
    ) -> Result<AssistantTurn> {
        let mut request = request.clone();
        request.stream = true;

        // Retries are only safe before anything has been emitted: once the
        // client has seen tokens, restarting would duplicate them.
        let mut attempt = 0usize;
        let mut emitted = false;
        loop {
            attempt += 1;
            match self
                .stream_once(&request, cancel, on_event, &mut emitted)
                .await
            {
                Ok(turn) => return Ok(turn),
                Err(error) => {
                    let asked = error.downcast_ref::<LlmError>().and_then(|e| e.retry_after);
                    let retryable = !emitted
                        && attempt <= self.config.max_retries
                        && is_retryable(&error)
                        && asked.is_none_or(|wait| wait <= MAX_RETRY_AFTER);
                    if !retryable {
                        return Err(error);
                    }
                    let delay = asked.unwrap_or_default().max(backoff(attempt));
                    tracing::warn!(
                        %error,
                        attempt,
                        delay_ms = delay.as_millis(),
                        "retrying chat completion"
                    );
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(cancelled()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    }

    /// One attempt. `emitted` records whether the caller has seen output.
    async fn stream_once(
        &self,
        request: &ChatRequest,
        cancel: &CancellationToken,
        on_event: &mut (dyn FnMut(LlmEvent) + Send),
        emitted: &mut bool,
    ) -> Result<AssistantTurn> {
        let stream_options =
            self.config.report_usage.then(|| serde_json::json!({ "include_usage": true }));
        let request = Streamed { request, stream_options };
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled()),
            result = self.decorate(self.http.post(self.endpoint())).json(&request).send() => {
                result.with_context(|| format!("POST {}", self.endpoint()))?
            }
        };

        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            let body = response.text().await.unwrap_or_default();
            return Err(LlmError::from_status(status, &body, retry_after).into());
        }

        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut accumulator = TurnAccumulator::default();
        let mut saw_done = false;
        let mut saw_finish = false;

        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(cancelled()),
                chunk = stream.next() => chunk,
            };
            let Some(chunk) = next else { break };
            let chunk = chunk.context("reading response stream")?;
            buffer.extend_from_slice(&chunk);

            // SSE frames are separated by a blank line.
            while let Some(position) = find_frame_end(&buffer) {
                let frame: Vec<u8> = buffer.drain(..position).collect();
                // Drop the separator itself.
                let consumed = if buffer.starts_with(b"\r\n") {
                    2
                } else if buffer.starts_with(b"\n") {
                    1
                } else {
                    0
                };
                buffer.drain(..consumed);

                let text = String::from_utf8_lossy(&frame);
                match handle_frame(&text, &mut accumulator, on_event, emitted)? {
                    FrameOutcome::Done => saw_done = true,
                    FrameOutcome::Finished => saw_finish = true,
                    FrameOutcome::Continue => {}
                }
            }
            if saw_done {
                break;
            }
        }

        // Some servers close without the blank line that ends the last frame.
        if !saw_done && !buffer.is_empty() {
            let text = String::from_utf8_lossy(&buffer);
            match handle_frame(&text, &mut accumulator, on_event, emitted)? {
                FrameOutcome::Done => saw_done = true,
                FrameOutcome::Finished => saw_finish = true,
                FrameOutcome::Continue => {}
            }
        }

        // A stream that ended without a terminator is a truncated answer, not
        // a finished one.
        let interrupted = !saw_done && !saw_finish;
        if interrupted {
            if !(*emitted) {
                return Err(LlmError {
                    message: "stream ended before any output".into(),
                    status: None,
                    transient: true,
                    retry_after: None,
                }
                .into());
            }
            tracing::warn!("stream ended without a finish_reason or [DONE] marker");
        }

        let mut turn = accumulator.finish();
        turn.interrupted = interrupted;
        self.meter.record(&turn);
        Ok(turn)
    }
}

/// The longest `Retry-After` worth waiting for. Beyond it the user is better
/// served by the error than by a turn that seems to hang.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

/// A request the endpoint answered with a failure.
///
/// Typed, so that callers decide by its fields and never by its wording, and
/// the message stays fit to show to a user.
#[derive(Debug)]
pub struct LlmError {
    message: String,
    /// The HTTP status, if there was a response.
    pub status: Option<u16>,
    /// Worth retrying: 429, 5xx, or a connection that gave nothing.
    transient: bool,
    /// How long the endpoint asked to wait.
    retry_after: Option<Duration>,
}

impl LlmError {
    fn from_status(
        status: reqwest::StatusCode,
        body: &str,
        retry_after: Option<Duration>,
    ) -> Self {
        let mut message =
            format!("chat completion failed with {status}: {}", truncate(body, 800));
        if let Some(wait) = retry_after {
            message.push_str(&format!(" (retry after {}s)", wait.as_secs()));
        }
        Self {
            message,
            status: Some(status.as_u16()),
            transient: status.is_server_error() || status.as_u16() == 429,
            retry_after,
        }
    }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LlmError {}

fn is_retryable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<LlmError>().is_some_and(|e| e.transient)
        || error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_timeout() || e.is_connect() || e.is_request())
}

fn backoff(attempt: usize) -> std::time::Duration {
    // 0.5s, 1s, 2s, 4s ... capped.
    let millis = 500u64.saturating_mul(1u64 << attempt.min(5).saturating_sub(1));
    std::time::Duration::from_millis(millis.min(8_000))
}

/// Error marker meaning "the caller cancelled". Distinguished so callers do not
/// report it as a failure.
pub const CANCELLED: &str = "__harness_cancelled__";

fn cancelled() -> anyhow::Error {
    anyhow::anyhow!(CANCELLED)
}

/// Yields the offset just past a `\n\n` or `\r\n\r\n` frame terminator.
fn find_frame_end(buffer: &[u8]) -> Option<usize> {
    let mut index = 0;
    while index + 1 < buffer.len() {
        if buffer[index] == b'\n' && buffer[index + 1] == b'\n' {
            return Some(index + 2);
        }
        if index + 3 < buffer.len()
            && &buffer[index..index + 4] == b"\r\n\r\n"
        {
            return Some(index + 4);
        }
        index += 1;
    }
    None
}

/// What a frame told us about the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameOutcome {
    Continue,
    /// `[DONE]` was received.
    Done,
    /// A `finish_reason` was seen; the stream should end shortly.
    Finished,
}

/// Handles one SSE frame.
fn handle_frame(
    frame: &str,
    accumulator: &mut TurnAccumulator,
    on_event: &mut (dyn FnMut(LlmEvent) + Send),
    emitted: &mut bool,
) -> Result<FrameOutcome> {
    let mut outcome = FrameOutcome::Continue;
    for line in frame.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            // Comment / keepalive (`: ping`).
            continue;
        }
        let Some(payload) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload == "[DONE]" {
            return Ok(FrameOutcome::Done);
        }
        if payload.is_empty() {
            continue;
        }
        // Some servers report mid-stream failures as a data payload.
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(payload)
            && value.get("error").is_some()
        {
            bail!(
                "endpoint reported an error mid-stream: {}",
                truncate(&value["error"].to_string(), 500)
            );
        }
        let chunk: ChatChunk = match serde_json::from_str(payload) {
            Ok(chunk) => chunk,
            Err(error) => {
                // A malformed chunk should not kill a long run; log and move on.
                tracing::warn!(%error, payload = truncate(payload, 200), "skipping malformed stream chunk");
                continue;
            }
        };
        for choice in &chunk.choices {
            if let Some(reasoning) = &choice.delta.reasoning_content
                && !reasoning.is_empty()
            {
                *emitted = true;
                on_event(LlmEvent::Reasoning(reasoning.clone()));
            }
            if let Some(content) = &choice.delta.content
                && !content.is_empty()
            {
                *emitted = true;
                on_event(LlmEvent::Text(content.clone()));
            }
            if choice.finish_reason.is_some() {
                outcome = FrameOutcome::Finished;
            }
        }
        accumulator.apply(chunk);
    }
    Ok(outcome)
}

/// Prompts and configured headers are meant for one server. A redirect that
/// leads to another is returned as the answer, and so becomes an error.
fn same_server_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same = attempt.previous().first().map(|url| url.origin()) == Some(attempt.url().origin());
        if same && attempt.previous().len() <= 5 { attempt.follow() } else { attempt.stop() }
    })
}

fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… ({} bytes total)", &text[..end], text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_end_handles_lf_and_crlf() {
        assert_eq!(find_frame_end(b"data: a\n\ndata: b"), Some(9));
        assert_eq!(find_frame_end(b"data: a\r\n\r\ndata: b"), Some(11));
        assert_eq!(find_frame_end(b"no terminator"), None);
    }

    #[test]
    fn frame_with_only_comments_is_ignored() {
        let mut acc = TurnAccumulator::default();
        let mut events = Vec::new();
        let mut emitted = false;
        let outcome = handle_frame(": ping\n", &mut acc, &mut |e| events.push(e), &mut emitted).unwrap();
        assert_eq!(outcome, FrameOutcome::Continue);
        assert!(events.is_empty());
        assert!(!emitted);
    }

    #[test]
    fn done_marker_terminates() {
        let mut acc = TurnAccumulator::default();
        let mut events = Vec::new();
        let mut emitted = false;
        assert_eq!(
            handle_frame("data: [DONE]\n", &mut acc, &mut |e| events.push(e), &mut emitted).unwrap(),
            FrameOutcome::Done
        );
    }

    #[test]
    fn text_and_reasoning_are_emitted_and_marked() {
        let mut acc = TurnAccumulator::default();
        let mut events = Vec::new();
        let mut emitted = false;
        let outcome = handle_frame(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\",\"reasoning_content\":\"hm\"}}]}",
            &mut acc,
            &mut |e| events.push(e),
            &mut emitted,
        )
        .unwrap();
        assert_eq!(outcome, FrameOutcome::Continue);
        assert!(emitted, "output must be visible to the retry guard");
        assert_eq!(events, vec![LlmEvent::Reasoning("hm".into()), LlmEvent::Text("hi".into())]);
        assert_eq!(acc.finish().content, "hi");
    }

    #[test]
    fn finish_reason_marks_the_stream_finished() {
        let mut acc = TurnAccumulator::default();
        let mut events = Vec::new();
        let mut emitted = false;
        let outcome = handle_frame(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}",
            &mut acc,
            &mut |e| events.push(e),
            &mut emitted,
        )
        .unwrap();
        assert_eq!(outcome, FrameOutcome::Finished);
    }

    #[test]
    fn mid_stream_error_payload_is_an_error_not_an_empty_chunk() {
        let mut acc = TurnAccumulator::default();
        let mut events = Vec::new();
        let mut emitted = false;
        let error = handle_frame(
            "data: {\"error\":{\"message\":\"overloaded\"}}",
            &mut acc,
            &mut |e| events.push(e),
            &mut emitted,
        )
        .unwrap_err();
        assert!(error.to_string().contains("overloaded"), "{error}");
    }

    #[test]
    fn transient_errors_are_flagged() {
        let failed = |status: u16| {
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            anyhow::Error::from(LlmError::from_status(status, "boom", None))
        };
        assert!(is_retryable(&failed(503)));
        assert!(is_retryable(&failed(429).context("asking the model")));
        assert!(!is_retryable(&failed(400)));
        // What a user sees has to say what happened.
        assert!(failed(503).to_string().contains("503"), "{}", failed(503));
    }

    #[test]
    fn backoff_grows_then_caps() {
        assert_eq!(backoff(1).as_millis(), 500);
        assert_eq!(backoff(2).as_millis(), 1000);
        assert_eq!(backoff(3).as_millis(), 2000);
        assert!(backoff(30).as_millis() <= 8_000);
    }
}
