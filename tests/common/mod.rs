//! Test support: a scripted OpenAI-protocol endpoint and a minimal ACP client
//! that drives the real harness binary over stdio.
//!
//! These make the integration suite hermetic: no live model is needed, and the
//! script decides exactly what the endpoint says, so scenarios are
//! deterministic.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- mock LLM --

/// One scripted answer for a streaming request.
#[derive(Debug, Clone)]
pub enum StreamStep {
    /// A plain assistant answer.
    Text(String),
    /// One tool call with complete arguments.
    ToolCall { name: String, arguments: String },
    /// Several tool calls in one assistant message: the batched shape the
    /// system prompt asks for, and one iteration of the turn budget.
    ToolCalls(Vec<MockCall>),
    /// A reasoning trace followed by one tool call, as a thinking model streams
    /// it. The trace is what history trimming has to drop from older messages.
    ThinkingToolCall { think: String, name: String, arguments: String },
    /// A plain answer after a pause.
    Slow(Duration, String),
    /// HTTP 400 with an overflow message, as an endpoint that cannot fit the
    /// prompt would send.
    Overflow,
    /// Any other response: status, extra header lines, and body.
    Raw { status: u16, headers: String, body: String },
}

/// One call inside a batched assistant message.
#[derive(Debug, Clone)]
pub struct MockCall {
    pub name: String,
    pub arguments: String,
}

/// One scripted answer for a non-streaming request (the summariser).
#[derive(Debug, Clone)]
pub enum JsonStep {
    /// An assistant message with this content.
    Text(String),
    /// Response headers at once, but no body for this long.
    Stall(Duration),
}

pub struct MockOpenAi {
    pub addr: String,
    pub requests: Arc<Mutex<Vec<serde_json::Value>>>,
    /// The `Authorization` header of every request, model probes included.
    keys: Arc<Mutex<Vec<Option<String>>>>,
    _models: Arc<Mutex<Vec<String>>>,
    _keep: std::thread::JoinHandle<()>,
}

impl MockOpenAi {
    /// Starts a server on an ephemeral port, bound to loopback.
    pub fn start(stream: Vec<StreamStep>, json: Vec<JsonStep>) -> Self {
        Self::start_with_models(stream, json, Vec::new())
    }

    /// Like [`start`], but the endpoint also answers `GET /models` with the
    /// given model ids, which drives the harness's model detection.
    pub fn start_with_models(
        stream: Vec<StreamStep>,
        json: Vec<JsonStep>,
        models: Vec<String>,
    ) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock endpoint");
        let addr = listener.local_addr().expect("local addr").to_string();
        let stream_script = Arc::new(Mutex::new(VecDeque::from(stream)));
        let json_script = Arc::new(Mutex::new(VecDeque::from(json)));
        let models_script = Arc::new(Mutex::new(models));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let keys = Arc::new(Mutex::new(Vec::new()));

        let thread_stream = stream_script.clone();
        let thread_json = json_script.clone();
        let thread_models = models_script.clone();
        let thread_requests = requests.clone();
        let thread_keys = keys.clone();
        let keep = std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(socket) = socket else { break };
                let stream = thread_stream.clone();
                let json = thread_json.clone();
                let models = thread_models.clone();
                let requests = thread_requests.clone();
                let keys = thread_keys.clone();
                std::thread::spawn(move || {
                    serve_connection(socket, stream, json, models, requests, keys);
                });
            }
        });

        Self { addr, requests, keys, _models: models_script, _keep: keep }
    }

    pub fn base_url(&self) -> String {
        format!("http://{addr}/v1", addr = self.addr)
    }

    /// The `Authorization` headers received since the last call.
    pub fn take_keys(&self) -> Vec<Option<String>> {
        std::mem::take(&mut self.keys.lock().unwrap())
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// The bodies of the requests the harness sent, for assertions.
    pub fn bodies(&self) -> Vec<serde_json::Value> {
        self.requests.lock().unwrap().clone()
    }
}

