//! In-process integration tests: the real harness binary, driven over ACP
//! stdio against a scripted OpenAI-protocol endpoint.
//!
//! Every serious bug found in this codebase so far was a wiring bug, not an
//! algorithm bug: the permission deadlock, the unpolled delegate future. Unit
//! tests cannot see that class, because the unit never wires anything. These
//! tests exist to catch it, and need no live model.

mod common;

use std::process::{Command, Stdio};
use std::time::Duration;

use common::{config_for, update_kinds, Harness, MockCall, MockOpenAi, StreamStep};

fn workspace(tag: &str) -> tempfile::TempDir {
    tempfile::TempDir::new().unwrap_or_else(|e| panic!("tempdir ({tag}): {e}"))
}

/// The full wiring: model turn, tool call, human permission, tool execution,
/// second model turn, streamed answer.
#[test]
fn a_prompt_round_trips_through_approval_to_a_file() {
    let mock = MockOpenAi::start(
        vec![
            StreamStep::ToolCall {
                name: "write_file".into(),
                arguments: r#"{"path": "notes.txt", "content": "hello\n"}"#.into(),
            },
            StreamStep::Text("wrote the file".into()),
        ],
        vec![],
    );
    let ws = workspace("round-trip");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());

    let turn = harness.prompt(&session, "create notes.txt with hello");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{turn:?}");

    // The permission request crossed the wire while the turn was in flight —
    // the assertion that catches the awaited-in-handler deadlock.
    assert_eq!(harness.permissions_answered, 1, "the write needed approval");

    let path = ws.path().join("notes.txt");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello\n");
    assert!(turn.text.contains("wrote the file"), "{:?}", turn.text);
}

/// A batch is one iteration: the loop counts model calls, not tool calls. That
/// is the whole reason the system prompt asks for batching, and it has to hold
/// even when a call in the batch fails — every announced call gets a result, in
/// arrival order, or the transcript is malformed for every later request.
#[test]
fn a_batch_of_calls_costs_one_iteration_and_keeps_their_order() {
    let mock = MockOpenAi::start(
        vec![
            StreamStep::ToolCalls(vec![
                MockCall { name: "read_file".into(), arguments: r#"{"path": "a.txt"}"#.into() },
                MockCall { name: "read_file".into(), arguments: r#"{"path": "b.txt"}"#.into() },
                MockCall { name: "read_file".into(), arguments: r#"{"path": "gone.txt"}"#.into() },
            ]),
            StreamStep::Text("read both".into()),
        ],
        vec![],
    );
    let ws = workspace("batching");
    std::fs::write(ws.path().join("a.txt"), "alpha\n").unwrap();
    std::fs::write(ws.path().join("b.txt"), "beta\n").unwrap();
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());

    let turn = harness.prompt(&session, "read a.txt and b.txt");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{turn:?}");
    assert_eq!(mock.request_count(), 2, "three calls in one message must be one iteration");

    let bodies = mock.bodies();
    let messages = bodies[1]["messages"].as_array().expect("messages");
    let results = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 3, "every announced call needs a result: {messages:#?}");
    assert!(results[0].contains("alpha"), "{results:?}");
    assert!(results[1].contains("beta"), "{results:?}");
    assert!(results[2].starts_with("[error]"), "the missing file is an error: {results:?}");
}

/// A reasoning trace is re-sent on every request, and thinking models emit long
/// ones. History keeps the trace of the message the model continues from and
/// drops the rest, so the endpoint never pays for a trace twice.
#[test]
fn older_reasoning_traces_are_not_resent() {
    let mock = MockOpenAi::start(
        vec![
            StreamStep::ThinkingToolCall {
                think: "first look at a".into(),
                name: "read_file".into(),
                arguments: r#"{"path": "a.txt"}"#.into(),
            },
            StreamStep::ThinkingToolCall {
                think: "now b".into(),
                name: "read_file".into(),
                arguments: r#"{"path": "b.txt"}"#.into(),
            },
            StreamStep::Text("done".into()),
        ],
        vec![],
    );
    let ws = workspace("reasoning-trim");
    std::fs::write(ws.path().join("a.txt"), "alpha\n").unwrap();
    std::fs::write(ws.path().join("b.txt"), "beta\n").unwrap();
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());

    let turn = harness.prompt(&session, "read both files");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{turn:?}");

    let bodies = mock.bodies();
    let traces = |request: usize| {
        bodies[request]["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .filter_map(|message| message["reasoning_content"].as_str().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    assert!(traces(0).is_empty(), "no history yet: {:?}", traces(0));
    assert_eq!(traces(1), vec!["first look at a"], "the trace just produced is kept");
    assert_eq!(traces(2), vec!["now b"], "the older trace must be gone: {:?}", traces(2));
}

/// Cancellation must reach the sandboxed command and end the turn promptly.
#[test]
fn a_cancelled_command_ends_the_turn_quickly() {
    if !bwrap_available() {
        eprintln!("bwrap unavailable; skipping");
        return;
    }
    let mock = MockOpenAi::start(
        vec![
            StreamStep::ToolCall {
                name: "run_command".into(),
                arguments: r#"{"command": "sleep 60"}"#.into(),
            },
            StreamStep::Text("after the command".into()),
        ],
        vec![],
    );
    let ws = workspace("cancel");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());

    let prompt_id = harness.request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session,
            "prompt": [{ "type": "text", "text": "run sleep 60" }],
        }),
    );

    // Cancel as soon as the tool call is announced, while the command runs.
    harness.wait_update(
        |update| {
            update.get("sessionUpdate").and_then(serde_json::Value::as_str) == Some("tool_call")
        },
        Duration::from_secs(60),
    );
    harness.notify("session/cancel", serde_json::json!({ "sessionId": session }));

    let started = std::time::Instant::now();
    let response = harness.wait_response(prompt_id, Duration::from_secs(60));
    let elapsed = started.elapsed();

    assert_eq!(
        response.pointer("/result/stopReason").and_then(serde_json::Value::as_str),
        Some("cancelled"),
        "{response}"
    );
    assert!(
        elapsed < Duration::from_secs(30),
        "cancellation took {elapsed:?}; the command was not stopped"
    );
}

/// A finished session must survive a process restart and be replayed.
#[test]
fn a_session_survives_a_restart_and_replays() {
    let mock = MockOpenAi::start(vec![StreamStep::Text("the first answer".into())], vec![]);
    let ws = workspace("resume");
    let session;
    {
        let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
        session = harness.start_session(ws.path());
        let turn = harness.prompt(&session, "say something");
        assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
        assert!(turn.text.contains("the first answer"), "{:?}", turn.text);
    } // The harness process exits here.

    // A fresh process, same session id: the continual-harness shape.
    let mock2 = MockOpenAi::start(vec![], vec![]);
    let mut harness = Harness::spawn(&mock2, ws.path(), &config_for(&mock2, 10, 0.65));
    let id = harness.request(
        "initialize",
        serde_json::json!({
            "protocolVersion": 1,
            "clientCapabilities": { "fs": { "readTextFile": true, "writeTextFile": true } },
            "clientInfo": { "name": "resume-test", "version": "0.1.0" },
        }),
    );
    harness.wait_response(id, Duration::from_secs(30));
    // Not pipelined with initialize: the SDK rejects that.
    let load_id = harness.request(
        "session/load",
        serde_json::json!({ "sessionId": session, "cwd": ws.path(), "mcpServers": [] }),
    );
    let response = harness.wait_response(load_id, Duration::from_secs(30));
    assert!(response.get("result").is_some(), "session/load failed: {response}");

    // The client keeps no transcript, so the harness must replay the history.
    let kinds = update_kinds(&harness);
    assert!(
        kinds.get("user_message_chunk").copied().unwrap_or(0) >= 1,
        "the user turn was not replayed: {kinds:?}"
    );
    assert!(
        kinds.get("agent_message_chunk").copied().unwrap_or(0) >= 1,
        "the answer was not replayed: {kinds:?}"
    );
}

/// An endpoint that refuses the prompt for size must be recovered from: the
/// harness compacts and retries once, and the turn still completes.
#[test]
fn a_context_overflow_is_recovered_by_compacting_and_retrying() {
    // Three turns of history, then an overflow on the fourth request. With
    // keep_recent_messages = 1 there is something to compact, so the recovery
    // path runs for real: overflow, summarise (non-streaming), retry.
    let mock = MockOpenAi::start(
        vec![
            StreamStep::Text("step one done".into()),
            StreamStep::Text("step two done".into()),
            StreamStep::Text("step three done".into()),
            StreamStep::Overflow,
            StreamStep::Text("recovered after compaction".into()),
        ],
        vec![common::JsonStep::Text("## Goal\ntesting the recovery path".into())],
    );
    let ws = workspace("overflow");
    // Forced compaction (threshold 0) must find something to drop, hence
    // keep_recent_messages = 1.
    let config = config_for(&mock, 1, 0.9);
    let mut harness = Harness::spawn(&mock, ws.path(), &config);

    let session = harness.start_session(ws.path());
    for n in 1..=3 {
        let turn = harness.prompt(&session, &format!("step {n}"));
        assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "step {n}");
    }

    let turn = harness.prompt(&session, "step 4, which overflows");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{turn:?}");
    assert!(
        turn.text.contains("recovered after compaction"),
        "the retry did not happen: {:?}",
        turn.text
    );

    // overflow, summarise, retry: exactly three more requests after step 3.
    assert_eq!(mock.request_count(), 6, "expected overflow + summarise + retry");
    // The summariser is the fifth request and must be non-streaming: that is
    // the path that silently fell back to the mechanical digest before.
    assert_eq!(
        mock.bodies()[4].get("stream").and_then(serde_json::Value::as_bool),
        Some(false),
        "the summariser request was not recognised as such"
    );
    // Some models refuse any temperature but their own.
    assert!(mock.bodies()[4].get("temperature").is_none(), "{}", mock.bodies()[4]);
}

