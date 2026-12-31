//! Client for the MCP servers a client passes in when it opens a session.
//!
//! The servers are the client's choice, as its own configuration names them,
//! and they run outside the sandbox. What they offer is not: every call goes
//! through the approval gate, and hints such as "read-only" are ignored,
//! because the server itself writes them.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use agent_client_protocol::v1::schema::McpServer;
use anyhow::{Context, Result, bail};
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, ContentBlock, Implementation, ResourceContents};
use rmcp::service::{Peer, RoleClient, RunningService};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ServiceExt, model::Tool};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::config::McpConfig;
use crate::llm::ToolDefinition;
use crate::tools::{ToolOutcome, floor_boundary};

/// What every MCP tool name starts with, so that none can pose as a built-in.
pub const PREFIX: &str = "mcp__";
/// The longest function name endpoints accept.
const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 4096;

type Connection = RunningService<RoleClient, ClientConfig>;

/// How long a server may take to end by itself before it is killed.
const GRACE: Duration = Duration::from_secs(2);

/// Process groups of the running servers and peer agents, for [`stop_all`].
static GROUPS: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

fn groups() -> MutexGuard<'static, BTreeSet<i32>> {
    GROUPS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sends a signal to a process group. False if the group is gone.
fn signal(group: i32, signal: i32) -> bool {
    // SAFETY: plain system call. Each server was made the leader of its own
    // group, and is unlisted once that is gone.
    unsafe { libc::kill(-group, signal) == 0 }
}

/// Keeps a process group listed until it is gone, and ends it when dropped.
pub(crate) struct Group(i32);

impl Group {
    pub(crate) fn new(leader: i32) -> Self {
        groups().insert(leader);
        Self(leader)
    }
}

impl Drop for Group {
    /// The connection stops its server in the background, which the end of the
    /// process cuts short. Until then the group stays listed for [`stop_all`].
    fn drop(&mut self) {
        let group = self.0;
        std::thread::spawn(move || {
            let deadline = Instant::now() + GRACE;
            while Instant::now() < deadline && signal(group, 0) {
                std::thread::sleep(Duration::from_millis(50));
            }
            signal(group, libc::SIGKILL);
            groups().remove(&group);
        });
    }
}

