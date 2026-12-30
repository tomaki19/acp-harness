//! The tool surface: filesystem, console, and browser.
//!
//! Tools never act on their own authority. Each call routes through
//! [`Workspace`] for path containment and through [`Approver`] when the
//! configured policy requires consent.

pub mod browser;
pub mod fs;
pub mod shell;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::agent::skills::SkillCatalog;
use crate::config::{ApprovalPolicy, Config};
use crate::llm::ToolDefinition;
use crate::mcp::McpTools;
use crate::policy::{
    Action, ModeCell, SessionMode, Workspace, command_allowlisted, needs_approval,
};

/// Result of a tool call, as fed back to the model.
#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub output: String,
    pub is_error: bool,
    /// The user refused the call. Also an error, but not a failure of the tool.
    pub rejected: bool,
}

impl ToolOutcome {
    pub fn ok(output: impl Into<String>) -> Self {
        Self { output: output.into(), is_error: false, rejected: false }
    }

    pub fn err(output: impl Into<String>) -> Self {
        Self { output: output.into(), is_error: true, rejected: false }
    }

    pub fn rejected(reason: impl std::fmt::Display) -> Self {
        Self { rejected: true, ..Self::err(format!("rejected by user: {reason}")) }
    }

    /// Clamps output so one chatty call cannot blow the context window.
    ///
    /// Which end to favour depends on what the content is *for*. A command's
    /// failure is at the end of its output; a document's subject matter is at
    /// the start and its footer is not worth the budget. See [`Tail`].
    pub fn clamp(self, max_bytes: usize, strategy: Tail) -> Self {
        if self.output.len() <= max_bytes {
            return self;
        }
        let tail_budget = match strategy {
            // Failures are usually at the end, so the tail gets the larger share.
            Tail::Heavy => max_bytes * 2 / 3,
            // A document or a file listing: the head carries the content.
            Tail::Light | Tail::Unpaged => max_bytes / 4,
        };
        let head_budget = max_bytes - tail_budget;

        let head_end = floor_boundary(&self.output, head_budget);
        let tail_start = ceil_boundary(&self.output, self.output.len() - tail_budget);
        let omitted = tail_start.saturating_sub(head_end);

        let mut output = String::with_capacity(max_bytes + 64);
        output.push_str(&self.output[..head_end]);
        output.push_str(&format!("\n… [{omitted} bytes omitted] …\n"));
        output.push_str(&self.output[tail_start..]);
        if strategy == Tail::Light {
            output.push_str(
                "\n[output truncated: use offset and limit to page through the rest]",
            );
        }
        Self { output, ..self }
    }
}

/// How much of a truncated result to keep at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tail {
    /// Two thirds: for command output, where the error is the last line.
    Heavy,
    /// One quarter: for documents and listings, whose content is up front.
    Light,
    /// As `Light`, for a result that has no offset to continue from.
    Unpaged,
}

/// A request for the user's consent.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub action: Action,
    /// The id of the tool call being approved, so a client can attach the
    /// prompt to the call it already announced. Empty for non-model actions.
    pub tool_call_id: String,
    /// Short summary, e.g. `Run: cargo test`.
    pub title: String,
    /// Full details for the confirmation prompt.
    pub detail: Value,
    /// What an approval "for this session" is limited to beyond the title, such
    /// as the directory a command runs in. The user is asked again when it
    /// differs.
    pub scope: String,
    /// What a write would do to a file, so the user approves the content and
    /// not just a name. A subagent's calls are shown nowhere else.
    pub change: Option<FileChange>,
}

/// A file before and after a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Absolute.
    pub path: std::path::PathBuf,
    /// `None` for a new file, or one that cannot be shown as text.
    pub old_text: Option<String>,
    pub new_text: String,
}

/// What the user decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Reject(String),
}

/// Asks a human whether an action may proceed.
///
/// Implemented over ACP (`session/request_permission`) for the editor path and
/// trivially for tests.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: &ApprovalRequest) -> Decision;
}

/// Approves everything. Only for tests and for `--yolo`.
pub struct AutoApprover(pub bool);

