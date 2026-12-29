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

use common::{config_for, update_kinds, Harness, MockOpenAi, StreamStep};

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