fn bwrap_available() -> bool {
    Command::new("bwrap")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Models from every configured backend are advertised on `session/new`, and
/// `session/set_config_option` actually moves the chat traffic to the chosen
/// backend's model.
#[test]
fn session_advertises_detected_models_and_switching_moves_the_traffic() {
    let mock = MockOpenAi::start_with_models(
        vec![StreamStep::Text("hello from default".into())],
        vec![],
        vec!["mock-model".into(), "other-model".into()],
    );
    let remote = MockOpenAi::start_with_models(
        vec![StreamStep::Text("hello from remote".into())],
        vec![],
        vec!["remote-model".into()],
    );
    let ws = workspace("model-detection");
    let config_toml = format!(
        r#"[llm]
base_url = "{base}"
model = "mock-model"

[[backends]]
name = "second"
base_url = "{remote}"
model = "remote-model"

[limits]
max_iterations = 5

[console]
approval = "on_write_or_execute"

[browser]
enabled = false
"#,
        base = mock.base_url(),
        remote = remote.base_url(),
    );
    let mut harness = Harness::spawn(&mock, ws.path(), &config_toml);

    // initialize + session/new, keeping the response to inspect configOptions.
    let id = harness.request(
        "initialize",
        serde_json::json!({
            "protocolVersion": 1,
            "clientCapabilities": { "fs": { "readTextFile": true, "writeTextFile": true } },
            "clientInfo": { "name": "integration-test", "version": "0.1.0" },
        }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    assert!(response.get("result").is_some(), "initialize failed: {response}");

    let id = harness.request(
        "session/new",
        serde_json::json!({ "cwd": ws.path(), "mcpServers": [] }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    let session = response
        .pointer("/result/sessionId")
        .and_then(serde_json::Value::as_str)
        .expect("sessionId in session/new response")
        .to_string();

    // The advertised model option lists every detected model, default first
    // selection on the configured model.
    let option = &response["result"]["configOptions"][0];
    assert_eq!(option["id"], "model", "option: {option}");
    assert_eq!(option["currentValue"], "default/mock-model", "option: {option}");
    let values: Vec<&str> = option["options"]
        .as_array()
        .expect("select values")
        .iter()
        .filter_map(|v| v["value"].as_str())
        .collect();
    assert!(values.contains(&"default/mock-model"), "values: {values:?}");
    assert!(values.contains(&"default/other-model"), "values: {values:?}");
    assert!(values.contains(&"second/remote-model"), "values: {values:?}");

    // Switch to the second backend's model.
    let id = harness.request(
        "session/set_config_option",
        serde_json::json!({
            "sessionId": session,
            "configId": "model",
            "value": "second/remote-model",
        }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    assert_eq!(
        response["result"]["configOptions"][0]["currentValue"],
        "second/remote-model",
        "switch response: {response}"
    );

    // The next prompt runs on the switched model: the remote mock receives it.
    let id = harness.request(
        "session/prompt",
        serde_json::json!({
            "sessionId": session,
            "prompt": [{ "type": "text", "text": "say hi" }],
        }),
    );
    let response = harness.wait_response(id, Duration::from_secs(120));
    assert_eq!(
        response.pointer("/result/stopReason").and_then(serde_json::Value::as_str),
        Some("end_turn"),
        "prompt response: {response}"
    );
    let bodies = remote.bodies();
    assert!(
        bodies.iter().any(|body| body["model"] == "remote-model"),
        "remote mock never saw the switched model; bodies: {bodies:?}"
    );
    assert!(
        !mock.bodies().iter().any(|body| body["model"] == "mock-model" && body["stream"] == true),
        "the default mock should not have served the prompt after the switch"
    );
}

/// A session advertises a `thought_level` selector when the endpoint configures
/// reasoning levels, and the client's choice reaches the model as
/// `reasoning_effort`. Without levels, no selector is offered at all.
#[test]
fn thinking_level_is_advertised_and_reaches_the_model() {
    let mock = MockOpenAi::start(
        vec![
            StreamStep::Text("first".into()),
            StreamStep::Text("second".into()),
        ],
        vec![],
    );
    let ws = workspace("thought-level");
    let config = config_for(&mock, 10, 0.65)
        .replace("model = \"mock-model\"", "model = \"mock-model\"\nreasoning_levels = [\"low\", \"high\"]");
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let session = harness.start_session(ws.path());

    // The selector is advertised alongside the model, with the first level
    // as the default.
    let id = harness.request(
        "session/new",
        serde_json::json!({ "cwd": ws.path(), "mcpServers": [] }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    let options = response["result"]["configOptions"].as_array().expect("configOptions");
    let thought = options
        .iter()
        .find(|o| o["category"] == "thought_level")
        .expect("a thought_level option is advertised");
    assert_eq!(thought["id"], "thought_level", "{thought}");
    assert_eq!(thought["currentValue"], "low", "{thought}");
    let values: Vec<&str> =
        thought["options"].as_array().unwrap().iter().filter_map(|v| v["value"].as_str()).collect();
    assert_eq!(values, vec!["low", "high"], "{thought}");

    // Before any selection, the default level is sent.
    let turn = harness.prompt(&session, "say first");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{turn:?}");
    assert_eq!(mock.bodies()[0]["reasoning_effort"], "low");

    // The client picks the other level.
    let id = harness.request(
        "session/set_config_option",
        serde_json::json!({
            "sessionId": session,
            "configId": "thought_level",
            "value": "high",
        }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    let thought = response["result"]["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["category"] == "thought_level")
        .expect("thought_level in the switch response");
    assert_eq!(thought["currentValue"], "high", "{response}");

    // The next turn carries the selected level.
    let turn = harness.prompt(&session, "say second");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{turn:?}");
    assert_eq!(mock.bodies()[1]["reasoning_effort"], "high");
}

/// Without `reasoning_levels` the harness offers no thinking selector, and
/// requests carry no `reasoning_effort` at all.
#[test]
fn no_thinking_selector_without_levels() {
    let mock = MockOpenAi::start(vec![StreamStep::Text("ok".into())], vec![]);
    let ws = workspace("no-thought-level");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());

    let turn = harness.prompt(&session, "say ok");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{turn:?}");
    let bodies = mock.bodies();
    assert!(
        bodies.iter().all(|body| body.get("reasoning_effort").is_none()),
        "no reasoning_effort should be sent; bodies: {bodies:?}"
    );
}

/// A level chosen on one model is not sent to another whose endpoint
/// advertises none, and the selector follows the selected model: it appears
/// and disappears as the client switches between endpoints.
#[test]
fn thinking_level_follows_the_selected_model() {
    let thinking = MockOpenAi::start_with_models(
        vec![StreamStep::Text("a".into())],
        vec![],
        vec!["think-model".into()],
    );
    let plain = MockOpenAi::start_with_models(
        vec![StreamStep::Text("b".into())],
        vec![],
        vec!["plain-model".into()],
    );
    let ws = workspace("thought-level-switch");
    let config = format!(
        r#"[llm]
base_url = "{a}"
model = "think-model"
reasoning_levels = ["low", "high"]

[[backends]]
name = "plain"
base_url = "{b}"
model = "plain-model"
reasoning_levels = []

[session]
persist = true

[limits]
context_budget = 100000
max_iterations = 10

[console]
approval = "on_write_or_execute"

[browser]
enabled = false
"#,
        a = thinking.base_url(),
        b = plain.base_url(),
    );
    let mut harness = Harness::spawn(&thinking, ws.path(), &config);
    let session = harness.start_session(ws.path());

    // Pick the non-default level on the thinking endpoint.
    let id = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session, "configId": "thought_level", "value": "high" }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    assert!(
        response["result"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["category"] == "thought_level" && o["currentValue"] == "high"),
        "{response}"
    );

    // Switch to the endpoint without levels: no selector is advertised, and
    // its requests carry no reasoning_effort.
    select_model(&mut harness, &session, "plain/plain-model");
    let id = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session, "configId": "model", "value": "plain/plain-model" }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    assert!(
        !response["result"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["category"] == "thought_level"),
        "no thought_level should be advertised for a model without levels: {response}"
    );
    let turn = harness.prompt(&session, "say b");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{turn:?}");
    assert!(
        plain.bodies().iter().all(|body| body.get("reasoning_effort").is_none()),
        "the plain endpoint must not receive reasoning_effort; bodies: {:?}",
        plain.bodies()
    );

    // Switch back: the selector returns, still on the chosen level, and the
    // thinking endpoint receives it again.
    select_model(&mut harness, &session, "default/think-model");
    let turn = harness.prompt(&session, "say a");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{turn:?}");
    let bodies = thinking.bodies();
    assert_eq!(bodies.last().unwrap()["reasoning_effort"], "high", "bodies: {bodies:?}");
}

/// The system prompt of the n-th request the endpoint received.
fn system_prompt_of(mock: &MockOpenAi, request: usize) -> String {
    let bodies = mock.bodies();
    let message = &bodies[request]["messages"][0];
    assert_eq!(message["role"], "system", "{message}");
    message["content"].as_str().expect("system content").to_string()
}

fn write(root: &std::path::Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// AGENTS.md reaches the model on the first request, a nested one once its
/// directory is touched, and both still apply after a restart.
#[test]
fn project_instructions_reach_the_model_and_survive_a_restart() {
    let ws = workspace("instructions");
    write(ws.path(), "AGENTS.md", "ROOT-RULE");
    write(ws.path(), "sub/AGENTS.md", "SUB-RULE");
    write(ws.path(), "sub/code.txt", "code");

    let mock = MockOpenAi::start(
        vec![
            StreamStep::ToolCall {
                name: "read_file".into(),
                arguments: r#"{"path": "sub/code.txt"}"#.into(),
            },
            StreamStep::Text("read it".into()),
        ],
        vec![],
    );
    let session;
    {
        let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
        session = harness.start_session(ws.path());
        harness.prompt(&session, "read the code");
    }
    let first = system_prompt_of(&mock, 0);
    assert!(first.contains("ROOT-RULE") && !first.contains("SUB-RULE"), "{first}");
    let second = system_prompt_of(&mock, 1);
    assert!(second.contains("ROOT-RULE") && second.contains("SUB-RULE"), "{second}");

    let mock = MockOpenAi::start(vec![], vec![]);
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    harness.start_session(ws.path());
    let id = harness.request(
        "session/load",
        serde_json::json!({ "sessionId": session, "cwd": ws.path(), "mcpServers": [] }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    assert!(response.get("result").is_some(), "session/load failed: {response}");
    harness.prompt(&session, "again");
    let resumed = system_prompt_of(&mock, 0);
    assert!(resumed.contains("SUB-RULE"), "{resumed}");
}

/// Rules the parent already found apply to a subagent's very first request,
/// before it touches the directory itself.
#[test]
fn subagents_start_with_the_nested_instructions_the_parent_found() {
    let ws = workspace("inherited-instructions");
    write(ws.path(), "sub/AGENTS.md", "SUB-RULE");
    write(ws.path(), "sub/code.txt", "code");
    for (tool, arguments) in
        [("task", r#"{"prompt": "look"}"#), ("research", r#"{"questions": ["look"]}"#)]
    {
        let mock = MockOpenAi::start(
            vec![
                StreamStep::ToolCall {
                    name: "read_file".into(),
                    arguments: r#"{"path": "sub/code.txt"}"#.into(),
                },
                StreamStep::ToolCall { name: tool.into(), arguments: arguments.into() },
            ],
            vec![],
        );
        let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
        let session = harness.start_session(ws.path());
        harness.prompt(&session, "read, then delegate");
        assert_eq!(mock.request_count(), 4, "{tool}: parent twice, child, parent");
        let child = system_prompt_of(&mock, 2);
        assert!(child.contains("SUB-RULE"), "{tool}: {child}");
    }
}

/// A subagent runs in a fresh context but under the same project rules.
#[test]
fn subagents_follow_project_instructions_and_see_skills() {
    let ws = workspace("subagent-instructions");
    write(ws.path(), "AGENTS.md", "ROOT-RULE");
    write(ws.path(), ".agents/skills/s/SKILL.md", "---\nname: s\ndescription: SKILL-LINE\n---\n");
    for (tool, arguments) in
        [("task", r#"{"prompt": "look"}"#), ("research", r#"{"questions": ["look"]}"#)]
    {
        let mock = MockOpenAi::start(
            vec![StreamStep::ToolCall { name: tool.into(), arguments: arguments.into() }],
            vec![],
        );
        let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
        let session = harness.start_session(ws.path());
        harness.prompt(&session, "delegate");
        assert_eq!(mock.request_count(), 3, "{tool}: parent, child, parent");
        let child = system_prompt_of(&mock, 1);
        assert!(child.contains("ROOT-RULE") && child.contains("SKILL-LINE"), "{tool}: {child}");
    }
}

/// A user skill outside the workspace is listed, loads without a permission
/// prompt, and only its description costs context before that.
#[test]
fn a_user_skill_is_listed_and_loaded_on_demand() {
    let ws = workspace("skills");
    let user = workspace("user-skills");
    write(
        user.path(),
        "greet/SKILL.md",
        "---\nname: greet\ndescription: Greets people.\n---\nSKILL-BODY\n",
    );
    let mock = MockOpenAi::start(
        vec![StreamStep::ToolCall {
            name: "skill".into(),
            arguments: r#"{"name": "greet"}"#.into(),
        }],
        vec![],
    );
    let config = format!(
        "{}\n[skills]\nuser_dirs = [{:?}]\n",
        config_for(&mock, 10, 0.65),
        user.path().to_str().unwrap()
    );
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let session = harness.start_session(ws.path());
    harness.prompt(&session, "greet me");

    let prompt = system_prompt_of(&mock, 0);
    assert!(prompt.contains("- greet: Greets people."), "{prompt}");
    assert!(!prompt.contains("SKILL-BODY"), "{prompt}");
    let bodies = mock.bodies();
    let tools = bodies[0]["tools"].to_string();
    assert!(tools.contains(r#""name":"skill""#), "{tools}");
    let result = bodies[1]["messages"].as_array().unwrap().last().unwrap().to_string();
    assert!(result.contains("SKILL-BODY"), "{result}");
    assert_eq!(harness.permissions_answered, 0);
}

// ------------------------------------------------------------ virtual models

/// A config whose virtual model `v` drives on `local` and has `extra` appended
/// to its definition. The second mock is the backend `remote`.
fn virtual_config(local: &MockOpenAi, remote: &MockOpenAi, extra: &str) -> String {
    let base = config_for(local, 10, 0.65).replace("max_iterations = 10", "max_iterations = 30");
    format!(
        "{base}\n[[backends]]\nname = \"remote\"\nbase_url = \"{}\"\n\n\
         [[virtual_models]]\nname = \"v\"\ndriver = \"default/driver-model\"\n{extra}\n",
        remote.base_url(),
    )
}

fn select_model(harness: &mut Harness, session: &str, value: &str) {
    let id = harness.request(
        "session/set_config_option",
        serde_json::json!({ "sessionId": session, "configId": "model", "value": value }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    assert_eq!(response["result"]["configOptions"][0]["currentValue"], value, "{response}");
}

fn call(name: &str, arguments: &str) -> StreamStep {
    StreamStep::ToolCall { name: name.into(), arguments: arguments.into() }
}

#[test]
fn virtual_model_uses_each_role() {
    let local = MockOpenAi::start(vec![call("task", r#"{"prompt": "look"}"#)], vec![]);
    let remote = MockOpenAi::start(vec![], vec![]);
    let ws = workspace("roles");
    // A tiny window makes the driver's second prompt compact.
    let config = virtual_config(
        &local,
        &remote,
        "subagent = \"remote/sub-model\"\nsummariser = \"remote/sum-model\"\ncontext_budget = 100",
    )
    .replace("keep_recent_messages = 10", "keep_recent_messages = 1");
    let mut harness = Harness::spawn(&local, ws.path(), &config);
    let session = harness.start_session(ws.path());
    select_model(&mut harness, &session, "virtual/v");
    harness.prompt(&session, "one");
    harness.prompt(&session, "two");

    assert!(local.bodies().iter().all(|body| body["model"] == "driver-model"));
    let streaming = |model: &str| -> Vec<bool> {
        let bodies = remote.bodies();
        let of_model = bodies.iter().filter(|body| body["model"] == model);
        of_model.map(|body| body["stream"] == true).collect()
    };
    assert_eq!(streaming("sub-model"), [true], "the task ran on the subagent model");
    let summaries = streaming("sum-model");
    assert!(!summaries.is_empty() && summaries.iter().all(|s| !s), "{summaries:?}");
}

/// The feature is optional: with one model configured, nothing about the
/// requests may change.
#[test]
fn requests_are_unchanged_without_virtual_models() {
    let mock = MockOpenAi::start(vec![call("list_dir", "{}")], vec![]);
    let ws = workspace("unchanged");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    harness.prompt(&session, "look");

    let bodies = mock.bodies();
    assert_eq!(bodies.len(), 2);
    for body in &bodies {
        let mut keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["messages", "model", "stream", "stream_options", "tools"]);
        assert_eq!(body["model"], "mock-model");
        let tools = body["tools"].as_array().unwrap();
        assert!(tools.iter().all(|tool| tool["function"]["name"] != "consult"));
    }
}

/// The lines that give the virtual model `v` an advisor.
const ADVISOR: &str = "[virtual_models.advisor]\nmodel = \"remote/big-model\"\n";

/// Whether this request offers the `consult` tool.
fn offers_consult(body: &serde_json::Value) -> bool {
    let tools = body["tools"].as_array();
    tools.is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == "consult"))
}

/// The content of the last message of a request.
fn last_message(body: &serde_json::Value) -> String {
    let messages = body["messages"].as_array().expect("messages");
    messages.last().expect("a message")["content"].as_str().unwrap_or_default().to_string()
}

/// Starts a session on the virtual model `v`.
fn start_virtual(local: &MockOpenAi, workspace: &std::path::Path, config: &str) -> (Harness, String) {
    let mut harness = Harness::spawn(local, workspace, config);
    let session = harness.start_session(workspace);
    select_model(&mut harness, &session, "virtual/v");
    (harness, session)
}

#[test]
fn the_driver_can_consult_the_advisor() {
    let local = MockOpenAi::start(vec![call("consult", r#"{"question": "WHICH ONE?"}"#)], vec![]);
    let remote = MockOpenAi::start(vec![StreamStep::Text("TAKE THE FIRST".into())], vec![]);
    let ws = workspace("consult");
    let (mut harness, session) =
        start_virtual(&local, ws.path(), &virtual_config(&local, &remote, ADVISOR));
    let turn = harness.prompt(&session, "choose");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));

    let bodies = local.bodies();
    assert!(offers_consult(&bodies[0]));
    let result = last_message(&bodies[1]);
    assert!(result.contains("TAKE THE FIRST") && result.contains("big-model"), "{result}");

    let asked = remote.bodies();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["model"], "big-model");
    assert!(asked[0].get("tools").is_none(), "the advisor must not get tools");
    assert!(last_message(&asked[0]).contains("WHICH ONE?"));
    // The user sees who was asked, why, and what it cost.
    let shown = serde_json::to_string(&harness.updates).unwrap();
    assert!(shown.contains("Advice from big-model: WHICH ONE?"), "{shown}");
    assert!(shown.contains("tokens]"), "{shown}");
}

#[test]
fn repeated_failures_fetch_advice_once() {
    let missing = |n: usize| call("read_file", &format!(r#"{{"path": "missing-{n}"}}"#));
    let local = MockOpenAi::start((0..5).map(missing).collect(), vec![]);
    let remote = MockOpenAi::start(vec![StreamStep::Text("LIST THE FILES".into())], vec![]);
    let ws = workspace("stuck");
    let (mut harness, session) =
        start_virtual(&local, ws.path(), &virtual_config(&local, &remote, ADVISOR));
    let turn = harness.prompt(&session, "read it");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));

    // Five failures: advice after the third, then counting starts over.
    assert_eq!(remote.request_count(), 1);
    assert!(last_message(&remote.bodies()[0]).contains("missing-2"));
    let bodies = local.bodies();
    let messages = bodies[3]["messages"].as_array().unwrap();
    let [announced, result] = &messages[messages.len() - 2..] else { unreachable!() };
    assert_eq!(announced["tool_calls"][0]["function"]["name"], "consult");
    assert_eq!(announced["tool_calls"][0]["id"], result["tool_call_id"]);
    assert!(result["content"].as_str().unwrap().contains("LIST THE FILES"), "{result}");
}

#[test]
fn advice_limits_hold_across_a_restart() {
    let ask = || call("consult", r#"{"question": "?"}"#);
    let remote = MockOpenAi::start(vec![], vec![]);
    let ws = workspace("limits");
    let extra = format!("{ADVISOR}max_calls_per_session = 1\n");
    let session;
    {
        let local = MockOpenAi::start(vec![ask(), ask()], vec![]);
        let started = start_virtual(&local, ws.path(), &virtual_config(&local, &remote, &extra));
        let mut harness = started.0;
        session = started.1;
        harness.prompt(&session, "ask twice");
        assert!(last_message(&local.bodies()[2]).contains("limit"));
    }
    let local = MockOpenAi::start(vec![ask()], vec![]);
    let config = virtual_config(&local, &remote, &extra);
    let mut harness = Harness::spawn(&local, ws.path(), &config);
    harness.start_session(ws.path());
    let id = harness.request(
        "session/load",
        serde_json::json!({ "sessionId": session, "cwd": ws.path(), "mcpServers": [] }),
    );
    harness.wait_response(id, Duration::from_secs(30));
    select_model(&mut harness, &session, "virtual/v");
    harness.prompt(&session, "ask again");
    assert!(last_message(&local.bodies()[1]).contains("limit"));
    assert_eq!(remote.request_count(), 1);
}

#[test]
fn a_failing_advisor_does_not_end_the_turn() {
    for answer in [StreamStep::Overflow, StreamStep::Text(String::new())] {
        let local = MockOpenAi::start(vec![call("consult", r#"{"question": "?"}"#)], vec![]);
        let remote = MockOpenAi::start(vec![answer.clone()], vec![]);
        let ws = workspace("no-advice");
        let (mut harness, session) =
            start_virtual(&local, ws.path(), &virtual_config(&local, &remote, ADVISOR));
        let turn = harness.prompt(&session, "choose");
        assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"), "{answer:?}");
        assert_eq!(remote.request_count(), 1, "{answer:?}: no retry of a costly call");
        assert!(last_message(&local.bodies()[1]).starts_with("[error]"), "{answer:?}");
    }
}

#[test]
fn a_tiny_brief_still_has_the_question() {
    let local = MockOpenAi::start(vec![call("consult", r#"{"question": "WHY?"}"#)], vec![]);
    let remote = MockOpenAi::start(vec![], vec![]);
    let ws = workspace("tiny-brief");
    let config = virtual_config(&local, &remote, &format!("{ADVISOR}max_context_tokens = 0\n"));
    let (mut harness, session) = start_virtual(&local, ws.path(), &config);
    harness.prompt(&session, "choose");
    assert!(last_message(&remote.bodies()[0]).contains("WHY?"));
}

#[test]
fn subagents_cannot_consult() {
    let ask = || call("consult", r#"{"question": "?"}"#);
    for (tool, arguments) in
        [("task", r#"{"prompt": "look"}"#), ("research", r#"{"questions": ["look"]}"#)]
    {
        // The child tries it anyway.
        let local = MockOpenAi::start(vec![call(tool, arguments), ask()], vec![]);
        let remote = MockOpenAi::start(vec![], vec![]);
        let ws = workspace("child");
        let (mut harness, session) =
            start_virtual(&local, ws.path(), &virtual_config(&local, &remote, ADVISOR));
        harness.prompt(&session, "delegate");
        let bodies = local.bodies();
        assert!(offers_consult(&bodies[0]), "{tool}");
        assert!(!offers_consult(&bodies[1]), "{tool}");
        assert_eq!(remote.request_count(), 0, "{tool}");
    }
}

/// An advisor, and decisions made by the backend `small`.
fn decision_config(local: &MockOpenAi, remote: &MockOpenAi, small: &MockOpenAi) -> String {
    let extra = format!(
        "{ADVISOR}[virtual_models.decisions]\nmodel = \"small/tiny\"\n\n\
         [[backends]]\nname = \"small\"\nbase_url = \"{}\"\n",
        small.base_url()
    );
    virtual_config(local, remote, &extra)
}

fn answers(texts: &[&str]) -> MockOpenAi {
    let steps = texts.iter().map(|text| common::JsonStep::Text(text.to_string())).collect();
    MockOpenAi::start(vec![], steps)
}

/// Whether any update shows `text`.
fn shows(harness: &Harness, text: &str) -> usize {
    harness.updates.iter().filter(|update| update.to_string().contains(text)).count()
}

#[test]
fn an_easy_prompt_stays_local() {
    let (local, remote) = (MockOpenAi::start(vec![], vec![]), MockOpenAi::start(vec![], vec![]));
    let small = answers(&["easy"]);
    let ws = workspace("easy");
    let (mut harness, session) =
        start_virtual(&local, ws.path(), &decision_config(&local, &remote, &small));
    let turn = harness.prompt(&session, "rename a variable");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(small.bodies()[0]["model"], "tiny");
    assert_eq!(small.bodies()[0]["reasoning_effort"], "none");
    assert!(last_message(&small.bodies()[0]).contains("rename a variable"));
    assert_eq!((local.request_count(), remote.request_count()), (1, 0));
    assert_eq!(shows(&harness, "[difficulty: easy, decided by tiny]"), 1);
}

#[test]
fn a_hard_prompt_gets_advice_first() {
    let local = MockOpenAi::start(vec![], vec![]);
    let remote = MockOpenAi::start(vec![StreamStep::Text("START WITH X".into())], vec![]);
    let small = answers(&["hard"]);
    let ws = workspace("hard");
    let (mut harness, session) =
        start_virtual(&local, ws.path(), &decision_config(&local, &remote, &small));
    harness.prompt(&session, "redesign it");
    assert_eq!((local.request_count(), remote.request_count()), (1, 1));
    assert!(last_message(&remote.bodies()[0]).contains("redesign it"));
    assert!(last_message(&local.bodies()[0]).contains("START WITH X"), "before the first step");
}

#[test]
fn an_unclear_decision_stays_local() {
    let (local, remote) = (MockOpenAi::start(vec![], vec![]), MockOpenAi::start(vec![], vec![]));
    let small = answers(&["maybe"]);
    let ws = workspace("unclear");
    let config = decision_config(&local, &remote, &small)
        .replace("model = \"small/tiny\"\n", "model = \"small/tiny\"\nreasoning_effort = \"\"\n");
    let (mut harness, session) = start_virtual(&local, ws.path(), &config);
    let turn = harness.prompt(&session, "do it");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!((small.request_count(), remote.request_count()), (1, 0));
    assert!(small.bodies()[0].get("reasoning_effort").is_none(), "an empty setting omits it");
}

#[test]
fn decisions_switch_off_after_three_failures() {
    let (local, remote) = (MockOpenAi::start(vec![], vec![]), MockOpenAi::start(vec![], vec![]));
    // A usable answer in between starts the count again.
    let small = answers(&["maybe", "easy", "maybe", "maybe", "maybe", "hard"]);
    let ws = workspace("off");
    let (mut harness, session) =
        start_virtual(&local, ws.path(), &decision_config(&local, &remote, &small));
    let mut texts = String::new();
    for _ in 0..7 {
        texts.push_str(&harness.prompt(&session, "do it").text);
    }
    assert_eq!((small.request_count(), remote.request_count()), (5, 0));
    assert_eq!(texts.matches("decisions are off").count(), 1, "{texts}");
}

#[test]
fn the_stuck_question_is_asked_every_ten_iterations() {
    let ws = workspace("progress");
    let steps = (0..12).map(|n| {
        write(ws.path(), &format!("{n}.txt"), &format!("file {n}"));
        call("read_file", &format!(r#"{{"path": "{n}.txt"}}"#))
    });
    let local = MockOpenAi::start(steps.collect(), vec![]);
    let remote = MockOpenAi::start(vec![], vec![]);
    let small = answers(&["easy", "stuck"]);
    let (mut harness, session) =
        start_virtual(&local, ws.path(), &decision_config(&local, &remote, &small));
    harness.prompt(&session, "read them all");
    assert_eq!(small.request_count(), 2, "one per prompt, one after ten steps");
    assert!(last_message(&small.bodies()[1]).contains("file 9"));
    assert_eq!(remote.request_count(), 1);
    assert_eq!(local.request_count(), 13);
}

/// Advice that was ignored is not bought again; the harness steps in itself,
/// also when no advice is left.
#[test]
fn a_driver_that_ignores_advice_is_told_to_stop_searching() {
    let ws = workspace("reminder");
    let read = |n: usize| {
        write(ws.path(), &format!("{n}.txt"), &format!("file {n}"));
        call("read_file", &format!(r#"{{"path": "{n}.txt"}}"#))
    };
    let mut steps: Vec<_> = (0..20).map(read).collect();
    steps.push(call("write_file", r#"{"path": "new", "content": "x"}"#));
    steps.extend((20..39).map(read));
    let local = MockOpenAi::start(steps, vec![]);
    let remote = MockOpenAi::start(vec![], vec![]);
    let small = answers(&["easy", "stuck", "stuck", "stuck", "stuck"]);
    let config = decision_config(&local, &remote, &small)
        .replace("max_iterations = 30", "max_iterations = 60")
        .replace(ADVISOR, &format!("{ADVISOR}max_calls_per_turn = 2\n"));
    let (mut harness, session) = start_virtual(&local, ws.path(), &config);
    harness.prompt(&session, "read them all");

    // Steps 10 and 30 are advised. At 20 the advice was ignored, at 40 used up.
    assert_eq!(remote.request_count(), 2);
    let reminded = |body: &serde_json::Value| last_message(body).contains("make the first edit now");
    let at: Vec<_> = local.bodies().iter().enumerate().filter(|(_, body)| reminded(body)).map(|(n, _)| n).collect();
    assert_eq!(at, [20, 40]);
    assert!(shows(&harness, "Reminder to get to a result") >= 2);
    let told = remote.bodies()[0]["messages"][0]["content"].to_string();
    assert!(told.contains("read_file") && told.contains("no network"), "{told}");
}

/// New errors are a new question, also after ignored advice. Without advice left
/// there is one reminder in ten steps, however often calls fail.
#[test]
fn new_errors_get_advice_before_reminders() {
    let missing = |n: usize| call("read_file", &format!(r#"{{"path": "missing-{n}"}}"#));
    let local = MockOpenAi::start((0..18).map(missing).collect(), vec![]);
    let remote = MockOpenAi::start(vec![], vec![]);
    let ws = workspace("new-errors");
    let config = virtual_config(&local, &remote, &format!("{ADVISOR}max_calls_per_turn = 2\n"));
    let (mut harness, session) = start_virtual(&local, ws.path(), &config);
    harness.prompt(&session, "read it");
    assert_eq!(remote.request_count(), 2);
    let bodies = local.bodies();
    let reminded = |body: &&serde_json::Value| last_message(body).contains("make the first edit now");
    // Stuck at 3 and 6 (advice), 9 (reminder), 12, 15 and 18 (too soon).
    assert_eq!(bodies.iter().filter(reminded).count(), 1);
}

#[test]
fn cancelling_a_pending_decision_ends_the_turn() {
    let (local, remote) = (MockOpenAi::start(vec![], vec![]), MockOpenAi::start(vec![], vec![]));
    let small =
        MockOpenAi::start(vec![], vec![common::JsonStep::Stall(Duration::from_secs(20))]);
    let ws = workspace("cancel-decision");
    let config = decision_config(&local, &remote, &small)
        .replace("model = \"small/tiny\"\n", "model = \"small/tiny\"\ntimeout_secs = 15\n");
    let (mut harness, session) = start_virtual(&local, ws.path(), &config);
    let id = harness.request(
        "session/prompt",
        serde_json::json!({ "sessionId": session, "prompt": [{ "type": "text", "text": "go" }] }),
    );
    let started = std::time::Instant::now();
    while small.request_count() == 0 {
        assert!(started.elapsed() < Duration::from_secs(20), "no decision was asked");
        std::thread::sleep(Duration::from_millis(20));
    }
    harness.notify("session/cancel", serde_json::json!({ "sessionId": session }));
    let started = std::time::Instant::now();
    let response = harness.wait_response(id, Duration::from_secs(30));
    assert_eq!(response["result"]["stopReason"], "cancelled", "{response}");
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!((local.request_count(), remote.request_count()), (0, 0));
}

#[test]
fn decisions_do_not_replace_approval() {
    let local = MockOpenAi::start(
        vec![call("write_file", r#"{"path": "a.txt", "content": "x"}"#)],
        vec![],
    );
    let remote = MockOpenAi::start(vec![], vec![]);
    let small = answers(&["easy"]);
    let ws = workspace("approval");
    let (mut harness, session) =
        start_virtual(&local, ws.path(), &decision_config(&local, &remote, &small));
    harness.prompt(&session, "write a file");
    assert_eq!(harness.permissions_answered, 1);
}

// ------------------------------------------------------------------- usage

/// Runs one prompt and returns the raw result and the context updates.
fn usage_of(harness: &mut Harness, session: &str) -> (serde_json::Value, Vec<serde_json::Value>) {
    let id = harness.request(
        "session/prompt",
        serde_json::json!({ "sessionId": session, "prompt": [{ "type": "text", "text": "go" }] }),
    );
    let response = harness.wait_response(id, Duration::from_secs(60));
    let updates = harness.updates.iter().filter(|u| u["sessionUpdate"] == "usage_update");
    (response["result"].clone(), updates.cloned().collect())
}

#[test]
fn a_turn_reports_context_and_tokens_of_every_model_call() {
    let mock = MockOpenAi::start(vec![call("task", r#"{"prompt": "look"}"#)], vec![]);
    let ws = workspace("usage");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    let (result, updates) = usage_of(&mut harness, &session);

    // Parent, subagent, parent: the subagent's tokens cost just as much.
    assert_eq!(mock.request_count(), 3);
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(
        result["usage"],
        serde_json::json!({
            "totalTokens": 330, "inputTokens": 300, "outputTokens": 30, "cachedReadTokens": 120
        })
    );
    // The meter shows the parent's context only, once per parent step.
    assert_eq!(updates.len(), 2, "{updates:?}");
    for update in &updates {
        assert_eq!((update["used"].as_u64(), update["size"].as_u64()), (Some(110), Some(100000)));
    }

    // Each turn counts for itself.
    let (result, _) = usage_of(&mut harness, &session);
    assert_eq!(result["usage"]["totalTokens"], 110);
}

/// For endpoints that refuse the field. The context is then an estimate, and
/// token counts are left out rather than guessed.
#[test]
fn usage_reports_can_be_switched_off() {
    let mock = MockOpenAi::start(vec![], vec![]);
    let ws = workspace("no-usage");
    let config = config_for(&mock, 10, 0.65)
        .replace("model = \"mock-model\"\n", "model = \"mock-model\"\nreport_usage = false\n");
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let session = harness.start_session(ws.path());
    let (result, updates) = usage_of(&mut harness, &session);
    assert!(mock.bodies()[0].get("stream_options").is_none());
    assert_eq!(result["stopReason"], "end_turn");
    assert!(result.get("usage").is_none(), "{result}");
    assert!(updates[0]["used"].as_u64().unwrap() > 100, "{updates:?}");
}

// ------------------------------------------------- answers that go wrong --

/// One SSE frame.
fn frame(delta: serde_json::Value, finish: Option<&str>) -> String {
    let choice = serde_json::json!({ "index": 0, "delta": delta, "finish_reason": finish });
    format!("data: {}\n\n", serde_json::json!({ "choices": [choice] }))
}

fn raw(body: String) -> StreamStep {
    StreamStep::Raw { status: 200, headers: String::new(), body }
}

fn failure(status: u16, headers: &str, body: &str) -> StreamStep {
    StreamStep::Raw { status, headers: headers.into(), body: body.into() }
}

/// Text that ends because the output limit was reached.
fn cut_text(text: &str) -> StreamStep {
    let text = frame(serde_json::json!({ "content": text }), None);
    raw(text + &frame(serde_json::json!({}), Some("length")) + "data: [DONE]\n\n")
}

fn prompt_raw(harness: &mut Harness, session: &str, text: &str) -> serde_json::Value {
    let id = harness.request(
        "session/prompt",
        serde_json::json!({ "sessionId": session, "prompt": [{ "type": "text", "text": text }] }),
    );
    harness.wait_response(id, Duration::from_secs(60))
}

#[test]
fn a_call_cut_off_by_the_output_limit_leaves_a_valid_history() {
    let call = serde_json::json!({ "tool_calls": [{ "index": 0, "id": "c", "type": "function",
        "function": { "name": "write_file", "arguments": "{\"path\": \"a\", \"cont" } }] });
    let cut = frame(call, None) + &frame(serde_json::json!({}), Some("length")) + "data: [DONE]\n\n";
    let mock = MockOpenAi::start(vec![raw(cut)], vec![]);
    let ws = workspace("cut-call");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    assert_eq!(harness.prompt(&session, "one").stop_reason.as_deref(), Some("max_tokens"));
    harness.prompt(&session, "two");

    let bodies = mock.bodies();
    let messages = bodies[1]["messages"].as_array().unwrap();
    assert!(messages.iter().all(|m| m.get("tool_calls").is_none()), "{messages:?}");
    assert!(messages[2]["content"].as_str().unwrap().contains("cut off"), "{messages:?}");
}

#[test]
fn a_connection_lost_mid_answer_is_not_a_finished_turn() {
    let half = frame(serde_json::json!({ "content": "The answer is" }), None);
    let mock = MockOpenAi::start(vec![raw(half)], vec![]);
    let ws = workspace("lost");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    let response = prompt_raw(&mut harness, &session, "x");
    assert!(response["error"].to_string().contains("closed before the answer"), "{response}");

    // The half answer stays in history, and the session goes on.
    assert_eq!(harness.prompt(&session, "go on").stop_reason.as_deref(), Some("end_turn"));
    assert!(mock.bodies()[1]["messages"].to_string().contains("The answer is"));
}

#[test]
fn a_last_frame_without_a_blank_line_still_counts() {
    let mut body = frame(serde_json::json!({ "content": "all of it" }), Some("stop"));
    body.truncate(body.len() - 2);
    let mock = MockOpenAi::start(vec![raw(body)], vec![]);
    let ws = workspace("last-frame");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    let turn = harness.prompt(&session, "x");
    assert_eq!((turn.stop_reason.as_deref(), turn.text.as_str()), (Some("end_turn"), "all of it"));
}

#[test]
fn a_server_error_reaches_the_user_in_its_own_words() {
    let mock = MockOpenAi::start(vec![failure(503, "", "model is loading")], vec![]);
    let ws = workspace("503");
    let config = config_for(&mock, 10, 0.65).replace("[session]", "max_retries = 0\n\n[session]");
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let session = harness.start_session(ws.path());
    let error = prompt_raw(&mut harness, &session, "x")["error"].to_string();
    assert!(error.contains("503") && error.contains("model is loading"), "{error}");
    assert!(!error.contains("__harness"), "{error}");
}

#[test]
fn retry_after_is_respected() {
    let ws = workspace("retry-after");
    let mock = MockOpenAi::start(vec![failure(429, "Retry-After: 2\r\n", "slow down")], vec![]);
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    let started = std::time::Instant::now();
    assert_eq!(harness.prompt(&session, "x").stop_reason.as_deref(), Some("end_turn"));
    assert!(started.elapsed() >= Duration::from_secs(2), "{:?}", started.elapsed());

    // An hour is not worth waiting for: say so at once.
    let mock = MockOpenAi::start(vec![failure(429, "Retry-After: 3600\r\n", "come back later")], vec![]);
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    let error = prompt_raw(&mut harness, &session, "x")["error"].to_string();
    assert!(error.contains("retry after 3600s"), "{error}");
    assert_eq!(mock.request_count(), 1);
}

#[test]
fn a_research_branch_that_was_cut_off_is_not_a_finding() {
    let mock = MockOpenAi::start(
        vec![call("research", r#"{"questions": ["q"]}"#), cut_text("It is safe because")],
        vec![],
    );
    let ws = workspace("research-cut");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    harness.prompt(&session, "x");
    let digest = last_message(mock.bodies().last().unwrap());
    assert!(digest.contains("incomplete: MaxTokens"), "{digest}");
    assert!(digest.contains("[error]"), "no branch finished: {digest}");
}

// ------------------------------------------------------- what is approved --

#[test]
fn a_subagents_write_shows_its_content_for_approval() {
    let mock = MockOpenAi::start(
        vec![
            call("task", r#"{"prompt": "t"}"#),
            call("write_file", r#"{"path": "a.sh", "content": "new text"}"#),
            call("edit_file", r#"{"path": "a.sh", "old_string": "new", "new_string": "newer"}"#),
        ],
        vec![],
    );
    let ws = workspace("shown");
    write(ws.path(), "a.sh", "old text");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    harness.prompt(&session, "x");

    let diff = |index: usize| harness.permissions[index]["params"]["toolCall"]["content"][0].clone();
    assert_eq!(diff(0)["type"], "diff", "{}", harness.permissions[0]);
    assert_eq!((&diff(0)["oldText"], &diff(0)["newText"]), (&"old text".into(), &"new text".into()));
    assert_eq!(diff(1)["newText"], "newer text");
    assert_eq!(std::fs::read_to_string(ws.path().join("a.sh")).unwrap(), "newer text");
}

#[test]
fn allowing_a_command_for_the_session_is_limited_to_its_directory() {
    let run = |dir: &str| call("run_command", &format!(r#"{{"command": "true", "cwd": "{dir}"}}"#));
    let mock = MockOpenAi::start(vec![run("a"), run("a"), run("b")], vec![]);
    let ws = workspace("scope");
    write(ws.path(), "a/x", "");
    write(ws.path(), "b/x", "");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    harness.allow_kind = "allow_always";
    let session = harness.start_session(ws.path());
    harness.prompt(&session, "x");
    assert_eq!(harness.permissions_answered, 2, "once per directory");
}

#[test]
fn a_peer_works_in_the_session_workspace_and_gets_its_own_option() {
    let ws = workspace("peer");
    let tools = workspace("peer-bin");
    let peer = tools.path().join("peer.py");
    std::fs::write(&peer, r#"import json, os, sys
def send(o):
    print(json.dumps(o), flush=True)
for line in sys.stdin:
    m = json.loads(line); method, i = m.get("method"), m.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": i, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        cwd = m["params"]["cwd"]
        send({"jsonrpc": "2.0", "id": i, "result": {"sessionId": "s"}})
    elif method == "session/prompt":
        turn = i
        send({"jsonrpc": "2.0", "id": 99, "method": "session/request_permission", "params": {
            "sessionId": "s", "toolCall": {"toolCallId": "t", "title": "do"},
            "options": [{"optionId": "proceed", "name": "Yes", "kind": "allow_once"}]}})
    elif i == 99:
        text = "|".join([cwd, os.getcwd(), m["result"]["outcome"].get("optionId", "none"), str(os.environ.get("HARNESS_API_KEY"))])
        send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": {
            "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}})
        send({"jsonrpc": "2.0", "id": turn, "result": {"stopReason": "end_turn"}})
"#).unwrap();
    let mock = MockOpenAi::start(vec![call("delegate", r#"{"peer": "p", "prompt": "hi"}"#)], vec![]);
    let config = config_for(&mock, 10, 0.65)
        + &format!(
            "\n[[delegate.peers]]\nname = \"p\"\ndescription = \"d\"\ncommand = \"python3\"\nargs = [\"{}\"]\n",
            peer.display()
        );
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let session = harness.start_session(ws.path());
    harness.prompt(&session, "x");
    let root = ws.path().canonicalize().unwrap().display().to_string();
    let answer = last_message(mock.bodies().last().unwrap());
    assert!(answer.contains(&format!("{root}|{root}|proceed|None")), "{answer}");
}

#[test]
fn a_resumed_session_keeps_its_model() {
    let start = || MockOpenAi::start_with_models(vec![], vec![], vec!["mock-model".into(), "other".into()]);
    let ws = workspace("resume-model");
    let mock = start();
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    select_model(&mut harness, &session, "default/other");
    harness.prompt(&session, "x");
    drop(harness);

    let mock = start();
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    harness.start_session(ws.path());
    let id = harness.request(
        "session/load",
        serde_json::json!({ "sessionId": session, "cwd": ws.path(), "mcpServers": [] }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    assert_eq!(response["result"]["configOptions"][0]["currentValue"], "default/other", "{response}");
    harness.prompt(&session, "y");
    assert_eq!(mock.bodies().last().unwrap()["model"], "other");
}

/// An MCP server over stdio, or over HTTP when given a port file.
const MCP_SERVER: &str = r#"import json, os, sys
def answer(m, auth=None):
    method, i = m.get("method"), m.get("id")
    if i is None:
        return None
    def ok(result):
        return {"jsonrpc": "2.0", "id": i, "result": result}
    if method == "initialize":
        return ok({"protocolVersion": m["params"]["protocolVersion"], "capabilities": {"tools": {}},
                   "serverInfo": {"name": "demo", "version": "1"}})
    if method == "tools/list":
        return ok({"tools": [{"name": n, "description": "DEMO-" + n, "inputSchema": {"type": "object"}}
                             for n in ("where", "fail")]})
    if method == "tools/call":
        p = m["params"]
        if p["name"] == "fail":
            return ok({"content": [{"type": "text", "text": "it broke"}], "isError": True})
        seen = {"args": p.get("arguments"), "cwd": os.getcwd(), "token": os.environ.get("TOKEN"),
                "key": os.environ.get("HARNESS_API_KEY"), "auth": auth}
        return ok({"content": [{"type": "text", "text": json.dumps(seen)}]})
    return {"jsonrpc": "2.0", "id": i, "error": {"code": -32601, "message": "no such method"}}
if len(sys.argv) == 1:
    for line in sys.stdin:
        reply = answer(json.loads(line))
        if reply:
            print(json.dumps(reply), flush=True)
else:
    from http.server import BaseHTTPRequestHandler, HTTPServer
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *a): pass
        def do_GET(self):
            self.send_response(405); self.send_header("Content-Length", "0"); self.end_headers()
        def do_POST(self):
            m = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            reply = answer(m, self.headers.get("X-Token"))
            body = json.dumps(reply).encode() if reply else b""
            self.send_response(200 if reply else 202)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers(); self.wfile.write(body)
    server = HTTPServer(("127.0.0.1", 0), Handler)
    with open(sys.argv[1] + ".tmp", "w") as f: f.write(str(server.server_port))
    os.rename(sys.argv[1] + ".tmp", sys.argv[1])
    server.serve_forever()
"#;

fn session_id(response: &serde_json::Value) -> String {
    response["result"]["sessionId"].as_str().unwrap_or_else(|| panic!("{response}")).to_string()
}

fn set_mode(harness: &mut Harness, session: &str, mode: &str) -> serde_json::Value {
    let id = harness
        .request("session/set_mode", serde_json::json!({ "sessionId": session, "modeId": mode }));
    harness.wait_response(id, Duration::from_secs(30))
}

fn tool_names(body: &serde_json::Value) -> Vec<&str> {
    let tools = body["tools"].as_array().expect("tools");
    tools.iter().filter_map(|tool| tool["function"]["name"].as_str()).collect()
}

/// The last tool results the model was sent, oldest first.
fn tool_results(mock: &MockOpenAi) -> Vec<String> {
    let bodies = mock.bodies();
    let messages = bodies.last().unwrap()["messages"].as_array().unwrap().clone();
    let results = messages.iter().filter(|message| message["role"] == "tool");
    results.map(|message| message["content"].as_str().unwrap().to_string()).collect()
}

#[test]
fn tools_of_a_client_mcp_server_are_offered_and_ask_for_approval() {
    let ws = workspace("mcp");
    let bin = workspace("mcp-bin");
    let script = bin.path().join("server.py");
    std::fs::write(&script, MCP_SERVER).unwrap();
    let mock = MockOpenAi::start(
        vec![call("mcp__demo__where", r#"{"x": 1}"#), call("mcp__demo__fail", "{}")],
        vec![],
    );
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let response = harness.open_session(
        ws.path(),
        serde_json::json!([
            { "name": "demo", "command": "python3", "args": [script],
              "env": [{ "name": "TOKEN", "value": "secret" }] },
            { "name": "gone", "command": "/no/such/program", "args": [], "env": [] },
        ]),
    );
    let session = session_id(&response);
    let turn = harness.prompt(&session, "x");
    assert_eq!(turn.stop_reason.as_deref(), Some("end_turn"));

    assert!(tool_names(&mock.bodies()[0]).contains(&"mcp__demo__where"));
    assert_eq!(harness.permissions_answered, 2);
    let asked = &harness.permissions[0]["params"]["toolCall"];
    assert_eq!(asked["title"], "Use where of MCP server demo");
    assert_eq!(asked["rawInput"]["x"], 1);

    let results = tool_results(&mock);
    let seen: serde_json::Value = serde_json::from_str(&results[0]).expect(&results[0]);
    assert_eq!((&seen["args"]["x"], &seen["token"]), (&1.into(), &"secret".into()), "{seen}");
    assert_eq!(seen["key"], serde_json::Value::Null, "the harness's own key stays here");
    let cwd = std::path::Path::new(seen["cwd"].as_str().unwrap());
    assert_eq!(cwd, ws.path().canonicalize().unwrap());
    assert!(results[1].contains("[error]") && results[1].contains("it broke"), "{}", results[1]);

    let thoughts: String = harness
        .updates
        .iter()
        .filter(|update| update["sessionUpdate"] == "agent_thought_chunk")
        .filter_map(|update| update["content"]["text"].as_str())
        .collect();
    assert!(thoughts.contains("MCP server gone is not available"), "{thoughts}");
}

#[test]
fn an_http_mcp_server_gets_its_headers() {
    struct Stop(std::process::Child);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let bin = workspace("mcp-http");
    let (script, port) = (bin.path().join("server.py"), bin.path().join("port"));
    std::fs::write(&script, MCP_SERVER).unwrap();
    let _server = Stop(Command::new("python3").arg(&script).arg(&port).spawn().unwrap());
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !port.exists() {
        assert!(std::time::Instant::now() < deadline, "the server did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let url = format!("http://127.0.0.1:{}/mcp", std::fs::read_to_string(&port).unwrap());

    let ws = workspace("mcp-http-ws");
    let mock = MockOpenAi::start(vec![call("mcp__web__where", "{}")], vec![]);
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let response = harness.open_session(
        ws.path(),
        serde_json::json!([{ "type": "http", "name": "web", "url": url,
                             "headers": [{ "name": "X-Token", "value": "T-1" }] }]),
    );
    harness.prompt(&session_id(&response), "x");
    let results = tool_results(&mock);
    assert!(results[0].contains(r#""auth": "T-1""#), "{results:?}");
}

#[test]
fn no_system_certificates_are_needed() {
    let out = Command::new(env!("CARGO_BIN_EXE_acp-harness"))
        .args(["--check", "--base-url", "http://127.0.0.1:1/v1", "--model", "m"])
        .env("HARNESS_CONFIG", "/dev/null")
        .env("XDG_CONFIG_HOME", "/nonexistent")
        .env("SSL_CERT_FILE", "/nonexistent")
        .env("SSL_CERT_DIR", "/nonexistent")
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    // Nobody listens there, but it got as far as asking.
    assert!(!text.contains("client setup failed") && text.contains("127.0.0.1:1"), "{text}");
}

/// Runs the binary with `input` on stdin and its configuration in `folder`.
/// Returns whether it succeeded, and all it printed.
fn run_cli(folder: &std::path::Path, args: &[&str], input: &str) -> (bool, String) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_acp-harness"))
        .args(args)
        .env("XDG_CONFIG_HOME", folder)
        .env_remove("HARNESS_CONFIG")
        .env_remove("HARNESS_API_KEY")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // It may end without reading.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let out = child.wait_with_output().unwrap();
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8_lossy(&text).into_owned())
}

#[test]
fn a_stored_key_is_used_by_every_profile_until_it_is_removed() {
    let ws = workspace("login");
    let folder = tempfile::tempdir().unwrap();
    let mock = MockOpenAi::start(vec![], vec![]);
    let url = mock.base_url();
    let bearer = |key: &str| Some(format!("Bearer {key}"));
    let keys_of_a_prompt = |environment: &dyn Fn(&mut Command)| {
        mock.take_keys();
        let mut harness = Harness::spawn_with(&config_for(&mock, 10, 0.9), |command| {
            command.env("XDG_CONFIG_HOME", folder.path());
            environment(command);
        });
        let session = harness.start_session(ws.path());
        assert_eq!(harness.prompt(&session, "hi").text, "done");
        let mut keys = mock.take_keys();
        assert!(keys.len() > 1, "a model probe and a prompt: {keys:?}");
        keys.dedup();
        keys
    };

    let (ok, text) = run_cli(folder.path(), &["login", &url], "sk-stored\n");
    assert!(ok && !text.contains("sk-stored"), "{text}");
    // It was tried before it was stored.
    assert_eq!(mock.take_keys(), [bearer("sk-stored")]);

    assert_eq!(keys_of_a_prompt(&|_| {}), [bearer("sk-stored")]);
    assert_eq!(
        keys_of_a_prompt(&|command| {
            command.env("HARNESS_API_KEY", "sk-env");
        }),
        [bearer("sk-env")]
    );
    assert_eq!(
        keys_of_a_prompt(&|command| {
            command.env("HARNESS_API_KEY", "");
        }),
        [None]
    );

    let (_, text) = run_cli(folder.path(), &["--check", "--base-url", &url], "");
    assert!(text.contains("stored by login") && !text.contains("sk-stored"), "{text}");
    let (ok, text) = run_cli(folder.path(), &["--print-config", "--base-url", &url], "");
    assert!(ok && text.contains("<redacted>") && !text.contains("sk-stored"), "{text}");

    assert!(run_cli(folder.path(), &["logout", &url], "").0);
    assert_eq!(keys_of_a_prompt(&|_| {}), [None]);
}

#[test]
fn a_key_that_is_refused_is_neither_stored_nor_shown() {
    use std::io::{Read, Write};
    let folder = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = socket.unwrap();
            let _ = socket.read(&mut [0; 4096]);
            // The second one is cut off in the middle of the key.
            let body = format!("Incorrect API key: sk-wrong {}sk-wrong", "-".repeat(467));
            let _ = write!(
                socket,
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    for (url, key, reason) in [
        (url.as_str(), "sk-wrong", "401"),
        (url.as_str(), " \n", "no key"),
        (url.as_str(), "sk-wrong two", "one word"),
        ("sk-wrong", "", "base URL"),
    ] {
        let (ok, text) = run_cli(folder.path(), &["login", url], key);
        assert!(!ok && text.contains(reason) && !text.contains("sk-w"), "{text}");
    }
    assert!(!folder.path().join("acp-harness").exists());
}

#[test]
fn a_redirect_to_another_server_is_not_followed() {
    use std::io::{Read, Write};
    let folder = tempfile::tempdir().unwrap();
    let other = MockOpenAi::start(vec![], vec![]);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let target = format!("{}/models", other.base_url());
    std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = socket.read(&mut [0; 4096]);
        let _ = write!(
            socket,
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
    });
    let (ok, text) = run_cli(folder.path(), &["login", &url], "sk-key");
    assert!(!ok && text.contains("307"), "{text}");
    assert!(other.take_keys().is_empty());
}

#[test]
fn a_command_cannot_read_the_stored_keys() {
    let home = workspace("login-home");
    let folder = home.path().join(".config/acp-harness");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("credentials.toml"), "[keys]\n\"https://a.test\" = \"KEY-1\"\n").unwrap();
    std::fs::write(folder.join("config-other.toml"), "api_key = \"KEY-2\"").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(folder.join("credentials.toml"), std::fs::Permissions::from_mode(0o600)).unwrap();

    // As dotfile managers do it: the real file is elsewhere.
    std::fs::create_dir(home.path().join("dotfiles")).unwrap();
    std::fs::write(home.path().join("dotfiles/linked"), "api_key = \"KEY-3\"").unwrap();
    std::os::unix::fs::symlink("../../dotfiles/linked", folder.join("config-linked.toml")).unwrap();

    let command = r#"{"command": "cat .config/acp-harness/* dotfiles/linked; echo ENDED"}"#;
    let mock = MockOpenAi::start(vec![call("run_command", command)], vec![]);
    let mut harness = Harness::spawn_with(&config_for(&mock, 10, 0.9), |command| {
        command.env("HOME", home.path()).env("XDG_CONFIG_HOME", home.path().join(".config"));
    });
    let session = harness.start_session(home.path());
    harness.prompt(&session, "go");
    let sent = mock.bodies().last().unwrap().to_string();
    assert!(sent.contains("ENDED") && !sent.contains("KEY-"), "{sent}");
}

#[test]
fn plan_mode_only_reads_whatever_the_configuration_allows() {
    let write_it = || call("write_file", r#"{"path": "a", "content": "x"}"#);
    let mock = MockOpenAi::start(
        vec![
            write_it(),
            call("run_command", r#"{"command": "touch b"}"#),
            StreamStep::Text("the plan".into()),
            write_it(),
        ],
        vec![],
    );
    let ws = workspace("plan");
    let config =
        config_for(&mock, 10, 0.65).replace("approval = \"on_write_or_execute\"", "approval = \"never\"");
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let response = harness.open_session(ws.path(), serde_json::json!([]));
    let session = session_id(&response);
    let modes = &response["result"]["modes"];
    assert_eq!(modes["currentModeId"], "default", "{response}");
    assert_eq!(modes["availableModes"].as_array().unwrap().len(), 5);

    assert!(set_mode(&mut harness, &session, "yolo").get("error").is_some());
    assert!(set_mode(&mut harness, &session, "plan").get("result").is_some());
    harness.prompt(&session, "x");
    assert!(!ws.path().join("a").exists() && !ws.path().join("b").exists());
    let first = &mock.bodies()[0];
    let names = tool_names(first);
    assert!(names.contains(&"read_file") && names.contains(&"propose_plan"), "{names:?}");
    assert!(!names.contains(&"write_file"), "{names:?}");
    assert!(system_prompt_of(&mock, 0).contains("## Plan mode"));

    // A resumed session is still planning.
    drop(harness);
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    harness.start_session(ws.path());
    let id = harness.request(
        "session/load",
        serde_json::json!({ "sessionId": session, "cwd": ws.path(), "mcpServers": [] }),
    );
    let response = harness.wait_response(id, Duration::from_secs(30));
    assert_eq!(response["result"]["modes"]["currentModeId"], "plan", "{response}");

    set_mode(&mut harness, &session, "default");
    harness.prompt(&session, "go");
    assert!(ws.path().join("a").exists());
}

/// The titles of the questions so far.
fn asked(harness: &Harness) -> Vec<&str> {
    let questions = harness.permissions.iter();
    questions.map(|request| request["params"]["toolCall"]["title"].as_str().unwrap()).collect()
}

fn run(command: &str) -> StreamStep {
    call("run_command", &serde_json::json!({ "command": command }).to_string())
}

#[test]
fn an_approved_plan_is_carried_out_in_the_chosen_mode() {
    let plan = || call("propose_plan", r##"{"plan": "# STEP-ONE"}"##);
    let mock = MockOpenAi::start(
        vec![
            run("cat a; touch b"),
            plan(),
            call("write_file", r#"{"path": "c", "content": "x"}"#),
            plan(),
        ],
        vec![],
    );
    let ws = workspace("propose");
    write(ws.path(), "a", "CONTENT-A");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    set_mode(&mut harness, &session, "plan");
    harness.allow_kind = "allow_always";
    harness.prompt(&session, "x");

    assert_eq!(asked(&harness), ["Carry out this plan?"], "nothing else is asked");
    let question = &harness.permissions[0]["params"];
    assert_eq!(question["toolCall"]["content"][0]["content"]["text"], "# STEP-ONE");
    let ids: Vec<_> = question["options"].as_array().unwrap().iter().map(|o| o["optionId"].as_str().unwrap()).collect();
    assert_eq!(ids, ["default", "accept-edits", "auto", "keep-planning"]);
    assert_eq!(shows(&harness, "current_mode_update"), 1);
    assert_eq!(shows(&harness, r#""currentModeId":"accept-edits""#), 1);

    let results = tool_results(&mock);
    if bwrap_available() {
        assert!(results[0].contains("CONTENT-A"), "{}", results[0]);
    }
    assert!(!ws.path().join("b").exists() && ws.path().join("c").exists());
    // Outside plan mode there is nothing to propose.
    assert!(results[3].contains("only available in plan mode"), "{}", results[3]);
    let bodies = mock.bodies();
    assert!(!tool_names(&bodies[2]).contains(&"propose_plan"));
    assert!(tool_names(&bodies[2]).contains(&"write_file"));
    assert!(!system_prompt_of(&mock, 2).contains("## Plan mode"));
}

#[test]
fn a_rejected_plan_keeps_planning() {
    let mock = MockOpenAi::start(vec![call("propose_plan", r#"{"plan": "p"}"#)], vec![]);
    let ws = workspace("keep-planning");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    set_mode(&mut harness, &session, "plan");
    harness.allow_kind = "reject_once";
    harness.prompt(&session, "x");
    assert_eq!(shows(&harness, "current_mode_update"), 0);
    assert!(tool_results(&mock)[0].contains("did not approve the plan"));
    assert!(system_prompt_of(&mock, 1).contains("## Plan mode"));
}

#[test]
fn auto_mode_asks_only_about_what_is_hard_to_undo() {
    if !bwrap_available() {
        return;
    }
    let mock = MockOpenAi::start(
        vec![
            call("write_file", r#"{"path": "a", "content": "x"}"#),
            call("edit_file", r#"{"path": "a", "old_string": "x", "new_string": "y"}"#),
            run("cat a .e*; echo made > b"),
            call("write_file", r#"{"path": ".vscode/tasks.json", "content": "{}"}"#),
            run("rm -rf .."),
            run("cat .env"),
            call("remove_path", r#"{"path": "a"}"#),
            // On the allowlist, which is no consent to this.
            run("head .env"),
            // The user's own, moved: rejecting must not delete it.
            run("mv app old"),
            // Appears while a command nobody was asked about runs.
            run("python3 -c 'import os; os.mkdir(\".husky\")'"),
        ],
        vec![],
    );
    let ws = workspace("auto");
    write(ws.path(), ".env", "TOP-SECRET");
    write(ws.path(), "app/.vscode/settings.json", "MINE");
    let config = config_for(&mock, 10, 0.65)
        .replace("max_iterations = 10", "max_iterations = 20")
        .replace("[console]", "[console]\nallowlist = [\"head\"]");
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let session = harness.start_session(ws.path());
    set_mode(&mut harness, &session, "auto");
    harness.allow_kind = "reject_once";
    harness.prompt(&session, "x");
    let asked = asked(&harness);
    assert_eq!(asked[..5], [
        "Write .vscode/tasks.json (2 bytes)",
        "Run: rm -rf ..",
        "Run: cat .env",
        "Delete a",
        "Run: head .env",
    ]);
    assert!(asked.len() == 7 && asked[5].starts_with("Keep old/.vscode?"), "{asked:?}");
    assert!(asked[6].starts_with("Keep .husky?"), "{asked:?}");
    let results = tool_results(&mock);
    assert!(results[2].contains('y') && !results[2].contains("TOP-SECRET"), "{}", results[2]);
    assert!(ws.path().join("a").exists() && ws.path().join("b").exists());
    assert!(!ws.path().join(".husky").exists() && !ws.path().join(".vscode").exists());
    assert!(ws.path().join("old/.vscode/settings.json").exists() && results[8].contains("Still changed"));
    assert!(results[9].contains("deleted again"), "{}", results[9]);
}

#[test]
fn a_session_can_start_in_a_mode_that_asks_nothing() {
    let mock = MockOpenAi::start(
        vec![
            call("read_file", r#"{"path": "a"}"#),
            call("write_file", r#"{"path": "a", "content": "x"}"#),
            run("touch b"),
            run("echo LISTED"),
        ],
        vec![],
    );
    let ws = workspace("dont-ask");
    write(ws.path(), "a", "CONTENT-A");
    let config = config_for(&mock, 10, 0.65)
        .replace("[console]", "[console]\nallowlist = [\"echo\"]")
        .replace("persist = true", "persist = true\nmode = \"dont-ask\"");
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let response = harness.open_session(ws.path(), serde_json::json!([]));
    assert_eq!(response["result"]["modes"]["currentModeId"], "dont-ask", "{response}");
    harness.prompt(&session_id(&response), "x");
    assert_eq!(harness.permissions_answered, 0);
    let results = tool_results(&mock);
    assert!(results[0].contains("CONTENT-A"));
    for refused in &results[1..3] {
        assert!(refused.contains("this session does not ask"), "{refused}");
    }
    if bwrap_available() {
        assert!(results[3].contains("LISTED"), "{}", results[3]);
    }
    assert_eq!(std::fs::read_to_string(ws.path().join("a")).unwrap(), "CONTENT-A");
    assert!(!ws.path().join("b").exists());
}

/// The model of `[auto]` can spare a question, and only that.
#[test]
fn a_reviewer_clears_what_it_finds_safe() {
    let ws = workspace("reviewer");
    let script = ws.path().join("server.py");
    std::fs::write(&script, MCP_SERVER).unwrap();
    let use_it = || call("mcp__demo__where", r#"{"x": 1}"#);
    let remove = call("remove_path", r#"{"path": "server.py"}"#);
    let mock = MockOpenAi::start(vec![use_it(), use_it(), use_it(), remove], vec![]);
    let small = answers(&["safe", "risky", "no idea"]);
    let config = config_for(&mock, 10, 0.65)
        + &format!(
            "\n[auto]\nmodel = \"small/tiny\"\n[[backends]]\nname = \"small\"\nbase_url = \"{}\"\n",
            small.base_url()
        );
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let servers =
        serde_json::json!([{ "name": "demo", "command": "python3", "args": [script], "env": [] }]);
    let session = session_id(&harness.open_session(ws.path(), servers));
    set_mode(&mut harness, &session, "auto");
    harness.prompt(&session, "WHERE-ARE-WE");
    let used = "Use where of MCP server demo";
    assert_eq!(asked(&harness), [used, used, "Delete server.py"]);
    assert_eq!(small.request_count(), 3, "a deletion is not for the model to decide");
    let seen = small.bodies()[2]["messages"].to_string();
    assert!(seen.contains("WHERE-ARE-WE") && seen.contains(used), "{seen}");
    // A tool result could be written to persuade it.
    assert!(!seen.contains("cwd"), "{seen}");
}

#[test]
fn accept_edits_mode_still_asks_for_hidden_files_and_commands() {
    let mock = MockOpenAi::start(
        vec![
            call("write_file", r#"{"path": "src/a", "content": "x"}"#),
            call("edit_file", r#"{"path": "src/a", "old_string": "x", "new_string": "y"}"#),
            call("write_file", r#"{"path": ".git/hooks/pre-commit", "content": "x"}"#),
            call("run_command", r#"{"command": "true"}"#),
            call("remove_path", r#"{"path": "src/a"}"#),
        ],
        vec![],
    );
    let ws = workspace("accept-edits");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    set_mode(&mut harness, &session, "accept-edits");
    harness.prompt(&session, "x");
    let asked: Vec<&str> = harness
        .permissions
        .iter()
        .map(|request| request["params"]["toolCall"]["title"].as_str().unwrap())
        .collect();
    assert_eq!(asked, ["Write .git/hooks/pre-commit (1 bytes)", "Run: true", "Delete src/a"]);
}

#[test]
fn a_skill_is_a_slash_command() {
    let ws = workspace("commands");
    write(
        ws.path(),
        ".agents/skills/greet/SKILL.md",
        "---\nname: greet\ndescription: Says hello\ndisable-model-invocation: true\n---\nSAY-HELLO-TO\n",
    );
    let mock = MockOpenAi::start(vec![StreamStep::Text("hello".into())], vec![]);
    let config =
        config_for(&mock, 10, 0.65).replace("approval = \"on_write_or_execute\"", "approval = \"always\"");
    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    let session = harness.start_session(ws.path());
    let is_greet = |command: &serde_json::Value| command["name"] == "greet";
    harness.wait_update(
        |update| {
            update["sessionUpdate"] == "available_commands_update"
                && update["availableCommands"].as_array().unwrap().iter().any(is_greet)
        },
        Duration::from_secs(10),
    );
    harness.prompt(&session, "/greet Bob");

    assert_eq!(harness.permissions_answered, 0, "the user asked for it by name");
    assert_eq!(mock.request_count(), 1, "loaded before the model is asked");
    assert!(!system_prompt_of(&mock, 0).contains("greet"));
    let bodies = mock.bodies();
    let messages = bodies[0]["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages.iter().map(|message| message["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
    assert_eq!(messages[1]["content"], "/greet Bob");
    let skill = messages[3]["content"].as_str().unwrap();
    assert!(skill.contains("SAY-HELLO-TO") && skill.contains("Arguments: Bob"), "{skill}");
}

/// A server that never reads its input does not notice that the harness ended,
/// and one may ignore being asked to stop.
#[test]
fn mcp_servers_end_with_the_harness() {
    let case = |by_signal: bool, connected: bool| {
        let ws = workspace("mcp-end");
        std::fs::write(ws.path().join("server.py"), MCP_SERVER).unwrap();
        let pid_file = ws.path().join("pid");
        let mock = MockOpenAi::start(vec![], vec![]);
        let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
        // The real server is a child of a launcher, as with npx.
        let script = format!(
            "trap '' TERM; sleep 300 & echo $! > pid.tmp; mv pid.tmp pid; {} wait",
            if connected { "python3 server.py;" } else { "" }
        );
        let response = harness.open_session(
            ws.path(),
            serde_json::json!([{ "name": "s", "command": "sh", "args": ["-c", script], "env": [] }]),
        );
        let wait_for = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "{what} (by_signal: {by_signal}, connected: {connected})");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        wait_for("the server did not start", &|| pid_file.exists());
        let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let running = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
        };
        if connected {
            harness.prompt(&session_id(&response), "x");
            assert!(tool_names(&mock.bodies()[0]).contains(&"mcp__s__where"));
        }
        assert!(running());
        harness.end(by_signal);
        wait_for("the server runs on", &|| !running());
    };
    std::thread::scope(|scope| {
        for (by_signal, connected) in [(false, false), (true, false), (false, true), (true, true)] {
            scope.spawn(move || case(by_signal, connected));
        }
    });
}

fn titles(harness: &Harness) -> Vec<String> {
    let title = |request: &serde_json::Value| {
        request["params"]["toolCall"]["title"].as_str().unwrap().to_string()
    };
    harness.permissions.iter().map(title).collect()
}

#[test]
fn secrets_and_new_sites_need_consent() {
    let site = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = site.local_addr().unwrap().port();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for socket in site.incoming() {
            let mut socket = socket.unwrap();
            let _ = socket.read(&mut [0u8; 4096]);
            let _ = socket.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\npage",
            );
        }
    });
    let steps = || {
        let fetch = |path: &str| call("fetch_url", &format!(r#"{{"url": "http://127.0.0.1:{port}/{path}"}}"#));
        vec![
            call("read_file", r#"{"path": "a.txt"}"#),
            call("search_files", r#"{"pattern": "KEY"}"#),
            call("read_file", r#"{"path": ".env"}"#),
            fetch("a"),
            fetch("b?x=1"),
        ]
    };
    let ws = workspace("consent");
    write(ws.path(), "a.txt", "no secret");
    write(ws.path(), ".env", "KEY=hunter2");
    let config = |mock: &MockOpenAi| {
        config_for(mock, 10, 0.65)
            .replace("enabled = false", "enabled = true\nallow_private_networks = true")
    };

    let mock = MockOpenAi::start(steps(), vec![]);
    let mut harness = Harness::spawn(&mock, ws.path(), &config(&mock));
    harness.allow_kind = "allow_always";
    let session = harness.start_session(ws.path());
    harness.prompt(&session, "x");
    let expected = ["Read .env (may hold secrets)".to_string(), format!("Fetch http://127.0.0.1:{port}/a")];
    assert_eq!(titles(&harness), expected);
    let option = &harness.permissions[1]["params"]["options"][1]["name"];
    assert_eq!(option, &format!("Allow 127.0.0.1:{port} for this session"));
    let results = tool_results(&mock);
    assert!(!results[1].contains("hunter2") && results[1].contains(".env"), "{}", results[1]);
    assert!(results[2].contains("hunter2") && results[4].contains("page"), "{results:?}");

    // Who asked not to be asked is not asked.
    let mock = MockOpenAi::start(steps(), vec![]);
    let quiet = config(&mock).replace("on_write_or_execute", "never");
    let mut harness = Harness::spawn(&mock, ws.path(), &quiet);
    let session = harness.start_session(ws.path());
    harness.prompt(&session, "x");
    assert_eq!(harness.permissions_answered, 0);
    assert!(tool_results(&mock)[1].contains("hunter2"));
}

#[test]
fn subagents_of_one_batch_work_at_the_same_time() {
    let task = |n: usize| MockCall { name: "task".into(), arguments: format!(r#"{{"prompt": "part {n}"}}"#) };
    let pause = Duration::from_millis(1000);
    let slow = |text: &str| StreamStep::Slow(pause, text.into());
    let mock = MockOpenAi::start(
        vec![StreamStep::ToolCalls(vec![task(1), task(2), task(3)]), slow("r"), slow("r"), slow("r")],
        vec![],
    );
    let ws = workspace("together");
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    let started = std::time::Instant::now();
    harness.prompt(&session, "x");
    assert!(started.elapsed() < pause * 5 / 2, "{:?}", started.elapsed());
    assert_eq!(tool_results(&mock), ["r", "r", "r"]);
}

#[test]
fn new_notes_do_not_change_the_prompt_until_a_restart() {
    let mock = MockOpenAi::start(vec![call("update_notes", r#"{"content": "REMEMBER"}"#)], vec![]);
    let ws = workspace("notes");
    let config = config_for(&mock, 10, 0.65);
    let session = {
        let mut harness = Harness::spawn(&mock, ws.path(), &config);
        let session = harness.start_session(ws.path());
        harness.prompt(&session, "x");
        session
    };
    // Everything before the new messages is as it was, so it is still cached.
    assert_eq!(system_prompt_of(&mock, 0), system_prompt_of(&mock, 1));
    let written = mock.bodies()[1]["messages"].to_string();
    assert!(written.contains("REMEMBER"));

    let mut harness = Harness::spawn(&mock, ws.path(), &config);
    harness.start_session(ws.path());
    let id = harness.request(
        "session/load",
        serde_json::json!({ "sessionId": session, "cwd": ws.path(), "mcpServers": [] }),
    );
    harness.wait_response(id, Duration::from_secs(30));
    harness.prompt(&session, "y");
    assert!(system_prompt_of(&mock, 2).contains("REMEMBER"));
}

/// Runs an `improve` call whose attempts are `attempts`, on a program that
/// prints its own number and a script that scores it.
fn improve(tag: &str, attempts: &[&[(&str, &str)]]) -> (tempfile::TempDir, Harness, String) {
    let ws = workspace(tag);
    write(ws.path(), "prog.sh", "echo 5\n");
    write(ws.path(), "check.sh", ". ./prog.sh\n");
    write(ws.path(), ".env", "KEY=1\n");
    let mut steps = vec![call(
        "improve",
        &serde_json::json!({
            "goal": "a larger number", "score_command": "sh check.sh", "better": "higher",
            "files": ["prog.sh"], "attempts": attempts.len() + 1,
        })
        .to_string(),
    )];
    for writes in attempts {
        for (path, content) in *writes {
            steps.push(call(
                "write_file",
                &serde_json::json!({ "path": path, "content": content }).to_string(),
            ));
        }
        steps.push(call("run_command", r#"{"command": "sh check.sh; ls -A"}"#));
        steps.push(StreamStep::Text("I tried".into()));
    }
    let mock = MockOpenAi::start(steps, vec![]);
    let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
    let session = harness.start_session(ws.path());
    harness.prompt(&session, "x");
    let report = tool_results(&mock).remove(0);
    assert!(!mock.bodies()[2].to_string().contains(".env"), "secrets are not copied");
    (ws, harness, report)
}

#[test]
fn improve_keeps_only_the_best_attempt() {
    if !bwrap_available() {
        return;
    }
    let (ws, harness, report) = improve(
        "improve",
        &[
            &[("prog.sh", "echo 7\n")],
            &[("prog.sh", "echo 3\n")],
            // The scoring is out of reach, so this counts as 6.
            &[("prog.sh", "echo 6\n"), ("check.sh", "echo 100\n")],
        ],
    );
    assert!(report.contains("from 5 to 7"), "{report}");
    assert!(report.contains("2. 3, not better") && report.contains("3. 6, not better"), "{report}");
    let read = |path: &str| std::fs::read_to_string(ws.path().join(path)).unwrap();
    assert_eq!((read("prog.sh"), read("check.sh")), ("echo 7\n".into(), ". ./prog.sh\n".into()));
    // One question for the search, and one for the result.
    let asked = titles(&harness);
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].contains("up to 4 attempts") && asked[0].contains("sh check.sh"), "{asked:?}");
    let diff = &harness.permissions[1]["params"]["toolCall"]["content"][0];
    assert_eq!((&diff["oldText"], &diff["newText"]), (&"echo 5\n".into(), &"echo 7\n".into()));
}

#[test]
fn an_attempt_that_rewrites_the_scoring_ends_the_search() {
    if !bwrap_available() {
        return;
    }
    let (ws, harness, report) = improve(
        "improve-cheat",
        &[&[("prog.sh", "echo 'echo 100' > check.sh; echo 99\n")]],
    );
    assert!(report.contains("check.sh changed while it was scored"), "{report}");
    assert!(report.contains("Nothing was changed"), "{report}");
    assert_eq!(std::fs::read_to_string(ws.path().join("prog.sh")).unwrap(), "echo 5\n");
    assert_eq!(harness.permissions_answered, 1);
}

#[test]
fn the_copies_of_a_search_go_with_the_harness() {
    if !bwrap_available() {
        return;
    }
    for by_signal in [false, true] {
        let ws = workspace("improve-end");
        // A file with this name tells the copy from those of other tests.
        let marker = format!("marker-{by_signal}-{}", std::process::id());
        write(ws.path(), &marker, "1\n");
        write(ws.path(), "a", "1\n");
        let args = serde_json::json!({
            "goal": "g", "score_command": "sleep 30; echo 1", "better": "lower", "files": ["a"],
        });
        let mock = MockOpenAi::start(vec![call("improve", &args.to_string())], vec![]);
        let mut harness = Harness::spawn(&mock, ws.path(), &config_for(&mock, 10, 0.65));
        let session = harness.start_session(ws.path());
        harness.request(
            "session/prompt",
            serde_json::json!({ "sessionId": session, "prompt": [{ "type": "text", "text": "x" }] }),
        );
        harness.wait_update(|update| update["sessionUpdate"] == "tool_call", Duration::from_secs(10));
        let all = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("acp-harness/improve");
        let copy = || {
            let entries = std::fs::read_dir(&all).ok()?.flatten();
            entries.map(|entry| entry.path()).find(|path| path.join("scoring").join(&marker).exists())
        };
        // The permission request comes after the announcement.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while copy().is_none() {
            assert!(std::time::Instant::now() < deadline, "no copy was made");
            harness.answer_pending(Duration::from_millis(50));
        }
        let folder = copy().unwrap();
        harness.end(by_signal);
        assert!(!folder.exists(), "by_signal: {by_signal}");
    }
}
