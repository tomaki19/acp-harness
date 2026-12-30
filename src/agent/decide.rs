//! Narrow decisions made by small models.
//!
//! A decision has two possible answers, and the first is always the one that
//! keeps the work local. The caller falls back to it whenever [`ask`] fails:
//! an unclear, slow, or missing answer must never cost a remote call.
//!
//! Decisions only steer who works on a task. They never reach the approval
//! gate, containment, or the sandbox.

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio_util::sync::CancellationToken;

use super::context::ConversationState;
use super::roles::DecisionRoles;
use super::{EventSink, ModelBinding, advise};
use crate::llm::{ChatRequest, Message, TokenLimit};

/// Leaves room for a model that thinks before it answers.
const MAX_ANSWER_TOKENS: u32 = 512;

/// Unusable answers in a row after which a session stops asking.
const GIVE_UP_AFTER: usize = 3;

/// What a small model gets to read, in estimated tokens.
const SITUATION_TOKENS: usize = 1500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question {
    /// Is this request too hard for the local model alone?
    Difficulty,
    /// Has the work stopped getting anywhere?
    Stuck,
}

impl Question {
    /// The allowed answers, the local one first.
    pub fn answers(self) -> [&'static str; 2] {
        match self {
            Question::Difficulty => ["easy", "hard"],
            Question::Stuck => ["progressing", "stuck"],
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Question::Difficulty => "difficulty",
            Question::Stuck => "progress",
        }
    }

    fn instruction(self) -> &'static str {
        match self {
            Question::Difficulty => {
                "You judge requests made to a coding assistant that runs on a small model. \
                 Decide whether the small model can handle the request alone.\n\n\
                 easy: the steps are clear. Questions about the code, small or mechanical edits, \
                 running commands, a fix whose cause is given.\n\
                 hard: it needs expert judgement before any work starts. Architecture or design \
                 choices, bugs with an unknown or intermittent cause, concurrency, security, \
                 performance, or changes across many parts.\n\n\
                 Reply with one word: easy or hard."
            }
            Question::Stuck => {
                "You watch a coding assistant work. Decide from its recent steps whether it is \
                 getting anywhere.\n\n\
                 progressing: the steps differ and build on each other, or errors are being \
                 resolved one after another.\n\
                 stuck: it repeats itself, meets the same error again and again, or tries things \
                 at random.\n\n\
                 Reply with one word: progressing or stuck."
            }
        }
    }
}

/// Whether the decision model says that help is needed. Shows the decision, and
/// says no whenever there is none.
pub async fn needs_help(
    roles: &DecisionRoles,
    state: &mut ConversationState,
    question: Question,
    sink: &dyn EventSink,
    cancel: &CancellationToken,
) -> bool {
    if state.decision_failures >= GIVE_UP_AFTER || cancel.is_cancelled() {
        return false;
    }
    let binding = match question {
        Question::Difficulty => &roles.difficulty,
        Question::Stuck => &roles.stuck,
    };
    let (name, model) = (question.name(), &binding.model);
    match ask(binding, question, &situation(state, question), roles.timeout, cancel).await {
        Ok(answer) => {
            state.decision_failures = 0;
            sink.reasoning(&format!("[{name}: {answer}, decided by {model}]\n"));
            answer != question.answers()[0]
        }
        // The user ended the turn; that says nothing about the model.
        Err(_) if cancel.is_cancelled() => false,
        Err(error) => {
            state.decision_failures += 1;
            tracing::warn!(%error, model, question = name, "no usable decision");
            sink.reasoning(&format!("[{name}: undecided, no usable answer from {model}]\n"));
            if state.decision_failures >= GIVE_UP_AFTER {
                sink.text(&format!(
                    "\n[decisions are off for this session: {model} gave no usable answer \
                     {GIVE_UP_AFTER} times in a row]\n"
                ));
            }
            false
        }
    }
}

