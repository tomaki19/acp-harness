//! Agent Client Protocol server.
//!
//! Maps ACP onto the harness: `session/prompt` drives a turn, streamed output
//! becomes `session/update` notifications, and tool approval becomes
//! `session/request_permission`.
//!
//! The adapter is the only place that knows about ACP. The agent, tools, and
//! policy below it are protocol-agnostic, which is what lets the same loop be
//! driven from a test without a client.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use agent_client_protocol::JsonRpcRequest;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AgentCapabilities, AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate,
    CancelNotification, ConfigOptionUpdate, ContentBlock, ContentChunk, CurrentModeUpdate, Diff,
    InitializeRequest, InitializeResponse, LoadSessionRequest, LoadSessionResponse,
    McpCapabilities, McpServer, MessageId,
    NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionId, PermissionOptionKind, PromptCapabilities, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, SelectedPermissionOutcome,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    SessionConfigSelectOptions, SessionConfigOptionValue, SessionId, SessionModeState,
    SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse, StopReason, TextContent, ToolCallContent, ToolCallId,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind, ToolCallStatus, UnstructuredCommandInput,
    UsageUpdate,
};
use agent_client_protocol::v1::Responder;
use agent_client_protocol::{Agent, Client, Result as AcpResult, Stdio};
use async_trait::async_trait;
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::agent::context::ConversationState;
use crate::agent::models::ModelCatalog;
use crate::agent::skills::SkillCatalog;
use crate::agent::{Agent as HarnessAgent, EventSink, StopReason as HarnessStop, ToolCallView, ToolCategory};
use crate::config::Config;
use crate::mcp::McpTools;
use crate::policy::{Action, ModeCell, SessionMode, Workspace};
use crate::llm::Usage;
use crate::tools::{ApprovalRequest, Approver, Decision, PlanAnswer, ToolOutcome, ToolRegistry};

/// One ACP session.
struct Session {
    id: SessionId,
    workspace: Workspace,
    /// Held for the duration of a turn. Taken with `try_lock` in the request
    /// handler so a second prompt is rejected immediately instead of queuing
    /// behind a turn that may run for minutes.
    turn: Arc<Mutex<()>>,
    state: Mutex<ConversationState>,
    /// Re-armed for each prompt turn; a cancelled token stays cancelled, so it
    /// cannot be reused across turns.
    cancel: StdMutex<CancellationToken>,
    /// Approval signatures the user allowed "always" for this session.
    always_allowed: Arc<StdMutex<HashSet<String>>>,
    /// The selected model as a `backend/model` catalog id, shared with the
    /// request handlers and the prompt task.
    selected_model: Arc<StdMutex<String>>,
    /// The reasoning level the client selected, as a `thought_level` value.
    /// Held apart from the conversation state so a level change never waits on
    /// a running turn, which holds the state lock for its whole duration.
    reasoning_effort: Arc<StdMutex<Option<String>>>,
    mode: ModeCell,
    /// Resolves once every MCP server answered or failed. Started with the
    /// session, so the first prompt rarely waits.
    mcp: Shared<BoxFuture<'static, Arc<McpTools>>>,
    /// Whether the user was told which MCP servers are missing.
    mcp_reported: AtomicBool,
}

impl Session {
    fn new(
        server: &Server,
        id: SessionId,
        workspace: Workspace,
        state: ConversationState,
        model: String,
        mcp_servers: Vec<McpServer>,
    ) -> Self {
        let mode = state.mode.as_deref().and_then(SessionMode::from_id);
        let mode = mode.unwrap_or(server.config.session.mode);
        Self {
            id,
            mcp: connect_mcp(server, mcp_servers, &workspace),
            mcp_reported: AtomicBool::new(false),
            workspace,
            turn: Arc::new(Mutex::new(())),
            cancel: StdMutex::new(CancellationToken::new()),
            always_allowed: Arc::new(StdMutex::new(HashSet::new())),
            selected_model: Arc::new(StdMutex::new(model)),
            reasoning_effort: Arc::new(StdMutex::new(state.reasoning_effort.clone())),
            mode: ModeCell::new(mode),
            state: Mutex::new(state),
        }
    }
}

/// Starts connecting to the client's MCP servers in the background.
fn connect_mcp(
    server: &Server,
    servers: Vec<McpServer>,
    workspace: &Workspace,
) -> Shared<BoxFuture<'static, Arc<McpTools>>> {
    let config = server.config.mcp.clone();
    if servers.is_empty() || !config.enabled {
        return futures_util::future::ready(Arc::default()).boxed().shared();
    }
    let cwd = workspace.primary().to_path_buf();
    let connecting =
        tokio::spawn(async move { Arc::new(McpTools::connect(servers, &cwd, &config).await) });
    connecting
        .map(|connected| {
            connected.unwrap_or_else(|error| {
                tracing::error!(%error, "connecting to MCP servers failed");
                Arc::default()
            })
        })
        .boxed()
        .shared()
}

/// The modes offered to the client.
fn mode_state(current: SessionMode) -> SessionModeState {
    let modes = SessionMode::ALL.into_iter().map(|mode| {
        let (name, description) = match mode {
            SessionMode::Ask => ("Ask", "Asks as configured, by default before each change or command"),
            SessionMode::AcceptEdits => {
                ("Accept edits", "Writes files without asking, except hidden ones; asks for the rest")
            }
            SessionMode::Plan => ("Plan", "Changes nothing, and proposes a plan for you to approve"),
            SessionMode::Auto => (
                "Auto",
                "Edits and runs sandboxed commands without asking; asks before deleting, secrets, and new sites",
            ),
            SessionMode::DontAsk => ("Don't ask", "Refuses whatever would need a question"),
        };
        agent_client_protocol::v1::schema::SessionMode::new(mode.id(), name)
            .description(description.to_string())
    });
    SessionModeState::new(current.id(), modes.collect::<Vec<_>>())
}