fn serve_connection(
    mut socket: std::net::TcpStream,
    stream_script: Arc<Mutex<VecDeque<StreamStep>>>,
    json_script: Arc<Mutex<VecDeque<JsonStep>>>,
    models_script: Arc<Mutex<Vec<String>>>,
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
    keys: Arc<Mutex<Vec<Option<String>>>>,
) {
    let Some((head, body)) = read_request(&mut socket) else { return };
    keys.lock().unwrap().push(head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization").then(|| value.trim().to_string())
    }));

    // Model detection probes: `GET <base>/models`, no body.
    if head.starts_with("GET") {
        let models = models_script.lock().unwrap().clone();
        let payload = serde_json::json!({
            "data": models.iter().map(|id| serde_json::json!({ "id": id })).collect::<Vec<_>>(),
        })
        .to_string()
        .into_bytes();
        let head_out = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let _ = socket.write_all(head_out.as_bytes());
        let _ = socket.write_all(&payload);
        let _ = socket.flush();
        return;
    }

    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&body) else { return };
    requests.lock().unwrap().push(parsed.clone());
    let streaming = parsed.get("stream").and_then(serde_json::Value::as_bool).unwrap_or(false);

    if streaming {
        let step = stream_script.lock().unwrap().pop_front();
        let mut extra = String::new();
        let (status, payload) = match step {
            Some(StreamStep::Raw { status, headers, body }) => {
                extra = headers;
                (status, body.into_bytes())
            }
            Some(StreamStep::Text(text)) => (200, sse_text(&text)),
            Some(StreamStep::Slow(pause, text)) => {
                std::thread::sleep(pause);
                (200, sse_text(&text))
            }
            Some(StreamStep::ToolCall { name, arguments }) => (200, sse_tool_call(&name, &arguments)),
            Some(StreamStep::ToolCalls(calls)) => (200, sse_tool_calls(&calls)),
            Some(StreamStep::ThinkingToolCall { think, name, arguments }) => {
                (200, sse_thinking_tool_call(&think, &name, &arguments))
            }
            Some(StreamStep::Overflow) => (400, overflow_body().into_bytes()),
            // A script that ran out is a plain completion: tests that do not
            // care about later answers should not need to script each one.
            None => (200, sse_text("done")),
        };
        let payload = match parsed.pointer("/stream_options/include_usage") {
            Some(serde_json::Value::Bool(true)) if status == 200 => with_usage(payload),
            _ => payload,
        };
        let reason = if status == 200 { "OK" } else { "Bad Request" };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{extra}\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let _ = socket.write_all(head.as_bytes());
        let _ = socket.write_all(&payload);
        let _ = socket.flush();
    } else {
        let step = json_script.lock().unwrap().pop_front();
        let payload = match step {
            Some(JsonStep::Text(text)) => json_completion(&text),
            Some(JsonStep::Stall(time)) => {
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                      Content-Length: 1000\r\n\r\n",
                );
                std::thread::sleep(time);
                return;
            }
            None => json_completion("summary of the handover"),
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        let _ = socket.write_all(head.as_bytes());
        let _ = socket.write_all(&payload);
        let _ = socket.flush();
    }
}

/// Reads one HTTP request: head to the blank line, then the body.
fn read_request(socket: &mut std::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        match socket.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(position) = find_subslice(&buffer, b"\r\n\r\n") {
                    break position;
                }
            }
            Err(_) => return None,
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim().eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    let body_start = head_end + 4;
    while buffer.len() < body_start + content_length {
        match socket.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    }
    Some((head, buffer[body_start..(body_start + content_length).min(buffer.len())].to_vec()))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn sse_frame(delta: serde_json::Value, finish: &str) -> String {
    let choice_json = serde_json::json!({ "delta": delta, "finish_reason": finish, "index": 0 });
    format!("data: {}\n\n", serde_json::json!({ "choices": [choice_json] }))
}

fn sse_text(text: &str) -> Vec<u8> {
    let mut out = sse_frame(serde_json::json!({ "role": "assistant", "content": text }), "");
    out.push_str(&sse_frame(serde_json::json!({}), "stop"));
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}