/// Stops every server, including those still starting, and waits for them. For
/// the end of the process, when nothing is left to stop them in the background,
/// and a server that does not watch its input would run on.
pub fn stop_all() {
    let mut left = groups().clone();
    for &group in &left {
        signal(group, libc::SIGTERM);
    }
    let deadline = Instant::now() + GRACE;
    loop {
        left.retain(|&group| {
            // An ended child counts as running until it is waited for.
            // SAFETY: plain system call; the status is not wanted.
            while unsafe { libc::waitpid(-group, std::ptr::null_mut(), libc::WNOHANG) } > 0 {}
            signal(group, 0)
        });
        if left.is_empty() || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    for group in left {
        signal(group, libc::SIGKILL);
    }
}

struct McpTool {
    definition: ToolDefinition,
    server: String,
    /// The server's own name for it.
    tool: String,
    peer: Peer<RoleClient>,
}

/// The tools of a session's MCP servers. Dropping it stops the servers.
#[derive(Default)]
pub struct McpTools {
    tools: BTreeMap<String, McpTool>,
    /// Servers or tools that cannot be used, and why.
    problems: Vec<String>,
    _connections: Vec<(Connection, Option<Group>)>,
}

impl McpTools {
    /// Connects to every server at once. One that fails is reported in
    /// [`McpTools::problems`] and does not affect the others.
    pub async fn connect(servers: Vec<McpServer>, cwd: &Path, config: &McpConfig) -> Self {
        let limit = Duration::from_secs(config.connect_timeout_secs.max(1));
        let attempts = servers.into_iter().map(|server| async move {
            let name = server_name(&server);
            let opened = tokio::time::timeout(limit, open(server, cwd)).await;
            let opened = opened
                .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer within {}s", limit.as_secs())));
            (name, opened)
        });

        let mut all = Self::default();
        for (server, opened) in futures_util::future::join_all(attempts).await {
            match opened {
                Ok((connection, group, tools)) => {
                    tracing::info!(%server, tools = tools.len(), "MCP server connected");
                    for tool in tools {
                        all.add(&server, tool, connection.peer());
                    }
                    all._connections.push((connection, group));
                }
                Err(error) => all.problem(format!("MCP server {server} is not available: {error:#}")),
            }
        }
        all
    }

    fn problem(&mut self, text: String) {
        tracing::warn!("{text}");
        self.problems.push(text);
    }

    fn add(&mut self, server: &str, tool: Tool, peer: &Peer<RoleClient>) {
        let name = function_name(server, &tool.name);
        if self.tools.contains_key(&name) {
            return self.problem(format!("MCP tool {} of {server} is offered twice", tool.name));
        }
        let mut description = tool.description.as_deref().unwrap_or_default().to_string();
        description.truncate(floor_boundary(&description, MAX_DESCRIPTION));
        let mut schema = Value::Object(tool.input_schema.as_ref().clone());
        // Some endpoints reject a function without these.
        schema["type"] = json!("object");
        if !schema["properties"].is_object() {
            schema["properties"] = json!({});
        }
        let definition = ToolDefinition::new(&name, &description, schema);
        let tool = McpTool {
            definition,
            server: server.to_string(),
            tool: tool.name.to_string(),
            peer: peer.clone(),
        };
        self.tools.insert(name, tool);
    }

    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    pub fn definitions(&self) -> impl Iterator<Item = ToolDefinition> + '_ {
        self.tools.values().map(|tool| tool.definition.clone())
    }

    /// The server and its own tool name behind a function name.
    pub fn find(&self, name: &str) -> Option<(&str, &str)> {
        self.tools.get(name).map(|tool| (tool.server.as_str(), tool.tool.as_str()))
    }

    /// Calls a tool. Dropping the request tells the server to stop.
    pub async fn call(
        &self,
        name: &str,
        args: &Value,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        let Some(tool) = self.tools.get(name) else {
            return ToolOutcome::err(format!("unknown tool {name:?}"));
        };
        let Some(arguments) = args.as_object() else {
            return ToolOutcome::err("arguments must be a JSON object");
        };
        let request =
            CallToolRequestParams::new(tool.tool.clone()).with_arguments(arguments.clone());
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return ToolOutcome::err("cancelled"),
            result = tokio::time::timeout(timeout, tool.peer.call_tool(request)) => result,
        };
        match result {
            Err(_) => ToolOutcome::err(format!(
                "MCP server {} did not answer within {}s",
                tool.server,
                timeout.as_secs()
            )),
            Ok(Err(error)) => ToolOutcome::err(format!("MCP server {}: {error}", tool.server)),
            Ok(Ok(result)) => {
                let mut text = result.content.iter().map(render).collect::<Vec<_>>().join("\n");
                if let Some(structured) = result.structured_content
                    && text.is_empty()
                {
                    text = structured.to_string();
                }
                if result.is_error == Some(true) {
                    ToolOutcome::err(text)
                } else {
                    ToolOutcome::ok(text)
                }
            }
        }
    }
}

fn server_name(server: &McpServer) -> String {
    match server {
        McpServer::Stdio(server) => server.name.clone(),
        McpServer::Http(server) => server.name.clone(),
        McpServer::Sse(server) => server.name.clone(),
        _ => "unknown".into(),
    }
}