/// Tells the client which skills the user can start with `/name`. Sent even
/// when there are none, so that a client need not wait to find out.
fn announce_commands(connection: &ConnectionTo<Client>, server: &Server, session: &Session) {
    let commands = SkillCatalog::discover(&session.workspace, &server.config.skills)
        .commands()
        .map(|skill| {
            AvailableCommand::new(skill.name.clone(), skill.description.clone()).input(
                AvailableCommandInput::Unstructured(UnstructuredCommandInput::new("arguments")),
            )
        })
        .collect::<Vec<_>>();
    let update = SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(commands));
    if let Err(error) =
        connection.send_notification(SessionNotification::new(session.id.clone(), update))
    {
        tracing::warn!(%error, "failed to announce commands");
    }
}

/// Cross-session server state.
struct Server {
    config: Arc<Config>,
    agent: Arc<HarnessAgent>,
    sessions: StdMutex<HashMap<String, Arc<Session>>>,
}

impl Server {
    fn session(&self, id: &SessionId) -> Option<Arc<Session>> {
        let sessions = self.sessions.lock().expect("session map poisoned");
        sessions.get(id.0.as_ref()).cloned()
    }

    fn insert(&self, session: Arc<Session>) -> Result<(), String> {
        let mut sessions = self.sessions.lock().map_err(|_| "session map poisoned".to_string())?;
        sessions.insert(session.id.0.to_string(), session);
        Ok(())
    }
}

/// Sends streamed output to the client as `session/update` notifications.
struct AcpSink {
    connection: ConnectionTo<Client>,
    session_id: SessionId,
    /// Groups chunks into messages; bumps when a new message starts.
    message: AtomicU64,
    current_message: StdMutex<Option<MessageId>>,
}

impl AcpSink {
    fn new(connection: ConnectionTo<Client>, session_id: SessionId) -> Self {
        Self {
            connection,
            session_id,
            message: AtomicU64::new(1),
            current_message: StdMutex::new(None),
        }
    }

    /// A message id that is stable across the chunks of one assistant message.
    fn message_id(&self) -> MessageId {
        let mut guard = self.current_message.lock().expect("message id poisoned");
        match guard.as_ref() {
            Some(id) => id.clone(),
            None => {
                let id = MessageId::new(format!("msg-{}", self.message.load(Ordering::Relaxed)));
                *guard = Some(id.clone());
                id
            }
        }
    }

    /// Starts a new logical message, e.g. after a tool round-trip.
    fn new_message(&self) {
        self.message.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.current_message.lock().expect("message id poisoned");
        *guard = None;
    }

    fn send(&self, update: SessionUpdate) {
        let notification = SessionNotification::new(self.session_id.clone(), update);
        if let Err(error) = self.connection.send_notification(notification) {
            // A closed client must not abort the run.
            tracing::warn!(%error, "failed to send session/update");
        }
    }
}

impl EventSink for AcpSink {
    fn text(&self, delta: &str) {
        self.send(SessionUpdate::AgentMessageChunk(
            ContentChunk::new(ContentBlock::Text(TextContent::new(delta)))
                .message_id(self.message_id()),
        ));
    }

    fn reasoning(&self, delta: &str) {
        self.send(SessionUpdate::AgentThoughtChunk(
            ContentChunk::new(ContentBlock::Text(TextContent::new(delta)))
                .message_id(self.message_id()),
        ));
    }

    fn tool_started(&self, call: &ToolCallView) {
        self.new_message();
        let tool_call = agent_client_protocol::v1::schema::ToolCall::new(
            ToolCallId::new(call.id.clone()),
            call.title.clone(),
        )
        .name(call.name.clone())
        .kind(to_tool_kind(call.category))
        .status(ToolCallStatus::InProgress)
        .raw_input(call.raw_input.clone());
        self.send(SessionUpdate::ToolCall(tool_call));
    }

    fn tool_finished(&self, call: &ToolCallView, outcome: &ToolOutcome) {
        let status = if outcome.is_error { ToolCallStatus::Failed } else { ToolCallStatus::Completed };
        let update = ToolCallUpdate::new(
            ToolCallId::new(call.id.clone()),
            ToolCallUpdateFields::new()
                .status(status)
                .content(vec![ToolCallContent::Content(
                    agent_client_protocol::v1::schema::Content::new(ContentBlock::Text(
                        TextContent::new(outcome.output.clone()),
                    )),
                )]),
        );
        self.send(SessionUpdate::ToolCallUpdate(update));
        self.new_message();
    }

    fn compacted(&self, dropped: usize, summary_len: usize) {
        // Surfaced as a thought chunk: visible, but not part of the answer.
        self.reasoning(&format!(
            "[context compacted: {dropped} messages summarised into {summary_len} bytes]"
        ));
    }

    fn context_used(&self, used: u64, size: u64) {
        self.send(SessionUpdate::UsageUpdate(UsageUpdate::new(used, size)));
    }

    fn notes_updated(&self, notes: &str) {
        self.reasoning(&format!("[notes updated: {} bytes]", notes.len()));
    }

    fn mode_changed(&self, mode: SessionMode) {
        self.send(SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(mode.id())));
    }
}

fn to_tool_kind(category: ToolCategory) -> ToolKind {
    match category {
        ToolCategory::Read => ToolKind::Read,
        ToolCategory::Edit => ToolKind::Edit,
        ToolCategory::Execute => ToolKind::Execute,
        ToolCategory::Search => ToolKind::Search,
        ToolCategory::Fetch => ToolKind::Fetch,
        ToolCategory::Think => ToolKind::Think,
        ToolCategory::Other => ToolKind::Other,
    }
}