fn sse_tool_call(name: &str, arguments: &str) -> Vec<u8> {
    let call = serde_json::json!({
        "index": 0,
        "id": "call_mock_1",
        "type": "function",
        "function": { "name": name, "arguments": arguments },
    });
    let mut out = sse_frame(serde_json::json!({ "tool_calls": [call] }), "");
    out.push_str(&sse_frame(serde_json::json!({}), "tool_calls"));
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}

/// A whole batch of calls in a single frame, each with its own index and id.
fn sse_tool_calls(calls: &[MockCall]) -> Vec<u8> {
    let calls = calls
        .iter()
        .enumerate()
        .map(|(index, call)| {
            serde_json::json!({
                "index": index,
                "id": format!("call_mock_{index}"),
                "type": "function",
                "function": { "name": call.name, "arguments": call.arguments },
            })
        })
        .collect::<Vec<_>>();
    let mut out = sse_frame(serde_json::json!({ "tool_calls": calls }), "");
    out.push_str(&sse_frame(serde_json::json!({}), "tool_calls"));
    out.push_str("data: [DONE]\n\n");
    out.into_bytes()
}

/// A reasoning delta, then the same call a plain `sse_tool_call` sends.
fn sse_thinking_tool_call(think: &str, name: &str, arguments: &str) -> Vec<u8> {
    let mut out = sse_frame(serde_json::json!({ "reasoning_content": think }), "");
    out.push_str(&String::from_utf8(sse_tool_call(name, arguments)).expect("utf-8"));
    out.into_bytes()
}

/// Adds the token counts, as endpoints do on request: in a chunk of their own,
/// after the finish reason.
fn with_usage(stream: Vec<u8>) -> Vec<u8> {
    let usage = serde_json::json!({
        "choices": [],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 10,
            "total_tokens": 110,
            "prompt_tokens_details": { "cached_tokens": 40 },
        },
    });
    let done = "data: [DONE]\n\n";
    let stream = String::from_utf8(stream).expect("utf-8");
    stream.replace(done, &format!("data: {usage}\n\n{done}")).into_bytes()
}

fn overflow_body() -> String {
    serde_json::json!({
        "error": {
            "message": "This model's maximum context length is 8192 tokens. \
                        However, your messages resulted in 9000 tokens.",
            "type": "invalid_request_error",
        }
    })
    .to_string()
}

fn json_completion(text: &str) -> Vec<u8> {
    serde_json::json!({
        "choices": [{
            "message": { "role": "assistant", "content": text },
            "finish_reason": "stop",
            "index": 0,
        }]
    })
    .to_string()
    .into_bytes()
}

// ----------------------------------------------------------- harness client --

/// Drives the compiled harness binary as an ACP client would.
pub struct Harness {
    child: Child,
    /// `None` once closed.
    stdin: Option<ChildStdin>,
    events: Receiver<serde_json::Value>,
    next_id: u64,
    pub permissions_answered: usize,
    /// The kind of option chosen when a request is allowed.
    pub allow_kind: &'static str,
    /// Every permission request, as received.
    pub permissions: Vec<serde_json::Value>,
    pub updates: Vec<serde_json::Value>,
    _dir: tempfile::TempDir,
}

#[derive(Debug)]
pub struct Turn {
    /// The `session/prompt` response, once it arrives.
    pub stop_reason: Option<String>,
    /// Assistant text collected from `agent_message_chunk` updates.
    pub text: String,
}

impl Harness {
    /// Spawns the binary with a config that points at `mock`, in a fresh
    /// workspace directory.
    pub fn spawn(_mock: &MockOpenAi, _workspace: &Path, config_toml: &str) -> Self {
        // The key must not reach the programs the harness starts.
        Self::spawn_with(config_toml, |command| {
            command.env("HARNESS_API_KEY", "harness-test-key");
        })
    }