/// What the decision model reads.
fn situation(state: &ConversationState, question: Question) -> String {
    match question {
        Question::Stuck => advise::brief(state, "", SITUATION_TOKENS),
        Question::Difficulty => {
            let text = |message: &Message| message.content.clone().unwrap_or_default();
            let mut messages = state.messages.iter().rev();
            let request = messages.find(|message| message.role == "user").map(text);
            // "Yes, do that" means nothing without what came before it.
            let before = messages.find(|message| {
                message.role == "assistant" && !text(message).trim().is_empty()
            });
            let mut out = String::new();
            if let Some(before) = before {
                out = format!("The assistant's last answer:\n{}\n\n", advise::clip(&text(before), 1000));
            }
            out + "The user's request:\n" + &advise::clip(&request.unwrap_or_default(), 4000)
        }
    }
}

/// Asks `binding` to decide. An error means there is no usable answer.
pub async fn ask(
    binding: &ModelBinding,
    question: Question,
    situation: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<&'static str> {
    let request = ChatRequest {
        model: binding.model.clone(),
        messages: vec![Message::system(question.instruction()), Message::user(situation)],
        tools: Vec::new(),
        stream: false,
        temperature: Some(binding.llm.temperature.unwrap_or(0.0)),
        token_limit: Some(TokenLimit::named(&binding.llm.max_tokens_field, MAX_ANSWER_TOKENS)),
    };
    let turn = tokio::time::timeout(timeout, binding.client.complete_cancellable(&request, cancel))
        .await
        .map_err(|_| anyhow!("no answer within {}s", timeout.as_secs()))??;
    match parse_answer(&turn.content, question.answers()) {
        Some(answer) => Ok(answer),
        None => bail!("unclear answer {:?}", turn.content.chars().take(60).collect::<String>()),
    }
}

/// Accepts a reply that is one of `answers` and nothing else. Case, markup,
/// punctuation and a `<think>` block are ignored; a sentence is not an answer.
fn parse_answer(text: &str, answers: [&'static str; 2]) -> Option<&'static str> {
    let reply = text.rsplit("</think>").next().unwrap_or(text);
    let word = reply.trim_matches(|c: char| !c.is_alphanumeric());
    answers.into_iter().find(|answer| word.eq_ignore_ascii_case(answer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::io::{Read, Write};
    use std::time::Instant;

    #[test]
    fn only_a_single_allowed_word_is_an_answer() {
        let answers = Question::Difficulty.answers();
        for text in ["hard", " Hard.\n", "**hard**", "<think>easy?</think>hard", "\"HARD\""] {
            assert_eq!(parse_answer(text, answers), Some("hard"), "{text}");
        }
        for text in ["it is hard or easy", "", "maybe", "hardly", "<think>hard"] {
            assert_eq!(parse_answer(text, answers), None, "{text}");
        }
    }

    /// A model whose endpoint sends `reply`, or never answers.
    fn model(reply: Option<&'static str>) -> ModelBinding {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let _ = socket.read(&mut [0u8; 8192]);
            match reply {
                Some(text) => {
                    let body = serde_json::json!({
                        "choices": [{ "message": { "role": "assistant", "content": text } }]
                    })
                    .to_string();
                    let _ = write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
                None => std::thread::sleep(Duration::from_secs(30)),
            }
        });
        let mut config = Config::default();
        config.llm.base_url = format!("http://{addr}/v1");
        ModelBinding::resolve(&config, "default/m").unwrap()
    }

    async fn asked(reply: Option<&'static str>, cancel: &CancellationToken) -> Result<&'static str> {
        ask(&model(reply), Question::Stuck, "steps", Duration::from_secs(1), cancel).await
    }

    #[tokio::test]
    async fn returns_the_answer_or_an_error() {
        let cancel = CancellationToken::new();
        assert_eq!(asked(Some("Stuck"), &cancel).await.unwrap(), "stuck");
        assert!(asked(Some("who knows"), &cancel).await.is_err());
    }

    #[tokio::test]
    async fn a_silent_model_is_given_up_on_and_cancelling_does_not_wait() {
        let cancel = CancellationToken::new();
        let started = Instant::now();
        assert!(asked(None, &cancel).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(5));

        cancel.cancel();
        let started = Instant::now();
        assert!(asked(None, &cancel).await.is_err());
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}