/// Bridges tool approval to `session/request_permission`.
struct AcpApprover {
    connection: ConnectionTo<Client>,
    session_id: SessionId,
    always_allowed: Arc<StdMutex<HashSet<String>>>,
    /// Without this, a client that never answers would stall the turn.
    timeout: std::time::Duration,
    cancel: CancellationToken,
    /// One question at a time: parallel subagents may want the same thing, and
    /// the first answer can settle it for all.
    asking: tokio::sync::Mutex<()>,
}

#[async_trait]
impl Approver for AcpApprover {
    async fn approve(&self, request: &ApprovalRequest) -> Decision {
        // An approval_id identifies the operation, so "always" sticks to it and
        // does not blanket-approve unrelated operations.
        let signature = match request.action {
            // The scope is the site, which counts as a whole.
            Action::Fetch => format!("Fetch:{}", request.scope),
            action => format!("{action:?}:{}:{}", request.title, request.scope),
        };
        let _turn = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Decision::Reject("cancelled".into()),
            turn = self.asking.lock() => turn,
        };
        if let Ok(allowed) = self.always_allowed.lock()
            && allowed.contains(&signature)
        {
            return Decision::Allow;
        }

        // Reuse the announced call id so the client can attach the prompt to
        // the tool call it already knows about, and clear it afterwards.
        let approval_id = if request.tool_call_id.is_empty() {
            format!("approval-{}", signature.len())
        } else {
            request.tool_call_id.clone()
        };
        let mut fields = ToolCallUpdateFields::new()
            .title(request.title.clone())
            .kind(ToolKind::Other)
            .raw_input(request.detail.clone());
        if let Some(change) = &request.change {
            fields = fields.content(vec![ToolCallContent::Diff(
                Diff::new(change.path.clone(), change.new_text.clone())
                    .old_text(change.old_text.clone()),
            )]);
        }
        let tool_call = ToolCallUpdate::new(ToolCallId::new(approval_id), fields);
        let for_session = match request.action {
            Action::Fetch if !request.scope.contains("://") => {
                format!("Allow {} for this session", request.scope)
            }
            _ => "Allow for this session".to_string(),
        };
        let options = [
            ("allow_once", "Allow once", PermissionOptionKind::AllowOnce),
            ("allow_always", for_session.as_str(), PermissionOptionKind::AllowAlways),
            ("reject_once", "Reject", PermissionOptionKind::RejectOnce),
        ];
        match self.ask(tool_call, &options).await {
            Ok(choice) => match choice.as_str() {
                "allow_once" => Decision::Allow,
                "allow_always" => {
                    if let Ok(mut allowed) = self.always_allowed.lock() {
                        allowed.insert(signature);
                    }
                    Decision::Allow
                }
                other => Decision::Reject(format!("denied ({other})")),
            },
            Err(reason) => Decision::Reject(reason),
        }
    }

    async fn approve_plan(&self, plan: &str, tool_call_id: &str) -> PlanAnswer {
        const KEEP: &str = "keep-planning";
        let content = agent_client_protocol::v1::schema::Content::new(ContentBlock::Text(
            TextContent::new(plan),
        ));
        let fields = ToolCallUpdateFields::new()
            .title("Carry out this plan?")
            .kind(ToolKind::SwitchMode)
            .content(vec![ToolCallContent::Content(content)]);
        let tool_call = ToolCallUpdate::new(ToolCallId::new(tool_call_id), fields);
        let options = [
            (SessionMode::Ask.id(), "Yes, and ask before each change", PermissionOptionKind::AllowOnce),
            (SessionMode::AcceptEdits.id(), "Yes, and accept edits", PermissionOptionKind::AllowAlways),
            (SessionMode::Auto.id(), "Yes, in auto mode", PermissionOptionKind::AllowAlways),
            (KEEP, "No, keep planning", PermissionOptionKind::RejectOnce),
        ];
        let _turn = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return PlanAnswer::KeepPlanning,
            turn = self.asking.lock() => turn,
        };
        match self.ask(tool_call, &options).await {
            Ok(choice) => {
                SessionMode::from_id(&choice).map_or(PlanAnswer::KeepPlanning, PlanAnswer::Start)
            }
            Err(_) => PlanAnswer::KeepPlanning,
        }
    }
}

impl AcpApprover {
    /// Sends a question and returns the id of the chosen option.
    async fn ask(
        &self,
        tool_call: ToolCallUpdate,
        options: &[(&'static str, &str, PermissionOptionKind)],
    ) -> Result<String, String> {
        let options = options.iter().map(|(id, name, kind)| {
            PermissionOption::new(PermissionOptionId::new(*id), name.to_string(), *kind)
        });
        let response = self
            .connection
            .send_request(RequestPermissionRequest::new(
                self.session_id.clone(),
                tool_call,
                options.collect::<Vec<_>>(),
            ))
            .block_task();
        let response = match tokio::time::timeout(self.timeout, response).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                // No client answer means no consent.
                tracing::warn!(%error, "permission request failed");
                return Err(format!("permission request failed: {error}"));
            }
            Err(_) => {
                let secs = self.timeout.as_secs();
                tracing::warn!(timeout_secs = secs, "permission request timed out");
                return Err(format!("no answer within {secs}s; refusing"));
            }
        };
        match response.outcome {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome { option_id, .. }) => {
                Ok(option_id.0.to_string())
            }
            RequestPermissionOutcome::Cancelled => Err("cancelled".into()),
            _ => Err("unrecognized permission outcome".into()),
        }
    }
}