#[async_trait]
impl Approver for AutoApprover {
    async fn approve(&self, _request: &ApprovalRequest) -> Decision {
        if self.0 { Decision::Allow } else { Decision::Reject("auto-denied".into()) }
    }
}

/// Tools bound to one session's workspace and policy.
pub struct ToolRegistry {
    workspace: Workspace,
    config: Arc<Config>,
    approver: Arc<dyn Approver>,
    http: reqwest::Client,
    /// Skills found when the turn started, shared with subagents.
    skills: Arc<SkillCatalog>,
    /// Tools of the session's MCP servers.
    mcp: Arc<McpTools>,
    mode: ModeCell,
    /// Nesting level of the agent using this registry. 0 is the top level.
    depth: usize,
    /// Session this registry belongs to, so the agent loop can persist state
    /// under the id the client uses.
    session_id: String,
}

impl ToolRegistry {
    pub fn new(
        workspace: Workspace,
        config: Arc<Config>,
        approver: Arc<dyn Approver>,
        depth: usize,
        session_id: impl Into<String>,
    ) -> Result<Self> {
        // The resolver re-applies the public-address rule at connect time, so a
        // name that answers publicly for the URL check and privately for the
        // connection cannot reach this host. Proxy discovery is disabled
        // because a proxy would make the connection to an address the check
        // never saw.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(config.browser.timeout_secs))
            .user_agent(config.browser.user_agent.clone())
            .dns_resolver(std::sync::Arc::new(browser::PublicOnlyResolver {
                allow_private: config.browser.allow_private_networks,
            }))
            .no_proxy()
            .build()?;
        let skills = Arc::new(SkillCatalog::discover(&workspace, &config.skills));
        Ok(Self {
            workspace,
            config,
            approver,
            http,
            skills,
            mcp: Arc::default(),
            mode: ModeCell::default(),
            depth,
            session_id: session_id.into(),
        })
    }

    /// Adds what belongs to the session rather than to the configuration.
    pub fn for_session(mut self, mcp: Arc<McpTools>, mode: ModeCell) -> Self {
        self.mcp = mcp;
        self.mode = mode;
        self
    }

    pub fn mode(&self) -> SessionMode {
        self.mode.get()
    }