    /// As [`Harness::spawn`], with an environment of the test's own.
    pub fn spawn_with(config_toml: &str, environment: impl FnOnce(&mut Command)) -> Self {
        let dir = tempfile::tempdir().expect("config dir");
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, config_toml).expect("write config");

        let mut command = Command::new(env!("CARGO_BIN_EXE_acp-harness"));
        command
            .env("HARNESS_CONFIG", &config_path)
            .env("HARNESS_LOG", "warn")
            // Never the keys and sessions of whoever runs the tests.
            .env_remove("HARNESS_API_KEY")
            .env("XDG_CONFIG_HOME", dir.path())
            .env("XDG_STATE_HOME", env!("CARGO_TARGET_TMPDIR"))
            .env("XDG_CACHE_HOME", env!("CARGO_TARGET_TMPDIR"));
        environment(&mut command);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn harness");

        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (sender, receiver) = channel::<serde_json::Value>();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                if sender.send(value).is_err() {
                    break;
                }
            }
        });

        Self {
            child,
            stdin: Some(stdin),
            events: receiver,
            next_id: 0,
            permissions_answered: 0,
            allow_kind: "allow_once",
            permissions: Vec::new(),
            updates: Vec::new(),
            // Keep the config file's directory alive as long as the child is.
            _dir: dir,
        }
    }

    fn send_raw(&mut self, value: serde_json::Value) {
        let mut line = value.to_string().into_bytes();
        line.push(b'\n');
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin.write_all(&line).expect("write to harness");
        stdin.flush().expect("flush");
    }

    pub fn request(&mut self, method: &str, params: serde_json::Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send_raw(serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        }));
        id
    }

    /// Ends the harness as a client does: by closing its input, or by SIGTERM.
    pub fn end(&mut self, by_signal: bool) {
        if by_signal {
            // SAFETY: plain system call on a child not yet waited for.
            unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        } else {
            self.stdin = None;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.try_wait().expect("wait for harness").is_none() {
            assert!(Instant::now() < deadline, "the harness did not end");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn notify(&mut self, method: &str, params: serde_json::Value) {
        self.send_raw(serde_json::json!({
            "jsonrpc": "2.0", "method": method, "params": params,
        }));
    }

    /// Drains events until the response for `id` arrives. Answers permission
    /// requests with `allow`. Returns all updates seen along the way.
    pub fn wait_response(&mut self, id: u64, timeout: Duration) -> serde_json::Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.checked_duration_since(Instant::now()).unwrap_or_default();
            match self.events.recv_timeout(remaining.max(Duration::from_millis(1))) {
                Ok(event) => {
                    let method = event.get("method").and_then(serde_json::Value::as_str);
                    let event_id = event.get("id").and_then(serde_json::Value::as_u64);
                    if method == Some("session/request_permission") {
                        self.permissions_answered += 1;
                        self.answer_permission(&event, true);
                        continue;
                    }
                    if let Some(update) = event.get("params").and_then(|p| p.get("update")) {
                        self.updates.push(update.clone());
                    }
                    if method.is_some() {
                        continue;
                    }
                    if event_id == Some(id) {
                        return event;
                    }
                }
                Err(_) => panic!("timed out waiting for the response to request {id}"),
            }
        }
    }

    /// Answers the newest permission request without ending the wait loop:
    /// used by the cancel scenario, which must react mid-turn.
    pub fn answer_permission(&mut self, event: &serde_json::Value, allow: bool) {
        self.permissions.push(event.clone());
        let options = event
            .pointer("/params/options")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let outcome = if allow {
            let chosen = options
                .iter()
                .find(|o| o.get("kind").and_then(serde_json::Value::as_str) == Some(self.allow_kind))
                .or_else(|| options.first())
                .and_then(|o| o.get("optionId").cloned())
                .expect("permission options present");
            serde_json::json!({ "outcome": "selected", "optionId": chosen })
        } else {
            serde_json::json!({ "outcome": "rejected" })
        };
        let id = event.get("id").cloned().expect("permission request id");
        self.send_raw(serde_json::json!({
            "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome },
        }));
    }

    /// initialize, then session/new in `workspace`.
    pub fn start_session(&mut self, workspace: &Path) -> String {
        let response = self.open_session(workspace, serde_json::json!([]));
        response
            .pointer("/result/sessionId")
            .and_then(serde_json::Value::as_str)
            .expect("sessionId in session/new response")
            .to_string()
    }

    /// As [`Harness::start_session`] with MCP servers. Returns the response.
    pub fn open_session(
        &mut self,
        workspace: &Path,
        mcp_servers: serde_json::Value,
    ) -> serde_json::Value {
        let id = self.request(
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": { "fs": { "readTextFile": true, "writeTextFile": true } },
                "clientInfo": { "name": "integration-test", "version": "0.1.0" },
            }),
        );
        let response = self.wait_response(id, Duration::from_secs(30));
        assert!(
            response.get("result").is_some(),
            "initialize failed: {response}"
        );

        let id = self.request(
            "session/new",
            serde_json::json!({ "cwd": workspace, "mcpServers": mcp_servers }),
        );
        self.wait_response(id, Duration::from_secs(30))
    }

    /// Sends a prompt and waits for the turn to end.
    pub fn prompt(&mut self, session: &str, text: &str) -> Turn {
        let id = self.request(
            "session/prompt",
            serde_json::json!({
                "sessionId": session,
                "prompt": [{ "type": "text", "text": text }],
            }),
        );
        // Drain from the point the prompt was sent: earlier updates belong to
        // no turn in particular.
        let from = self.updates.len();
        let response = self.wait_response(id, Duration::from_secs(120));
        let stop_reason = response
            .pointer("/result/stopReason")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let text = self.updates[from..]
            .iter()
            .filter(|u| u.get("sessionUpdate").and_then(serde_json::Value::as_str)
                == Some("agent_message_chunk"))
            .filter_map(|u| u.pointer("/content/text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("");
        Turn { stop_reason, text }
    }

    /// Allows whatever is asked within `time`.
    pub fn answer_pending(&mut self, time: Duration) {
        if let Ok(event) = self.events.recv_timeout(time)
            && event["method"] == "session/request_permission"
        {
            self.answer_permission(&event, true);
        }
    }

    /// Waits for the first update matching `predicate`, without waiting for the
    /// turn to end.
    pub fn wait_update(&mut self, predicate: impl Fn(&serde_json::Value) -> bool, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.checked_duration_since(Instant::now()).unwrap_or_default();
            match self.events.recv_timeout(remaining.max(Duration::from_millis(1))) {
                Ok(event) => {
                    if event.get("method").and_then(serde_json::Value::as_str)
                        == Some("session/request_permission")
                    {
                        self.answer_permission(&event, true);
                        continue;
                    }
                    if let Some(update) = event.pointer("/params/update") {
                        if predicate(update) {
                            self.updates.push(update.clone());
                            return;
                        }
                        self.updates.push(update.clone());
                    }
                }
                Err(_) => panic!("timed out waiting for a matching update"),
            }
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A config that points the harness at the mock endpoint.
pub fn config_for(
    mock: &MockOpenAi,
    keep_recent_messages: usize,
    compact_threshold: f32,
) -> String {
    format!(
        r#"[llm]
base_url = "{base}"
model = "mock-model"

[session]
persist = true

[limits]
context_budget = 100000
keep_recent_messages = {keep}
compact_threshold = {threshold}
max_iterations = 10

[console]
approval = "on_write_or_execute"

[browser]
enabled = false
"#,
        base = mock.base_url(),
        keep = keep_recent_messages,
        threshold = compact_threshold
    )
}

/// Extra convenience: map of update kind to count.
pub fn update_kinds(harness: &Harness) -> HashMap<String, usize> {
    let mut kinds = HashMap::new();
    for update in &harness.updates {
        let kind = update
            .get("sessionUpdate")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?")
            .to_string();
        *kinds.entry(kind).or_insert(0) += 1;
    }
    kinds
}