/// Runs the ACP agent over stdio until the client disconnects or a signal ends
/// it. Either way the MCP servers it started end too.
pub async fn serve(config: Config) -> AcpResult<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let failed = |error: std::io::Error| {
        agent_client_protocol::Error::internal_error().data(error.to_string())
    };
    let mut terminate = signal(SignalKind::terminate()).map_err(failed)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(failed)?;
    let code = tokio::select! {
        result = serve_client(config) => {
            crate::mcp::stop_all();
            crate::agent::improve::remove_copies();
            return result;
        }
        _ = terminate.recv() => 128 + libc::SIGTERM,
        _ = interrupt.recv() => 128 + libc::SIGINT,
    };
    crate::mcp::stop_all();
    crate::agent::improve::remove_copies();
    // At once, as without a handler: returning would wait for the thread that
    // still reads from the client.
    std::process::exit(code)
}

async fn serve_client(config: Config) -> AcpResult<()> {
    let config = Arc::new(config);
    // Detection probes every configured backend once; an unreachable one is
    // skipped with a warning, never fatal.
    let agent = Arc::new(HarnessAgent::with_detected_models(config.clone()).await);
    let server = Arc::new(Server {
        config: config.clone(),
        agent: agent.clone(),
        sessions: StdMutex::new(HashMap::new()),
    });

    let init_server = server.clone();
    let new_server = server.clone();
    let prompt_server = server.clone();
    let config_server = server.clone();
    let cancel_server = server.clone();
    let mode_server = server.clone();
    let load_server = server.clone();

    Agent
        .v1()
        .name("acp-harness")
        .on_receive_request(
            async move |request: InitializeRequest,
                        responder: Responder<InitializeResponse>,
                        _connection: ConnectionTo<Client>| {
                tracing::info!(
                    protocol = ?request.protocol_version,
                    client = ?request.client_info,
                    model = %init_server.config.llm.model,
                    "initialize"
                );
                responder.respond(
                    InitializeResponse::new(request.protocol_version)
                        .agent_capabilities(
                            AgentCapabilities::new()
                                .prompt_capabilities(PromptCapabilities::new())
                                .mcp_capabilities(
                                    McpCapabilities::new().http(init_server.config.mcp.enabled),
                                )
                                // A stored session can be resumed in a later
                                // process, which is what makes this a continual
                                // harness rather than a single-run one.
                                .load_session(init_server.config.session.persist),
                        )
                        .agent_info(
                            agent_client_protocol::v1::schema::Implementation::new(
                                "acp-harness",
                                env!("CARGO_PKG_VERSION"),
                            ),
                        ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: NewSessionRequest,
                        responder: Responder<NewSessionResponse>,
                        connection: ConnectionTo<Client>| {
                match create_session(&new_server, &request) {
                    Ok(session) => {
                        let id = session.id.clone();
                        let selected = match session.selected_model.lock() {
                            Ok(selected) => selected.clone(),
                            Err(_) => new_server.agent.catalog().default_value_id.clone(),
                        };
                        let options = config_options(
                            &new_server.agent,
                            new_server.agent.catalog(),
                            &selected,
                            None,
                        );
                        if let Err(error) = new_server.insert(session.clone()) {
                            return responder.respond_with_internal_error(error);
                        }
                        tracing::info!(
                            session = %id.0,
                            cwd = %request.cwd.display(),
                            models = new_server.agent.catalog().entries.len(),
                            "session created"
                        );
                        responder.respond(
                            NewSessionResponse::new(id)
                                .config_options(options)
                                .modes(mode_state(session.mode.get())),
                        )?;
                        announce_commands(&connection, &new_server, &session);
                        Ok(())
                    }
                    Err(error) => responder.respond_with_internal_error(error),
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: LoadSessionRequest,
                        responder: Responder<LoadSessionResponse>,
                        connection: ConnectionTo<Client>| {
                handle_load_session(&load_server, request, connection, responder)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |PromptWithUsage(request): PromptWithUsage,
                        responder: Responder<serde_json::Value>,
                        connection: ConnectionTo<Client>| {
                handle_prompt(&prompt_server, request, connection, responder)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionConfigOptionRequest,
                        responder: Responder<SetSessionConfigOptionResponse>,
                        connection: ConnectionTo<Client>| {
                let Some(session) = config_server.session(&request.session_id) else {
                    return responder.respond_with_internal_error(format!(
                        "unknown session {}",
                        request.session_id.0
                    ));
                };
                if request.config_id.0.as_ref() == "model"
                    && let SessionConfigOptionValue::ValueId { value } = &request.value
                {
                    let value_id = value.0.to_string();
                    if config_server.agent.catalog().find(&value_id).is_some() {
                        match session.selected_model.lock() {
                            Ok(mut selected) => *selected = value_id.clone(),
                            Err(_) => {
                                return responder.respond_with_internal_error(
                                    "session model selection poisoned",
                                );
                            }
                        }
                        tracing::info!(session = %session.id.0, %value_id, "model selected");
                    } else {
                        tracing::warn!(
                            session = %session.id.0,
                            value = %value_id,
                            "client chose an unknown model; keeping the current one"
                        );
                    }
                }
                if request.config_id.0.as_ref() == THOUGHT_LEVEL_ID
                    && let SessionConfigOptionValue::ValueId { value } = &request.value
                {
                    let level = value.0.to_string();
                    let selected = match session.selected_model.lock() {
                        Ok(selected) => selected.clone(),
                        Err(_) => config_server.agent.catalog().default_value_id.clone(),
                    };
                    let levels = config_server.agent.reasoning_levels(&selected);
                    if levels.iter().any(|l| l == &level) {
                        match session.reasoning_effort.lock() {
                            Ok(mut effort) => *effort = Some(level.clone()),
                            Err(_) => {
                                return responder.respond_with_internal_error(
                                    "session thinking level poisoned",
                                );
                            }
                        }
                        tracing::info!(session = %session.id.0, %level, "thinking level selected");
                    } else {
                        tracing::warn!(
                            session = %session.id.0,
                            value = %level,
                            "client chose an unknown thinking level; keeping the current one"
                        );
                    }
                }
                let selected = match session.selected_model.lock() {
                    Ok(selected) => selected.clone(),
                    Err(_) => config_server.agent.catalog().default_value_id.clone(),
                };
                let effort = match session.reasoning_effort.lock() {
                    Ok(effort) => effort.clone(),
                    Err(_) => None,
                };
                let options = config_options(
                    &config_server.agent,
                    config_server.agent.catalog(),
                    &selected,
                    effort.as_deref(),
                );
                // Echo the new state as a notification too, for clients that
                // do not read the response payload.
                let notification = SessionNotification::new(
                    session.id.clone(),
                    SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(options.clone())),
                );
                if let Err(error) = connection.send_notification(notification) {
                    tracing::warn!(%error, "failed to send config option update");
                }
                responder.respond(SetSessionConfigOptionResponse::new(options))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: SetSessionModeRequest,
                        responder: Responder<SetSessionModeResponse>,
                        _connection: ConnectionTo<Client>| {
                let Some(session) = mode_server.session(&request.session_id) else {
                    return responder.respond_with_internal_error(format!(
                        "unknown session {}",
                        request.session_id.0
                    ));
                };
                // Not ignored: the user would believe in a mode that is not set.
                let Some(mode) = SessionMode::from_id(&request.mode_id.0) else {
                    return responder.respond_with_error(
                        agent_client_protocol::Error::invalid_params()
                            .data(format!("unknown mode {}", request.mode_id.0)),
                    );
                };
                session.mode.set(mode);
                tracing::info!(session = %session.id.0, mode = mode.id(), "mode selected");
                responder.respond(SetSessionModeResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: CancelNotification, _connection: ConnectionTo<Client>| {
                if let Some(session) = cancel_server.session(&notification.session_id) {
                    tracing::info!(session = %session.id.0, "cancel requested");
                    if let Ok(token) = session.cancel.lock() {
                        token.cancel();
                    }
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        // The legacy model setter from clients predating
        // `session/set_config_option` (the SDK's typed request handles that
        // one above). `session/set_model` would otherwise abort a launch that
        // would otherwise work: Paseo calls it whenever a model is pinned in
        // the UI. The request is acknowledged and recorded, not obeyed.
        // Everything else unknown still gets Method-not-found.
        .on_receive_request(
            async move |request: agent_client_protocol::UntypedMessage,
                        responder: Responder<serde_json::Value>,
                        _connection: ConnectionTo<Client>| {
                if request.method != "session/set_model" {
                    return responder.respond_with_error(
                        agent_client_protocol::Error::method_not_found(),
                    );
                }
                tracing::info!(
                    method = %request.method,
                    params = %request.params,
                    "client set a model the old way; the harness keeps its own"
                );
                responder.respond(serde_json::Value::Null)
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_to(transport())
        .await
}

/// The stdio transport. Setting `HARNESS_WIRE_LOG=1` echoes every JSON-RPC
/// line to stderr, which is the fastest way to diagnose a client integration.
fn transport() -> Stdio {
    if std::env::var_os("HARNESS_WIRE_LOG").is_none() {
        return Stdio::new();
    }
    Stdio::new().with_debug(|line, direction| {
        eprintln!("wire {:?} {}", direction, line);
    })
}

fn create_session(server: &Server, request: &NewSessionRequest) -> Result<Arc<Session>, String> {
    let workspace = Workspace::new(&request.cwd, &server.config.workspace.extra_roots)
        .map_err(|e| e.to_string())?;
    let id = SessionId::new(uuid::Uuid::new_v4().to_string());
    Ok(Arc::new(Session::new(
        server,
        id,
        workspace,
        ConversationState::new(),
        server.agent.catalog().default_value_id.clone(),
        request.mcp_servers.clone(),
    )))
}

/// Builds the `model` select option advertised to the client.
fn model_config_option(catalog: &ModelCatalog, selected: &str) -> SessionConfigOption {
    let options: Vec<SessionConfigSelectOption> = catalog
        .entries
        .iter()
        .map(|entry| {
            SessionConfigSelectOption::new(entry.value_id.clone(), entry.label.clone())
                .description(format!("backend: {}", entry.backend))
        })
        .collect();
    SessionConfigOption::select(
        "model",
        "Model",
        selected.to_string(),
        SessionConfigSelectOptions::Ungrouped(options),
    )
    .category(SessionConfigOptionCategory::Model)
    .description("Model served by the harness's configured backends")
}

/// The config id of the reasoning-level selector.
const THOUGHT_LEVEL_ID: &str = "thought_level";

/// Builds the `thought_level` select option for the selected model's endpoint,
/// or `None` when that endpoint advertises no reasoning levels. Paseo and other
/// ACP clients render this category as the thinking/reasoning level picker.
fn thought_level_config_option(
    agent: &HarnessAgent,
    selected: &str,
    current: Option<&str>,
) -> Option<SessionConfigOption> {
    let levels = agent.reasoning_levels(selected);
    if levels.is_empty() {
        return None;
    }
    let current = current
        .filter(|level| levels.iter().any(|l| l == level))
        .or_else(|| levels.first().map(String::as_str))
        .unwrap_or_default();
    let options: Vec<SessionConfigSelectOption> = levels
        .iter()
        .map(|level| {
            SessionConfigSelectOption::new(level.clone(), capitalize(level))
                .description(format!("sent as reasoning_effort = {level:?}"))
        })
        .collect();
    Some(
        SessionConfigOption::select(
            THOUGHT_LEVEL_ID,
            "Thinking",
            current.to_string(),
            SessionConfigSelectOptions::Ungrouped(options),
        )
        .category(SessionConfigOptionCategory::ThoughtLevel)
        .description("How much the model may think before answering"),
    )
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Every config option the harness advertises for a session: the model picker
/// and, when the selected model's endpoint supports it, the thinking level.
fn config_options(
    agent: &HarnessAgent,
    catalog: &ModelCatalog,
    selected: &str,
    effort: Option<&str>,
) -> Vec<SessionConfigOption> {
    let mut options = vec![model_config_option(catalog, selected)];
    if let Some(option) = thought_level_config_option(agent, selected, effort) {
        options.push(option);
    }
    options
}

/// `session/prompt`, answered with plain JSON.
///
/// Clients read a turn's token counts from `usage` in the response. The typed
/// response has no such field, and the library drops what it does not know.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcRequest)]
#[request(method = "session/prompt", response = serde_json::Value)]
#[serde(transparent)]
struct PromptWithUsage(PromptRequest);

/// The response to a prompt. Unknown counts are left out, not sent as zero.
fn prompt_response(stop: StopReason, usage: Usage) -> AcpResult<serde_json::Value> {
    let mut response = serde_json::to_value(PromptResponse::new(stop))
        .map_err(|error| agent_client_protocol::Error::internal_error().data(error.to_string()))?;
    if usage.total_tokens > 0 {
        response["usage"] = serde_json::json!({
            "totalTokens": usage.total_tokens,
            "inputTokens": usage.prompt_tokens,
            "outputTokens": usage.completion_tokens,
            "cachedReadTokens": usage.cached_tokens,
        });
    }
    Ok(response)
}

/// Handles `session/prompt`.
///
/// This returns *immediately*: the turn runs in a task spawned on the
/// connection. That is not incidental — the permission round trip inside a
/// turn awaits a response from the client, and the client's response is
/// dispatched by the same task that runs handlers. Awaiting a turn here would
/// deadlock the connection on the first tool call that needs consent.
fn handle_prompt(
    server: &Arc<Server>,
    request: PromptRequest,
    connection: ConnectionTo<Client>,
    responder: Responder<serde_json::Value>,
) -> AcpResult<()> {
    let Some(session) = server.session(&request.session_id) else {
        return responder.respond_with_internal_error(format!(
            "unknown session {}",
            request.session_id.0
        ));
    };

    let prompt = match extract_text(&request.prompt) {
        Ok(text) if !text.trim().is_empty() => text,
        Ok(_) => {
            return responder.respond(prompt_response(StopReason::EndTurn, Usage::default())?);
        }
        Err(message) => return responder.respond_with_internal_error(message),
    };

    // Claim the session before touching the cancel token: re-arming it for a
    // prompt that is then rejected would also un-cancel the running turn.
    let turn_slot = match session.turn.clone().try_lock_owned() {
        Ok(slot) => slot,
        Err(_) => {
            return responder.respond_with_internal_error(
                "a prompt is already running for this session",
            );
        }
    };

    let cancel = match session.cancel.lock() {
        Ok(mut token) => {
            *token = CancellationToken::new();
            token.clone()
        }
        Err(_) => return responder.respond_with_internal_error("session cancel token poisoned"),
    };

    let approver: Arc<dyn Approver> = Arc::new(AcpApprover {
        connection: connection.clone(),
        session_id: session.id.clone(),
        always_allowed: session.always_allowed.clone(),
        timeout: std::time::Duration::from_secs(server.config.console.approval_timeout_secs.max(1)),
        cancel: cancel.clone(),
        asking: tokio::sync::Mutex::new(()),
    });

    let registry = match ToolRegistry::new(
        session.workspace.clone(),
        server.config.clone(),
        approver.clone(),
        0,
        session.id.0.to_string(),
    ) {
        Ok(registry) => registry,
        Err(error) => return responder.respond_with_internal_error(error.to_string()),
    };

    let sink = AcpSink::new(connection.clone(), session.id.clone());
    let selected = match session.selected_model.lock() {
        Ok(selected) => Some(selected.clone()),
        Err(_) => None,
    };
    let effort = match session.reasoning_effort.lock() {
        Ok(effort) => effort.clone(),
        Err(_) => None,
    };
    let server = server.clone();

    connection.spawn(async move {
        let mcp = tokio::select! {
            biased;
            _ = cancel.cancelled() => Arc::default(),
            mcp = session.mcp.clone() => mcp,
        };
        if !mcp.problems().is_empty() && !session.mcp_reported.swap(true, Ordering::Relaxed) {
            sink.reasoning(&format!("[{}]\n", mcp.problems().join("]\n[")));
            sink.new_message();
        }
        let registry = registry.for_session(mcp, session.mode.clone());
        let result = server
            .agent
            .run_turn(
                &mut *session.state.lock().await,
                &registry,
                approver,
                &prompt,
                &sink,
                &cancel,
                selected.as_deref(),
                effort.as_deref(),
            )
            .await;
        // Release the slot only once the turn is over.
        drop(turn_slot);

        let response = match result {
            Ok(turn) => {
                tracing::info!(
                    session = %session.id.0,
                    iterations = turn.iterations,
                    stop = ?turn.stop_reason,
                    "turn finished"
                );
                let stop = match turn.stop_reason {
                    // ACP has no stop reason for this, and any it has would
                    // pass off half an answer as a normal ending.
                    HarnessStop::Interrupted => {
                        return responder.respond_with_internal_error(
                            "the connection to the model closed before the answer was complete",
                        );
                    }
                    HarnessStop::EndTurn => StopReason::EndTurn,
                    HarnessStop::MaxIterations => StopReason::MaxTurnRequests,
                    HarnessStop::MaxTokens => StopReason::MaxTokens,
                    HarnessStop::Cancelled => StopReason::Cancelled,
                    HarnessStop::Refusal => StopReason::Refusal,
                };
                prompt_response(stop, turn.usage)?
            }
            Err(error) => {
                tracing::error!(session = %session.id.0, error = %format!("{error:#}"), "turn failed");
                responder.respond_with_internal_error(format!("{error:#}"))?;
                return Ok(());
            }
        };
        responder.respond(response)
    })
}

/// Handles `session/load`, resuming a stored session.
///
/// ACP requires the agent to replay the loaded history to the client as
/// `session/update` notifications, because the client keeps no transcript of
/// its own; without the replay the user would resume into an empty-looking
/// conversation.
///
/// Returns immediately, like `session/prompt`: replay is a notification stream,
/// not something to hold the dispatch loop for.
fn handle_load_session(
    server: &Arc<Server>,
    request: LoadSessionRequest,
    connection: ConnectionTo<Client>,
    responder: Responder<LoadSessionResponse>,
) -> AcpResult<()> {
    let Some(store) = server.config.session_store() else {
        return responder.respond_with_internal_error(
            "session persistence is disabled, so no session can be loaded",
        );
    };

    if server.session(&request.session_id).is_some() {
        return responder.respond_with_internal_error(format!(
            "session {} is already active on this connection",
            request.session_id.0
        ));
    }

    let workspace = match Workspace::new(&request.cwd, &server.config.workspace.extra_roots) {
        Ok(workspace) => workspace,
        Err(error) => return responder.respond_with_internal_error(error.to_string()),
    };

    let session_id = request.session_id.clone();
    let server = server.clone();
    let connection_for_task = connection.clone();

    connection.spawn(async move {
        let loaded = store.load(&session_id.0).await;
        let (state, stored_cwd, _turns) = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                responder.respond_with_internal_error(format!(
                    "cannot load session {}: {error:#}",
                    session_id.0
                ))?;
                return Ok(());
            }
        };

        if !same_path(&stored_cwd, &request.cwd) {
            responder.respond_with_internal_error(format!(
                "session {} belongs to {}, not {}",
                session_id.0,
                stored_cwd.display(),
                request.cwd.display()
            ))?;
            return Ok(());
        }

        tracing::info!(
            session = %session_id.0,
            messages = state.messages.len(),
            turns = state.turns,
            "session loaded, replaying history"
        );

        // Replay before responding, so a client that renders the response also
        // has the history in hand.
        replay_history(&connection_for_task, &session_id, &state);

        // Continue on the model the session last used, if it is still there.
        let catalog = server.agent.catalog();
        let selected = state
            .model
            .clone()
            .filter(|model| catalog.find(model).is_some())
            .unwrap_or_else(|| catalog.default_value_id.clone());
        let effort = state.reasoning_effort.clone();
        let options = config_options(&server.agent, catalog, &selected, effort.as_deref());

        let session = Arc::new(Session::new(
            &server,
            session_id,
            workspace,
            state,
            selected,
            request.mcp_servers.clone(),
        ));
        if let Err(error) = server.insert(session.clone()) {
            responder.respond_with_internal_error(error)?;
            return Ok(());
        }
        responder.respond(
            LoadSessionResponse::new()
                .config_options(options)
                .modes(mode_state(session.mode.get())),
        )?;
        announce_commands(&connection_for_task, &server, &session);
        Ok(())
    })
}

/// Whether two paths name the same workspace, comparing canonical forms when
/// they exist so a symlinked cwd is not treated as a different project.
fn same_path(a: &Path, b: &Path) -> bool {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    canonical(a) == canonical(b)
}

/// Sends the stored conversation to the client as `session/update`s.
fn replay_history(connection: &ConnectionTo<Client>, session_id: &SessionId, state: &ConversationState) {
    let send = |update: SessionUpdate| {
        if let Err(error) =
            connection.send_notification(SessionNotification::new(session_id.clone(), update))
        {
            tracing::warn!(%error, "failed to replay history");
        }
    };

    let mut message_index = 0usize;
    for message in &state.messages {
        message_index += 1;
        let message_id = MessageId::new(format!("replay-{message_index}"));
        match message.role.as_str() {
            "user" => {
                if let Some(text) = &message.content
                    && !text.is_empty()
                {
                    send(SessionUpdate::UserMessageChunk(
                        ContentChunk::new(ContentBlock::Text(TextContent::new(text.clone())))
                            .message_id(message_id),
                    ));
                }
            }
            "assistant" => {
                // Reasoning is not replayed: it is the model's scratch space and
                // can be large enough to flood a client's view.
                if let Some(calls) = &message.tool_calls {
                    for call in calls {
                        let raw: serde_json::Value = serde_json::from_str(&call.function.arguments)
                            .unwrap_or_else(|_| {
                                serde_json::Value::String(call.function.arguments.clone())
                            });
                        send(SessionUpdate::ToolCall(
                            agent_client_protocol::v1::schema::ToolCall::new(
                                ToolCallId::new(call.id.clone()),
                                format!("{} {}", call.function.name, summarise_args(&raw)),
                            )
                            .kind(ToolKind::Other)
                            .status(ToolCallStatus::Completed)
                            .raw_input(raw),
                        ));
                    }
                }
                if let Some(text) = &message.content
                    && !text.is_empty()
                {
                    send(SessionUpdate::AgentMessageChunk(
                        ContentChunk::new(ContentBlock::Text(TextContent::new(text.clone())))
                            .message_id(message_id),
                    ));
                }
            }
            _ => {}
        }
    }

    // Surface the carried-over context so the user can see what was restored.
    if let Some(summary) = &state.summary {
        send(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(format!(
                "[resumed: earlier conversation was compacted]\n{}",
                summary.trim()
            ))),
        )));
    }
    if let Some(notes) = &state.notes {
        send(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            ContentBlock::Text(TextContent::new(format!(
                "[restored working notes]\n{}",
                notes.trim()
            ))),
        )));
    }
}

/// A short rendering of tool arguments for a replayed tool call title.
fn summarise_args(raw: &serde_json::Value) -> String {
    raw.get("path")
        .or_else(|| raw.get("command"))
        .or_else(|| raw.get("url"))
        .or_else(|| raw.get("prompt"))
        .and_then(|value| value.as_str())
        .map(|text| {
            let mut end = text.len().min(60);
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            text[..end].to_string()
        })
        .unwrap_or_default()
}

/// Converts a `file://` URI into a plain filesystem path.
///
/// Handles the three forms a client may send: `file:///abs/path` (empty
/// authority), `file://localhost/abs/path` (localhost authority), and a
/// percent-encoded path. Any other scheme, or a remote authority, is left alone
/// because the tools cannot read it anyway.
fn file_uri_to_path(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    let path = match rest.strip_prefix("localhost") {
        Some(path) => path,
        None if rest.starts_with('/') => rest,
        // A remote host in a file:// URI is not a local path.
        None => return None,
    };
    if !path.starts_with('/') {
        return None;
    }
    Some(percent_decode(path))
}

/// Decodes `%XX` escapes. Invalid sequences are kept verbatim rather than
/// dropped, so a path survives even when a client encodes it loosely.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = bytes.get(index + 1..index + 3)
            && let Some(byte) = std::str::from_utf8(hex)
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Flattens a prompt to text.
///
/// Text becomes the prompt body. Resource links are required to be supported
/// for every agent by ACP, so they are rendered as a `name <uri>` reference the
/// model can pass to `read_file` or `fetch_url` instead of being dropped. Images
/// and audio are noted rather than silently ignored.
fn extract_text(blocks: &[ContentBlock]) -> Result<String, String> {
    let mut parts = Vec::new();
    let mut skipped = 0usize;
    for block in blocks {
        match block {
            ContentBlock::Text(text) => parts.push(text.text.clone()),
            ContentBlock::ResourceLink(link) => {
                let mut rendered = format!("[resource: {} <{}>", link.name, link.uri);
                if let Some(path) = file_uri_to_path(&link.uri) {
                    // The tools take filesystem paths, not URLs. Without this
                    // the model is handed a link it cannot use and reaches for
                    // the URI as if it were a relative path.
                    rendered.push_str(&format!(" at path {path}"));
                }
                if let Some(mime) = &link.mime_type {
                    rendered.push_str(&format!(" ({mime})"));
                }
                if let Some(description) = &link.description {
                    rendered.push_str(&format!(" — {description}"));
                }
                rendered.push(']');
                parts.push(rendered);
            }
            _ => skipped += 1,
        }
    }
    if parts.is_empty() && skipped > 0 {
        return Err(format!(
            "{skipped} non-text prompt block(s) received, but this harness only handles text"
        ));
    }
    if skipped > 0 {
        parts.push(format!(
            "\n[{skipped} non-text block(s) in this prompt were ignored]"
        ));
    }
    Ok(parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{ImageContent, ResourceLink};

    #[test]
    fn extracts_text_blocks() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("hello")),
            ContentBlock::Text(TextContent::new("world")),
        ];
        assert_eq!(extract_text(&blocks).unwrap(), "hello\nworld");
    }

    #[test]
    fn reports_ignored_non_text_blocks() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("hi")),
            ContentBlock::Image(ImageContent::new("", "image/png")),
        ];
        let text = extract_text(&blocks).unwrap();
        assert!(text.starts_with("hi"), "{text}");
        assert!(text.contains("1 non-text block(s)"), "{text}");
    }

    #[test]
    fn file_uris_become_paths_the_tools_can_open() {
        assert_eq!(
            file_uri_to_path("file:///workspace/src/config.rs").as_deref(),
            Some("/workspace/src/config.rs")
        );
        assert_eq!(
            file_uri_to_path("file://localhost/workspace/a.txt").as_deref(),
            Some("/workspace/a.txt")
        );
        // Percent-encoded paths decode, including a space and a UTF-8 sequence.
        assert_eq!(
            file_uri_to_path("file:///workspace/my%20notes%2Fdraft.md").as_deref(),
            Some("/workspace/my notes/draft.md")
        );
        assert_eq!(
            file_uri_to_path("file:///tmp/%C3%A4.txt").as_deref(),
            Some("/tmp/ä.txt")
        );
        // Not a local file: leave it alone.
        assert_eq!(file_uri_to_path("https://example.com/x.rs"), None);
        assert_eq!(file_uri_to_path("file://remotehost/etc/passwd"), None);
        // A malformed escape survives rather than vanishing.
        assert_eq!(file_uri_to_path("file:///tmp/100%.txt").as_deref(), Some("/tmp/100%.txt"));
    }

    #[test]
    fn renders_resource_links_instead_of_dropping_them() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("review this")),
            ContentBlock::ResourceLink(ResourceLink::new(
                "config.rs",
                "file:///workspace/src/config.rs",
            )),
        ];
        let text = extract_text(&blocks).unwrap();
        assert!(text.contains("review this"), "{text}");
        assert!(
            text.contains("[resource: config.rs <file:///workspace/src/config.rs>"),
            "{text}"
        );
        // A file:// link must also yield a path the read tools can open.
        assert!(text.contains("at path /workspace/src/config.rs"), "{text}");
    }

    #[test]
    fn empty_prompt_is_allowed_through() {
        assert_eq!(extract_text(&[]).unwrap(), "");
    }

    #[test]
    fn maps_stop_reasons() {
        assert_eq!(to_tool_kind(ToolCategory::Execute), ToolKind::Execute);
        assert_eq!(to_tool_kind(ToolCategory::Read), ToolKind::Read);
    }
}