    /// Why the session's mode rules out a tool, if it does. A list of what is
    /// allowed, so that a new tool is refused until someone thought about it.
    pub fn refused_by_mode(&self, name: &str) -> Option<&'static str> {
        const PLANNING: [&str; 9] = [
            "read_file", "list_dir", "search_files", "fetch_url", "skill", "update_notes", "task",
            "research", "consult",
        ];
        (self.mode() == SessionMode::Plan && !PLANNING.contains(&name))
            .then_some("not available in plan mode, which only reads. Describe the step in your plan instead")
    }

    /// The session id the client knows this conversation by.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Nesting level of the agent using this registry.
    pub fn depth(&self) -> usize {
        self.depth
    }

    /// Registry for a `task` subagent: one level deeper, same workspace and
    /// approver. Delegation disappears once the configured depth is reached.
    /// Subagents share the session id but never persist: their transcript is
    /// an implementation detail, and writing it would race the parent's save.
    pub fn for_subagent(&self) -> Result<Self> {
        Ok(Self {
            workspace: self.workspace.clone(),
            config: self.config.clone(),
            approver: self.approver.clone(),
            http: self.http.clone(),
            skills: self.skills.clone(),
            mcp: self.mcp.clone(),
            mode: self.mode.clone(),
            depth: self.depth + 1,
            session_id: self.session_id.clone(),
        })
    }

    pub fn skills(&self) -> &SkillCatalog {
        &self.skills
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Tools advertised to the model, filtered by configuration.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let mut tools = vec![
            ToolDefinition::new(
                "read_file",
                "Read a UTF-8 text file from the workspace. Returns the content and total line count. Use offset and limit to page through large files.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root." },
                        "offset": { "type": "integer", "description": "0-based line to start at." },
                        "limit": { "type": "integer", "description": "Maximum number of lines to return." }
                    },
                    "required": ["path"]
                }),
            ),
            ToolDefinition::new(
                "write_file",
                "Create or overwrite a file with exact content. Parent directories are created as needed.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"]
                }),
            ),
            ToolDefinition::new(
                "edit_file",
                "Replace an exact string in a file. The old_string must match exactly once unless replace_all is true. Prefer this over rewriting whole files.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "old_string": { "type": "string" },
                        "new_string": { "type": "string" },
                        "replace_all": { "type": "boolean" }
                    },
                    "required": ["path", "old_string", "new_string"]
                }),
            ),
            ToolDefinition::new(
                "list_dir",
                "List directory entries with type and size. Set recursive to walk subdirectories.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Defaults to the workspace root." },
                        "recursive": { "type": "boolean" }
                    }
                }),
            ),
            ToolDefinition::new(
                "search_files",
                "Search file contents with a regular expression. Returns path:line:match. Skips .git, node_modules, and target.",
                json!({
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Rust regex syntax." },
                        "path": { "type": "string", "description": "Directory to search. Defaults to the workspace root." },
                        "max_results": { "type": "integer" }
                    },
                    "required": ["pattern"]
                }),
            ),
            ToolDefinition::new(
                "remove_path",
                "Delete a file or directory tree. Requires confirmation.",
                json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }),
            ),
            ToolDefinition::new(
                "run_command",
                "Run a shell command in the workspace. Network access is disabled unless configured. Returns exit code, stdout, and stderr.",
                json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Shell command line, executed with sh -c." },
                        "cwd": { "type": "string", "description": "Working directory inside the workspace." },
                        "timeout_secs": { "type": "integer" }
                    },
                    "required": ["command"]
                }),
            ),
            ToolDefinition::new(
                "update_notes",
                "Replace your persistent working notes. These notes survive context compaction, so record decisions, file locations, and open questions here. Keep them dense.",
                json!({
                    "type": "object",
                    "properties": { "content": { "type": "string" } },
                    "required": ["content"]
                }),
            ),
        ];

        if !self.skills.is_empty() {
            tools.push(ToolDefinition::new(
                "skill",
                "Load a skill from the Skills list: its instructions, or one of its bundled files. Read-only.",
                json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "Skill name, exactly as listed." },
                        "file": { "type": "string", "description": "A bundled file, relative to the skill folder. Omit to load the instructions." },
                        "offset": { "type": "integer", "description": "0-based line to start at." },
                        "limit": { "type": "integer", "description": "Maximum number of lines to return." }
                    },
                    "required": ["name"]
                }),
            ));
        }

        if self.config.browser.enabled {
            tools.push(ToolDefinition::new(
                "fetch_url",
                "Fetch an http(s) URL and return it as plain text. HTML is stripped of markup. Used for documentation and reference material.",
                json!({
                    "type": "object",
                    "properties": {
                        "url": { "type": "string" },
                        "max_bytes": { "type": "integer" }
                    },
                    "required": ["url"]
                }),
            ));
        }

        if !self.config.delegate.peers.is_empty() {
            let peers = self
                .config
                .delegate
                .peers
                .iter()
                .map(|peer| format!("{} ({})", peer.name, peer.description))
                .collect::<Vec<_>>()
                .join("; ");
            tools.push(ToolDefinition::new(
                "delegate",
                "Hand a sub-task to a different agent over ACP and return its final answer. Use the peer whose description matches the work; it has its own tools, model, and cost.",
                json!({
                    "type": "object",
                    "properties": {
                        "peer": { "type": "string", "description": format!("One of: {peers}") },
                        "prompt": { "type": "string", "description": "Self-contained instruction for the peer." }
                    },
                    "required": ["peer", "prompt"]
                }),
            ));
        }

        if self.config.research.enabled && self.depth < self.config.limits.subagent_depth {
            tools.push(ToolDefinition::new(
                "research",
                "Investigate several independent questions in parallel, each in its own context, and return a collated digest. Use it when the answer needs breadth rather than depth — sweeping many files or checking several hypotheses at once.",
                json!({
                    "type": "object",
                    "properties": {
                        "questions": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": format!(
                                "Independent questions. At most {} are attempted.",
                                self.config.research.max_branches
                            )
                        }
                    },
                    "required": ["questions"]
                }),
            ));
        }

        if self.depth < self.config.limits.subagent_depth {
            tools.push(ToolDefinition::new(
                "task",
                "Delegate a self-contained subtask to a fresh subagent with its own context. Returns only the subagent's final answer, so use it to keep bulk exploration out of your own context. Be specific about what to find or produce.",
                json!({
                    "type": "object",
                    "properties": { "prompt": { "type": "string" } },
                    "required": ["prompt"]
                }),
            ));
        }

        tools.extend(self.mcp.definitions());
        tools.retain(|tool| self.refused_by_mode(&tool.function.name).is_none());
        tools
    }

    /// Executes a tool by name.
    ///
    /// `notes` is handled by the agent loop, which owns conversation state, so
    /// reaching it here is a programming error rather than a model error.
    pub async fn execute(
        &self,
        name: &str,
        args: &Value,
        tool_call_id: &str,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        if let Some(reason) = self.refused_by_mode(name) {
            return ToolOutcome::err(format!("{name} is {reason}."));
        }
        let limit = self.config.limits.max_tool_output_bytes;
        // Readers still pass through the gate: under `Always` every tool asks, and
    // that is what stops an injected instruction from reading a workspace
    // secret and sending it out in a fetch_url query string.
        for (action, summary) in read_gate_targets(name, args) {
            if let Some(reason) = self
                .gate(
                    ApprovalRequest {
                        action,
                        tool_call_id: tool_call_id.to_string(),
                        title: summary,
                        detail: args.clone(),
                        scope: String::new(),
                        change: None,
                    },
                    true,
                )
                .await
            {
                return ToolOutcome::rejected(reason);
            }
        }

        let outcome = match name {
            "read_file" => fs::read_file(&self.workspace, args).await,
            "write_file" => self.write_file(args, tool_call_id).await,
            "edit_file" => self.edit_file(args, tool_call_id).await,
            "list_dir" => fs::list_dir(&self.workspace, args).await,
            "search_files" => fs::search_files(&self.workspace, args, cancel).await,
            "remove_path" => self.remove_path(args, tool_call_id).await,
            "run_command" => self.run_command(args, tool_call_id, cancel).await,
            "fetch_url" => {
                browser::fetch_url(&self.http, &self.config.browser, args, cancel).await
            }
            "skill" => self.skills.load(args).await,
            "update_notes" | "task" | "delegate" | "research" => {
                ToolOutcome::err(format!("tool {name:?} must be handled by the agent loop"))
            }
            other if self.mcp.find(other).is_some() => {
                self.call_mcp(other, args, tool_call_id, cancel).await
            }
            other => ToolOutcome::err(format!("unknown tool {other:?}")),
        };
        let strategy = match name {
            // A build or test failure puts its reason in the final lines.
            "run_command" => Tail::Heavy,
            name if name.starts_with(crate::mcp::PREFIX) => Tail::Unpaged,
            // Pages, file contents, and search hits are read from the top.
            _ => Tail::Light,
        };
        outcome.clamp(limit, strategy)
    }

    /// Applies the approval policy. Returns the rejection reason when denied.
    async fn gate(&self, request: ApprovalRequest, allowlisted: bool) -> Option<String> {
        let policy: ApprovalPolicy = self.config.console.approval;
        if !needs_approval(policy, request.action, allowlisted) {
            return None;
        }
        if self.mode() == SessionMode::AcceptEdits
            && request.action == Action::Write
            && request.change.as_ref().is_some_and(|change| !self.is_hidden(&change.path))
        {
            return None;
        }
        match self.approver.approve(&request).await {
            Decision::Allow => None,
            Decision::Reject(reason) => Some(reason),
        }
    }

    /// Whether a path has a part starting with a dot. Such files configure
    /// programs outside the sandbox: `.git/hooks` runs at the next commit.
    fn is_hidden(&self, path: &std::path::Path) -> bool {
        let inside = self.workspace.roots().iter().find_map(|root| path.strip_prefix(root).ok());
        inside.is_none_or(|path| {
            path.components().any(|part| part.as_os_str().to_string_lossy().starts_with('.'))
        })
    }

    async fn call_mcp(
        &self,
        name: &str,
        args: &Value,
        tool_call_id: &str,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        let (server, tool) = self.mcp.find(name).unwrap_or_default();
        if let Some(reason) = self
            .gate(
                ApprovalRequest {
                    // What it does is unknown, so it counts as running something.
                    action: Action::Execute,
                    tool_call_id: tool_call_id.to_string(),
                    title: format!("Use {tool} of MCP server {server}"),
                    detail: args.clone(),
                    scope: args.to_string(),
                    change: None,
                },
                false,
            )
            .await
        {
            return ToolOutcome::rejected(reason);
        }
        let timeout = std::time::Duration::from_secs(self.config.mcp.tool_timeout_secs.max(1));
        self.mcp.call(name, args, timeout, cancel).await
    }

    async fn write_file(&self, args: &Value, tool_call_id: &str) -> ToolOutcome {
        let Some(path) = args.get("path").and_then(Value::as_str) else {
            return ToolOutcome::err("missing required argument: path");
        };
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return ToolOutcome::err("missing required argument: content");
        };
        let resolved = match self.workspace.resolve(path) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::err(e.to_string()),
        };
        let before = match self.workspace.snapshot(&resolved) {
            Ok(identity) => identity,
            Err(e) => return ToolOutcome::err(e.to_string()),
        };
        let bytes = content.len();
        if let Some(reason) = self
            .gate(
                ApprovalRequest {
                    action: Action::Write,
                    tool_call_id: tool_call_id.to_string(),
                    title: format!("Write {path} ({bytes} bytes)"),
                    detail: json!({
                        "path": path,
                        "bytes": bytes,
                        "overwrites": before.is_some(),
                        "content": content,
                    }),
                    scope: String::new(),
                    change: Some(FileChange {
                        path: resolved.clone(),
                        old_text: shown_text(&resolved).await,
                        new_text: content.to_string(),
                    }),
                },
                false,
            )
            .await
        {
            return ToolOutcome::rejected(reason);
        }
        if let Err(e) = self.workspace.verify_unchanged(&resolved, before) {
            return ToolOutcome::err(e.to_string());
        }
        if let Some(parent) = resolved.parent()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            return ToolOutcome::err(format!("creating {}: {e}", parent.display()));
        }
        match tokio::fs::write(&resolved, content).await {
            Ok(()) => ToolOutcome::ok(format!("wrote {bytes} bytes to {path}")),
            Err(e) => ToolOutcome::err(format!("writing {path}: {e}")),
        }
    }

    async fn edit_file(&self, args: &Value, tool_call_id: &str) -> ToolOutcome {
        let (Some(path), Some(old), Some(new)) = (
            args.get("path").and_then(Value::as_str),
            args.get("old_string").and_then(Value::as_str),
            args.get("new_string").and_then(Value::as_str),
        ) else {
            return ToolOutcome::err("edit_file requires path, old_string, and new_string");
        };
        let replace_all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
        if old.is_empty() {
            return ToolOutcome::err("old_string must not be empty");
        }
        let resolved = match self.workspace.resolve(path) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::err(e.to_string()),
        };
        // Snapshot before the read, so the record describes the file the user
        // is asked about rather than one that already moved under us.
        let before = match self.workspace.snapshot(&resolved) {
            Ok(identity) => identity,
            Err(e) => return ToolOutcome::err(e.to_string()),
        };
        let original = match tokio::fs::read_to_string(&resolved).await {
            Ok(text) => text,
            Err(e) => return ToolOutcome::err(format!("reading {path}: {e}")),
        };
        let occurrences = original.matches(old).count();
        match occurrences {
            0 => return ToolOutcome::err(format!("old_string not found in {path}")),
            1 => {}
            n if replace_all => {
                tracing::debug!(n, "replacing all occurrences");
            }
            n => {
                return ToolOutcome::err(format!(
                    "old_string occurs {n} times in {path}; add surrounding context or set replace_all"
                ));
            }
        }
        let updated = if replace_all {
            original.replace(old, new)
        } else {
            original.replacen(old, new, 1)
        };
        if let Some(reason) = self
            .gate(
                ApprovalRequest {
                    action: Action::Write,
                    tool_call_id: tool_call_id.to_string(),
                    title: format!("Edit {path} ({occurrences} replacement(s))"),
                    detail: json!({
                        "path": path,
                        "occurrences": occurrences,
                        "old_string": old,
                        "new_string": new,
                    }),
                    scope: String::new(),
                    change: Some(FileChange {
                        path: resolved.clone(),
                        old_text: Some(original.clone()),
                        new_text: updated.clone(),
                    }),
                },
                false,
            )
            .await
        {
            return ToolOutcome::rejected(reason);
        }
        if let Err(e) = self.workspace.verify_unchanged(&resolved, before) {
            return ToolOutcome::err(e.to_string());
        }
        // An approval can take minutes, and an editor saving in place keeps the
        // inode, so the identity check alone would pass. Re-read and require the
        // content this edit was computed from: writing `original` back over a
        // fresh save would silently discard the user's work.
        match tokio::fs::read_to_string(&resolved).await {
            Ok(current) if current == original => {}
            Ok(_) => {
                return ToolOutcome::err(format!(
                    "{path} changed while the edit was awaiting approval; refusing to overwrite it. \
                     Re-read the file and apply the edit again."
                ));
            }
            Err(e) => return ToolOutcome::err(format!("re-reading {path}: {e}")),
        }
        match tokio::fs::write(&resolved, updated).await {
            Ok(()) => ToolOutcome::ok(format!("edited {path} ({occurrences} replacement(s))")),
            Err(e) => ToolOutcome::err(format!("writing {path}: {e}")),
        }
    }

    async fn remove_path(&self, args: &Value, tool_call_id: &str) -> ToolOutcome {
        let Some(path) = args.get("path").and_then(Value::as_str) else {
            return ToolOutcome::err("missing required argument: path");
        };
        // Deleting must act on the name the user was shown, not on what a
        // symlink points at: `resolve` canonicalises, so resolving first would
        // make "Delete link" remove the linked tree instead.
        let resolved = match self.workspace.resolve_for_unlink(path) {
            Ok(p) => p,
            Err(e) => return ToolOutcome::err(e.to_string()),
        };

        if self.workspace.roots().iter().any(|root| root == &resolved) {
            return ToolOutcome::err("refusing to delete a workspace root");
        }
        // Refuse to delete anything that contains a workspace root.
        if self.workspace.roots().iter().any(|root| root.starts_with(&resolved)) {
            return ToolOutcome::err(format!(
                "refusing to delete {path}: it contains a workspace root"
            ));
        }

        let before = match self.workspace.snapshot(&resolved) {
            Ok(identity) => identity,
            Err(e) => return ToolOutcome::err(e.to_string()),
        };
        if let Some(reason) = self
            .gate(
                ApprovalRequest {
                    action: Action::Delete,
                    tool_call_id: tool_call_id.to_string(),
                    title: format!("Delete {path}"),
                    detail: json!({ "path": path }),
                    scope: String::new(),
                    change: None,
                },
                false,
            )
            .await
        {
            return ToolOutcome::rejected(reason);
        }
        if let Err(e) = self.workspace.verify_unchanged(&resolved, before) {
            return ToolOutcome::err(e.to_string());
        }

        // lstat, so a symlink is unlinked rather than followed.
        let metadata = match std::fs::symlink_metadata(&resolved) {
            Ok(metadata) => metadata,
            Err(e) => return ToolOutcome::err(format!("inspecting {path}: {e}")),
        };
        let is_dir = metadata.is_dir();
        let result = if is_dir {
            tokio::fs::remove_dir_all(&resolved).await
        } else {
            tokio::fs::remove_file(&resolved).await
        };
        match result {
            Ok(()) => ToolOutcome::ok(format!("deleted {path}")),
            Err(e) => ToolOutcome::err(format!("deleting {path}: {e}")),
        }
    }

    async fn run_command(
        &self,
        args: &Value,
        tool_call_id: &str,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        let Some(command) = args.get("command").and_then(Value::as_str) else {
            return ToolOutcome::err("missing required argument: command");
        };
        let cwd = match args.get("cwd").and_then(Value::as_str) {
            Some(dir) => match self.workspace.resolve(dir) {
                Ok(p) => p,
                Err(e) => return ToolOutcome::err(e.to_string()),
            },
            None => self.workspace.primary().to_path_buf(),
        };
        if !cwd.is_dir() {
            return ToolOutcome::err(format!("cwd {} is not a directory", cwd.display()));
        }
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(self.config.console.timeout_secs.unwrap_or(self.config.limits.command_timeout_secs))
            .clamp(1, 3600);

        let allowlisted = command_allowlisted(&self.config.console.allowlist, command);
        if let Some(reason) = self
            .gate(
                ApprovalRequest {
                    action: Action::Execute,
                    tool_call_id: tool_call_id.to_string(),
                    title: format!("Run: {command}"),
                    detail: json!({ "command": command, "cwd": cwd.display().to_string() }),
                    // `./build.sh` is a different program in every directory.
                    scope: cwd.display().to_string(),
                    change: None,
                },
                allowlisted,
            )
            .await
        {
            return ToolOutcome::rejected(reason);
        }

        shell::run_command(
            command,
            &cwd,
            self.workspace.roots(),
            timeout_secs,
            self.config.console.allow_network,
            self.config.limits.max_tool_output_bytes,
            cancel,
        )
        .await
    }
}