async fn open(server: McpServer, cwd: &Path) -> Result<(Connection, Option<Group>, Vec<Tool>)> {
    let client = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("acp-harness", env!("CARGO_PKG_VERSION")),
    );
    let mut group = None;
    let connection = match server {
        McpServer::Stdio(server) => {
            // Relative to where the harness runs. In the workspace, a cloned
            // repository could supply the program.
            let program = if server.command.components().count() > 1 {
                std::path::absolute(&server.command)?
            } else {
                server.command.clone()
            };
            let mut command = tokio::process::Command::new(program);
            command
                .args(&server.args)
                .current_dir(cwd)
                .env_remove("HARNESS_API_KEY")
                .envs(server.env.iter().map(|variable| (&variable.name, &variable.value)));
            let (transport, _) = TokioChildProcess::builder(command)
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| format!("starting {}", server.command.display()))?;
            group = transport.id().and_then(|id| i32::try_from(id).ok()).map(Group::new);
            client.serve(transport).await?
        }
        McpServer::Http(server) => {
            // Used for https only. Installing it twice is refused, which is fine.
            // Deprecated for lacking post-quantum key exchange; it is what the
            // harness's other HTTP client uses, and the alternative is in C.
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            let mut headers = std::collections::HashMap::new();
            for header in &server.headers {
                headers.insert(
                    header.name.parse().with_context(|| format!("header {:?}", header.name))?,
                    // Not shown: it is usually a token.
                    header.value.parse().ok().with_context(|| {
                        format!("the value of header {:?} is not valid", header.name)
                    })?,
                );
            }
            let mut config = StreamableHttpClientTransportConfig::with_uri(server.url);
            config.custom_headers = headers;
            client.serve(StreamableHttpClientTransport::from_config(config)).await?
        }
        McpServer::Sse(_) => bail!("the old SSE transport is not supported; use http"),
        _ => bail!("its transport is not supported"),
    };
    let tools = connection.peer().list_all_tools().await.context("listing its tools")?;
    Ok((connection, group, tools))
}

/// `mcp__server__tool` in the characters and length endpoints accept.
fn function_name(server: &str, tool: &str) -> String {
    let full = format!("{PREFIX}{server}__{tool}");
    let mut name: String = full
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') { c } else { '_' })
        .collect();
    // A changed name gets a mark of the original, or two could become one.
    if name != full || name.len() > MAX_NAME {
        let mut hasher = DefaultHasher::new();
        full.hash(&mut hasher);
        name.truncate(MAX_NAME - 9);
        name.push_str(&format!("_{:08x}", hasher.finish() as u32));
    }
    name
}

/// A result part as text. The model sees nothing else.
fn render(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text(text) => text.text.clone(),
        ContentBlock::Image(image) => format!("[image, {}: not shown]", image.mime_type),
        ContentBlock::Audio(audio) => format!("[audio, {}: not shown]", audio.mime_type),
        ContentBlock::Resource(resource) => match &resource.resource {
            ResourceContents::TextResourceContents { text, .. } => text.clone(),
            _ => "[binary resource: not shown]".into(),
        },
        ContentBlock::ResourceLink(link) => format!("[resource: {} <{}>]", link.name, link.uri),
        _ => "[unknown content: not shown]".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_valid_and_stay_distinct() {
        assert_eq!(function_name("paseo", "list_agents"), "mcp__paseo__list_agents");
        let long = "x".repeat(80);
        let names = [
            function_name("a b", "t"),
            function_name("a.b", "t"),
            function_name("s", &long),
            function_name("s", &format!("{long}y")),
        ];
        for name in &names {
            assert!(name.len() <= MAX_NAME && name.starts_with(PREFIX), "{name}");
            assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')));
        }
        assert_eq!(names.iter().collect::<std::collections::BTreeSet<_>>().len(), 4);
    }

    #[tokio::test]
    async fn an_unreachable_https_server_is_a_problem_not_a_panic() {
        // Building the client fails without a TLS provider.
        let servers: Vec<McpServer> = serde_json::from_value(json!([
            { "type": "http", "name": "s", "url": "https://127.0.0.1:1/mcp", "headers": [] },
            { "type": "sse", "name": "old", "url": "http://127.0.0.1:1/sse", "headers": [] },
        ]))
        .unwrap();
        let tools = McpTools::connect(servers, Path::new("/"), &McpConfig::default()).await;
        assert_eq!(tools.problems().len(), 2, "{:?}", tools.problems());
        assert!(tools.problems()[1].contains("SSE"), "{:?}", tools.problems());
    }
}