/// A file's current text for an approval prompt, unless it is missing, not
/// text, or too large to be worth showing.
async fn shown_text(path: &std::path::Path) -> Option<String> {
    const MAX_BYTES: u64 = 1024 * 1024;
    let metadata = tokio::fs::symlink_metadata(path).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return None;
    }
    tokio::fs::read_to_string(path).await.ok()
}

/// Largest index <= `limit` on a char boundary.
pub(crate) fn floor_boundary(text: &str, limit: usize) -> usize {
    let mut index = limit.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Smallest index >= `start` on a char boundary.
pub(crate) fn ceil_boundary(text: &str, start: usize) -> usize {
    let mut index = start.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// Which read-only tools need a gate entry, and how to describe them.
///
/// These never require approval under `OnWriteOrExecute`; they are listed so
/// that `Always` really does mean always.
fn read_gate_targets(name: &str, args: &Value) -> Vec<(Action, String)> {
    match name {
        "read_file" => args
            .get("path")
            .and_then(Value::as_str)
            .map(|path| vec![(Action::Read, format!("Read {path}"))])
            .unwrap_or_default(),
        "list_dir" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
            vec![(Action::Read, format!("List {path}"))]
        }
        "search_files" => {
            let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
            vec![(Action::Search, format!("Search for {pattern:?}"))]
        }
        "skill" => {
            let skill = args.get("name").and_then(Value::as_str).unwrap_or("");
            let file = args.get("file").and_then(Value::as_str).unwrap_or("SKILL.md");
            vec![(Action::Read, format!("Read {file} of skill {skill}"))]
        }
        "fetch_url" => args
            .get("url")
            .and_then(Value::as_str)
            .map(|url| vec![(Action::Fetch, format!("Fetch {url}"))])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Approves, but first runs `tamper` — the window a real approval prompt
    /// leaves open.
    struct TamperingApprover {
        tamper: Box<dyn Fn() + Send + Sync>,
    }

    #[async_trait]
    impl Approver for TamperingApprover {
        async fn approve(&self, _request: &ApprovalRequest) -> Decision {
            (self.tamper)();
            Decision::Allow
        }
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "acp-harness-tools-{}-{}-{name}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn registry_for(
        dir: &std::path::Path,
        approver: Arc<dyn Approver>,
    ) -> (ToolRegistry, Arc<Config>) {
        let mut config = Config::default();
        config.console.approval = crate::config::ApprovalPolicy::OnWriteOrExecute;
        let config = Arc::new(config);
        let workspace = Workspace::new(dir, &[]).unwrap();
        let registry =
            ToolRegistry::new(workspace, config.clone(), approver, 0, "test-session").unwrap();
        (registry, config)
    }

    #[tokio::test]
    async fn edit_refuses_to_overwrite_a_save_made_during_approval() {
        let dir = scratch("edit-race");
        let target = dir.join("notes.md");
        std::fs::write(&target, "alpha\n").unwrap();

        let saved = target.clone();
        let approver: Arc<dyn Approver> = Arc::new(TamperingApprover {
            tamper: Box::new(move || {
                // The user saves their own work while the prompt is open.
                std::fs::write(&saved, "alpha\nuser's own line\n").unwrap();
            }),
        });
        let (registry, _config) = registry_for(&dir, approver);

        let args = json!({
            "path": "notes.md",
            "old_string": "alpha",
            "new_string": "beta",
        });
        let outcome = registry.execute("edit_file", &args, "call-1", &CancellationToken::new()).await;

        assert!(outcome.is_error, "the edit must be refused: {}", outcome.output);
        // Either guard may fire first: the identity check sees the changed
        // timestamps, the content check sees the changed text. Both are
        // correct; what matters is that the write does not happen.
        let refused = outcome.output.contains("awaiting approval")
            || outcome.output.contains("changed after it was approved");
        assert!(refused, "{}", outcome.output);
        // The user's save is untouched.
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "alpha\nuser's own line\n"
        );
    }

    #[tokio::test]
    async fn edit_applies_when_nothing_changed() {
        let dir = scratch("edit-ok");
        let target = dir.join("notes.md");
        std::fs::write(&target, "alpha\n").unwrap();
        let approver: Arc<dyn Approver> = Arc::new(AutoApprover(true));
        let (registry, _config) = registry_for(&dir, approver);

        let args = json!({
            "path": "notes.md",
            "old_string": "alpha",
            "new_string": "beta",
        });
        let outcome = registry.execute("edit_file", &args, "call-2", &CancellationToken::new()).await;
        assert!(!outcome.is_error, "{}", outcome.output);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "beta\n");
    }

    #[test]
    fn clamp_keeps_head_and_tail() {
        let body = format!("HEAD{}TAIL", "x".repeat(4000));
        let out = ToolOutcome::ok(body).clamp(200, Tail::Heavy);
        assert!(out.output.starts_with("HEAD"), "{}", &out.output[..40]);
        assert!(out.output.ends_with("TAIL"), "{}", &out.output[out.output.len() - 40..]);
        assert!(out.output.contains("bytes omitted"));
        assert!(out.output.len() <= 200 + 64, "{}", out.output.len());
    }

    #[test]
    fn clamp_preserves_the_error_at_the_end_of_a_build_log() {
        // The failure is the last line, which head-only truncation would drop.
        let body = format!("{}error: cannot find crate `foo`", "compiling…\n".repeat(2000));
        let out = ToolOutcome::ok(body).clamp(500, Tail::Heavy);
        assert!(out.output.contains("cannot find crate `foo`"), "{}", out.output);
    }

    #[test]
    fn clamp_respects_utf8_boundaries() {
        let out = ToolOutcome::ok("äöü".repeat(200)).clamp(10, Tail::Heavy);
        assert!(out.output.contains("bytes omitted"));
        // Slicing at a non-boundary would have panicked already; assert validity.
        assert!(std::str::from_utf8(out.output.as_bytes()).is_ok());
    }

    #[test]
    fn clamp_favours_the_head_for_documents_and_the_tail_for_commands() {
        // A fetched page's subject is at the top; a command's error is the last
        // line. The same result must be trimmed differently for each.
        let body = |head_marker: &str, tail_marker: &str| {
            format!("{head_marker}{}{tail_marker}", "x".repeat(4000))
        };

        let document = ToolOutcome::ok(body("INTRO", "OUTRO")).clamp(400, Tail::Light);
        let command = ToolOutcome::ok(body("INTRO", "OUTRO")).clamp(400, Tail::Heavy);

        // Count the run of `x` kept before the omission marker: that is the head
        // budget in effect.
        let kept_head = |text: &str| {
            text.split("…").next().unwrap_or(text).matches('x').count()
        };
        assert!(
            kept_head(&document.output) > kept_head(&command.output),
            "a document must keep more of its head than a command does ({} vs {})",
            kept_head(&document.output),
            kept_head(&command.output)
        );
        // Both ends survive; only the share differs.
        assert!(document.output.starts_with("INTRO"));
        assert!(command.output.ends_with("OUTRO"), "a command's error must survive");
        assert!(document.output.contains("page through"), "{}", document.output);
    }

    #[test]
    fn clamp_leaves_short_output_alone() {
        let out = ToolOutcome::ok("short").clamp(1024, Tail::Light);
        assert_eq!(out.output, "short");
    }
}
