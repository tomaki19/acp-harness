//! Configuration: defaults, TOML file, and environment overrides.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::credentials::{Credentials, origin};
use crate::policy::SessionMode;

/// Root configuration for the harness.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub llm: LlmConfig,
    /// Additional OpenAI-protocol endpoints models are detected from. The
    /// `[llm]` endpoint is always present as the backend named `default`;
    /// models from every backend are merged into one selectable list.
    #[serde(default)]
    pub backends: Vec<BackendConfig>,
    /// Several models offered as one. Empty by default: a single model then
    /// does everything.
    #[serde(default)]
    pub virtual_models: Vec<VirtualModelConfig>,
    pub session: SessionConfig,
    pub auto: AutoConfig,
    pub delegate: DelegateConfig,
    pub research: ResearchConfig,
    pub improve: ImproveConfig,
    pub limits: Limits,
    pub console: ConsoleConfig,
    pub browser: BrowserConfig,
    pub workspace: WorkspaceConfig,
    pub instructions: InstructionsConfig,
    pub skills: SkillsConfig,
    pub mcp: McpConfig,
}

/// One additional backend models are detected from.
///
/// Request-shape settings left unset are inherited from `[llm]`, so a backend
/// that behaves like the default endpoint needs only a name and a base URL.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackendConfig {
    /// Key used in model ids, as `name/model`. Must be unique and must not be
    /// `default`.
    pub name: String,
    /// OpenAI-protocol base URL, including the API prefix.
    pub base_url: String,
    /// Unset inherits the key of `[llm]` only when both are on the same server.
    pub api_key: Option<String>,
    /// Model used when this backend is selected with no explicit model.
    pub model: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub max_tokens_field: Option<String>,
    pub echo_reasoning: Option<bool>,
    /// Reasoning levels this endpoint accepts; inherits `[llm]` when unset.
    #[serde(default)]
    pub reasoning_levels: Option<Vec<String>>,
    #[serde(default)]
    pub report_usage: Option<bool>,
}

impl BackendConfig {
    /// The request shape for this backend: its own values over `[llm]`.
    pub fn resolve(&self, fallback: &LlmConfig) -> LlmConfig {
        LlmConfig {
            base_url: self.base_url.clone(),
            model: self.model.clone().unwrap_or_else(|| fallback.model.clone()),
            // A key belongs to the server it was issued for. It is shared only
            // with another path on that server, never sent to a different one.
            api_key: self.api_key.clone().or_else(|| {
                fallback.api_key.clone().filter(|_| same_origin(&self.base_url, &fallback.base_url))
            }),
            temperature: self.temperature.or(fallback.temperature),
            max_tokens: self.max_tokens.or(fallback.max_tokens),
            max_tokens_field: self
                .max_tokens_field
                .clone()
                .unwrap_or_else(|| fallback.max_tokens_field.clone()),
            echo_reasoning: self.echo_reasoning.unwrap_or(fallback.echo_reasoning),
            reasoning_levels: self
                .reasoning_levels
                .clone()
                .unwrap_or_else(|| fallback.reasoning_levels.clone()),
            report_usage: self.report_usage.unwrap_or(fallback.report_usage),
            // Timeouts, retries, and headers are endpoint plumbing: inherit.
            ..fallback.clone()
        }
    }
}

/// Several real models offered to the client as one, each in its own role.
///
/// Models are named `backend/model`, as in the model list. A role left out
/// falls back to the driver.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct VirtualModelConfig {
    /// Selectable as `virtual/<name>`.
    pub name: String,
    /// Does the work: every tool call and the final answer.
    pub driver: String,
    /// Runs `task` and `research`.
    pub subagent: Option<String>,
    /// Writes the summary when context is compacted.
    pub summariser: Option<String>,
    /// The driver's context window; falls back to `limits.context_budget`.
    pub context_budget: Option<usize>,
    /// Small models that judge when help is needed.
    pub decisions: Option<DecisionsConfig>,
    /// The model asked for help. Without it, nothing is ever escalated.
    pub advisor: Option<AdvisorConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionsConfig {
    /// Used for every decision without a model of its own.
    pub model: String,
    #[serde(default)]
    pub difficulty: Option<String>,
    #[serde(default)]
    pub stuck: Option<String>,
    /// A slower answer is ignored, and the work stays local.
    #[serde(default = "default_decision_timeout")]
    pub timeout_secs: u64,
    /// Sent as `reasoning_effort`. A model that thinks first is too slow for a
    /// one-word answer. Empty leaves the field out, for endpoints that refuse it.
    #[serde(default = "default_decision_effort")]
    pub reasoning_effort: String,
}

impl DecisionsConfig {
    /// One model for every decision, and defaults for the rest.
    pub fn for_model(id: &str) -> Self {
        Self {
            model: id.to_string(),
            difficulty: None,
            stuck: None,
            timeout_secs: default_decision_timeout(),
            reasoning_effort: default_decision_effort(),
        }
    }
}

fn default_decision_timeout() -> u64 {
    10
}

fn default_decision_effort() -> String {
    "none".into()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AdvisorConfig {
    pub model: String,
    #[serde(default = "default_calls_per_turn")]
    pub max_calls_per_turn: usize,
    #[serde(default = "default_calls_per_session")]
    pub max_calls_per_session: usize,
    /// Most tokens of the conversation one question may send.
    #[serde(default = "default_advisor_context")]
    pub max_context_tokens: usize,
}

fn default_calls_per_turn() -> usize {
    3
}

fn default_calls_per_session() -> usize {
    20
}

fn default_advisor_context() -> usize {
    6000
}

/// An OpenAI-protocol compatible chat completions endpoint.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    /// Base URL *including* the API prefix, e.g. `http://127.0.0.1:13305/v1`.
    pub base_url: String,
    pub model: String,
    /// Sent as `Authorization: Bearer <key>` when present. Optional: local
    /// servers usually do not need one.
    pub api_key: Option<String>,
    /// Sampling temperature. `None` omits it, which OpenAI reasoning models
    /// require because they reject any value but their default.
    pub temperature: Option<f32>,
    /// Output token limit. Sent under `max_tokens_field`.
    pub max_tokens: Option<u32>,
    /// Name of the request field carrying `max_tokens`. Older and local servers
    /// use `max_tokens`; OpenAI reasoning models want `max_completion_tokens`.
    pub max_tokens_field: String,
    /// Whether to send `reasoning_content` back in history. Some endpoints
    /// reject an assistant message that carries it.
    pub echo_reasoning: bool,
    /// The reasoning levels this endpoint's models accept, as `reasoning_effort`
    /// values, e.g. `["none", "low", "medium", "high"]`. Advertised to ACP
    /// clients as a `thought_level` config option; the selected level is sent
    /// as `reasoning_effort` on every request. Empty means the harness offers
    /// no level selector. The first entry is the default.
    pub reasoning_levels: Vec<String>,
    /// Ask for token counts with every streamed answer (`stream_options`).
    /// Turn it off for an endpoint that refuses the field.
    pub report_usage: bool,
    /// Total request time, including body streaming. Prefer `read_timeout_secs`
    /// for slow local models.
    pub request_timeout_secs: u64,
    /// Maximum gap between streamed chunks before the connection is abandoned.
    pub read_timeout_secs: u64,
    /// Attempts for a transient failure (429, 5xx, dropped connection) before
    /// any output has been emitted.
    pub max_retries: usize,
    /// Extra headers, e.g. for gateways that need routing hints.
    pub extra_headers: BTreeMap<String, String>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        // Defaults match a stock local Lemonade server.
        Self {
            base_url: "http://127.0.0.1:13305/v1".into(),
            model: "Inkling-2-Mini-GGUF-modelscope-UD-Q4_K_XL".into(),
            api_key: None,
            // `None` by default: TOML cannot express "omit", and inheritance
            // means a file cannot unset a non-default value. A file that wants
            // sampling sets `temperature = 0.2`.
            temperature: None,
            max_tokens: None,
            max_tokens_field: "max_tokens".into(),
            echo_reasoning: true,
            reasoning_levels: Vec::new(),
            report_usage: true,
            request_timeout_secs: 3600,
            read_timeout_secs: 120,
            max_retries: 3,
            extra_headers: BTreeMap::new(),
        }
    }
}

/// Context and iteration budgets. These are what keep a long-horizon run alive.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Maximum tool-calling iterations in a single prompt turn.
    pub max_iterations: usize,
    /// Assistant messages whose reasoning trace stays in history. Older traces
    /// are dropped: they are re-sent on every request and cost as much as the
    /// answers they led to. 0 keeps none, for endpoints that reject
    /// `reasoning_content`.
    pub keep_reasoning_messages: usize,
    /// Total context window of the model, in tokens.
    pub context_budget: usize,
    /// Compact once estimated usage exceeds this fraction of `context_budget`.
    pub compact_threshold: f32,
    /// Messages preserved verbatim at the tail when compacting.
    pub keep_recent_messages: usize,
    /// Per-tool-result cap, in bytes, before truncation.
    pub max_tool_output_bytes: usize,
    /// Wall-clock cap for a single shell command.
    pub command_timeout_secs: u64,
    /// How deep `task` subagents may nest. 0 disables delegation.
    pub subagent_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_iterations: 80,
            keep_reasoning_messages: 1,
            context_budget: 131_072,
            compact_threshold: 0.65,
            keep_recent_messages: 10,
            max_tool_output_bytes: 32 * 1024,
            command_timeout_secs: 120,
            subagent_depth: 2,
        }
    }
}

/// When a tool may run without asking the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Never ask. Intended for tests only.
    Never,
    /// Ask before writing, deleting, or running something, before the first
    /// fetch from a site, and before reading a file that usually holds secrets.
    #[default]
    OnWriteOrExecute,
    /// Ask for everything, including reads and fetches.
    Always,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConsoleConfig {
    pub approval: ApprovalPolicy,
    /// Commands that skip approval, matched as an exact command plus plain
    /// arguments. Deliberately empty by default: anything on this list runs
    /// without a prompt, and a command line passed to `sh` cannot be made safe
    /// by prefix matching alone. Add entries only for side-effect-free
    /// commands you would be comfortable running unattended.
    pub allowlist: Vec<String>,
    /// When false (the default) commands run inside a bubblewrap sandbox with
    /// every namespace unshared, so they have no network at all.
    pub allow_network: bool,
    /// More places under the home directory that commands may read, relative to
    /// it. Toolchain folders are readable anyway, everything else is hidden.
    pub home_dirs: Vec<PathBuf>,
    /// Wall-clock cap for a single command; falls back to `limits.command_timeout_secs`.
    pub timeout_secs: Option<u64>,
    /// How long to wait for the user to answer an approval prompt. On timeout
    /// the action is refused, so a turn cannot hang forever on a client that
    /// never replies.
    pub approval_timeout_secs: u64,
}

impl Default for ConsoleConfig {
    fn default() -> Self {
        Self {
            approval: ApprovalPolicy::OnWriteOrExecute,
            allowlist: Vec::new(),
            allow_network: false,
            home_dirs: Vec::new(),
            timeout_secs: None,
            approval_timeout_secs: 600,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrowserConfig {
    pub enabled: bool,
    /// Host suffixes allowed as targets, which are then fetched without asking.
    /// Empty means "any public host", each after a question.
    pub allowed_domains: Vec<String>,
    pub max_bytes: usize,
    pub timeout_secs: u64,
    /// Allow requests to loopback/private ranges. Off blocks SSRF by default.
    pub allow_private_networks: bool,
    pub user_agent: String,
    pub max_redirects: usize,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allowed_domains: Vec::new(),
            max_bytes: 2 * 1024 * 1024,
            timeout_secs: 30,
            allow_private_networks: false,
            user_agent: concat!("acp-harness/", env!("CARGO_PKG_VERSION")).into(),
            max_redirects: 5,
        }
    }
}

/// Session persistence, the *continual harness* shape.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    /// Keep sessions on disk so a client can resume them after the harness
    /// process exits.
    pub persist: bool,
    /// Where transcripts live. Defaults to
    /// `$XDG_STATE_HOME/acp-harness/sessions`.
    pub store_dir: Option<PathBuf>,
    /// The mode of a new session.
    pub mode: SessionMode,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self { persist: true, store_dir: None, mode: SessionMode::default() }
    }
}

/// Auto mode. See [`SessionMode::Auto`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutoConfig {
    /// A `backend/model` that may clear an action without asking the user.
    pub model: Option<String>,
    /// Without an answer in time, the user is asked.
    pub timeout_secs: u64,
    /// As in [`DecisionsConfig`].
    pub reasoning_effort: String,
}

impl Default for AutoConfig {
    fn default() -> Self {
        Self {
            model: None,
            timeout_secs: default_decision_timeout(),
            reasoning_effort: default_decision_effort(),
        }
    }
}

impl AutoConfig {
    pub fn decisions(&self) -> Option<DecisionsConfig> {
        Some(DecisionsConfig {
            timeout_secs: self.timeout_secs,
            reasoning_effort: self.reasoning_effort.clone(),
            ..DecisionsConfig::for_model(self.model.as_ref()?)
        })
    }
}

/// Agent-to-agent delegation: prompting another ACP agent.
///
/// Off by default. Enabling it lets a model spend money in another agent, so it
/// must be an explicit choice rather than something discovered at runtime.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct DelegateConfig {
    /// ACP agents this harness may hand work to.
    pub peers: Vec<PeerConfig>,
    /// How long a peer may take before its process is killed.
    pub timeout_secs: u64,
}

impl Default for DelegateConfig {
    fn default() -> Self {
        Self { peers: Vec::new(), timeout_secs: 600 }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PeerConfig {
    /// Name the model uses to reach this peer.
    pub name: String,
    /// One-line description shown to the model.
    pub description: String,
    /// Command that speaks ACP on stdin/stdout.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// Brute-force research: many probes in parallel, collated.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResearchConfig {
    pub enabled: bool,
    /// Most sub-questions one `research` call may fan out to.
    pub max_branches: usize,
    /// How many run at once.
    pub concurrency: usize,
    /// Wall-clock cap for one branch.
    pub branch_timeout_secs: u64,
    /// Characters of each branch's answer kept in the collated result.
    pub branch_excerpt_chars: usize,
}

impl Default for ResearchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_branches: 4,
            concurrency: 4,
            branch_timeout_secs: 240,
            branch_excerpt_chars: 1200,
        }
    }
}

/// Repeated attempts at a better score, of which the best is kept.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImproveConfig {
    pub enabled: bool,
    /// Most attempts one `improve` call may make. Each is a subagent run.
    pub max_attempts: usize,
    /// Wall-clock cap for one attempt, and for one run of the score command.
    pub attempt_timeout_secs: u64,
    /// Largest workspace that is copied for the attempts, without `.git`.
    pub max_copy_bytes: u64,
}

impl Default for ImproveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_attempts: 8,
            attempt_timeout_secs: 900,
            max_copy_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkspaceConfig {
    /// Extra roots that tools may touch beyond the session cwd.
    pub extra_roots: Vec<PathBuf>,
}

/// Project instructions read from the workspace (`AGENTS.md`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct InstructionsConfig {
    pub enabled: bool,
    /// Names looked for in each directory; the first one present is used.
    pub file_names: Vec<String>,
    /// Most bytes all loaded files may add to the system prompt together.
    /// Also bounded by an eighth of the context window.
    pub max_bytes: usize,
}

impl Default for InstructionsConfig {
    fn default() -> Self {
        Self { enabled: true, file_names: vec!["AGENTS.md".into()], max_bytes: 32 * 1024 }
    }
}

/// Agent skills: folders with a `SKILL.md`, loaded on demand.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsConfig {
    pub enabled: bool,
    /// Directories inside the workspace. A cloned repository controls these;
    /// set to `[]` to use only your own skills.
    pub workspace_dirs: Vec<PathBuf>,
    /// Your own skill directories, absolute or starting with `~/`. The only
    /// host paths outside the workspace the `skill` tool can read.
    pub user_dirs: Vec<PathBuf>,
    /// Most bytes of names and descriptions put in the system prompt.
    pub max_catalog_bytes: usize,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            workspace_dirs: vec![".agents/skills".into(), ".claude/skills".into()],
            user_dirs: vec!["~/.agents/skills".into()],
            max_catalog_bytes: 8 * 1024,
        }
    }
}

/// MCP servers the client passes in when it opens a session.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// `false` ignores them. Their tools cost context on every request.
    pub enabled: bool,
    /// Longest wait for one server to start and list its tools.
    pub connect_timeout_secs: u64,
    /// Longest wait for one tool call.
    pub tool_timeout_secs: u64,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self { enabled: true, connect_timeout_secs: 30, tool_timeout_secs: 600 }
    }
}

impl Config {
    /// Default config file location: `$XDG_CONFIG_HOME/acp-harness/config.toml`.
    pub fn default_path() -> Option<PathBuf> {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
            .map(|d| d.join("acp-harness").join("config.toml"))
    }

    /// Load from an explicit path, else the default path, else built-in defaults.
    /// Environment variables always win over the file.
    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let mut config = match explicit {
            Some(path) => Self::from_file(path)?,
            None => match Self::default_path() {
                Some(path) if path.exists() => Self::from_file(&path)?,
                _ => Self::default(),
            },
        };
        config.apply_env()?;
        Ok(config)
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        toml::from_str(&raw).with_context(|| format!("parsing config {}", path.display()))
    }

    fn apply_env(&mut self) -> Result<()> {
        if let Ok(v) = std::env::var("HARNESS_BASE_URL") {
            self.llm.base_url = v;
        }
        if let Ok(v) = std::env::var("HARNESS_MODEL") {
            self.llm.model = v;
        }
        if let Ok(v) = std::env::var("HARNESS_API_KEY") {
            // An explicitly empty value means "no key". It is kept as such, so
            // that no stored key takes its place.
            self.llm.api_key = Some(if v.trim().is_empty() { String::new() } else { v });
        }
        if let Ok(v) = std::env::var("HARNESS_ALLOW_NETWORK") {
            self.console.allow_network = parse_bool("HARNESS_ALLOW_NETWORK", &v)?;
        }
        if let Ok(v) = std::env::var("HARNESS_CONTEXT_BUDGET") {
            self.limits.context_budget = v
                .parse()
                .with_context(|| "HARNESS_CONTEXT_BUDGET must be an integer")?;
        }
        if let Ok(v) = std::env::var("HARNESS_MAX_ITERATIONS") {
            self.limits.max_iterations = v
                .parse()
                .with_context(|| "HARNESS_MAX_ITERATIONS must be an integer")?;
        }
        Ok(())
    }

    /// Fills in stored keys where neither the profile nor the environment says
    /// anything about one; an empty key says "none". Call it once the base URLs
    /// are final. Returns where each key comes from.
    pub fn apply_stored_keys(&mut self, stored: &Credentials) -> KeySources {
        let own = |key: &str| if key.is_empty() { KeySource::None } else { KeySource::Given };
        let look_up = |url: &str, key: &mut Option<String>| match key {
            Some(key) => own(key),
            None => {
                *key = stored.get(url).map(str::to_string);
                if key.is_some() { KeySource::Stored } else { KeySource::None }
            }
        };
        let main = look_up(&self.llm.base_url, &mut self.llm.api_key);
        let mut backends = Vec::new();
        for backend in &mut self.backends {
            // On the same server, the key of `[llm]` is inherited.
            let inherits =
                backend.api_key.is_none() && same_origin(&backend.base_url, &self.llm.base_url);
            backends.push(if inherits {
                main
            } else {
                look_up(&backend.base_url, &mut backend.api_key)
            });
        }
        KeySources { main, backends }
    }

    /// The session store, when persistence is enabled.
    pub fn session_store(&self) -> Option<crate::agent::session::SessionStore> {
        if !self.session.persist {
            return None;
        }
        Some(crate::agent::session::SessionStore::new(
            self.session
                .store_dir
                .clone()
                .unwrap_or_else(crate::agent::session::SessionStore::default_root),
        ))
    }

    /// The backend and model name behind a `backend/model` id. `None` when the
    /// backend is not configured.
    pub fn split_model_id<'a>(&self, id: &'a str) -> Option<(LlmConfig, &'a str)> {
        // Only the first slash separates: model names can contain more.
        let (backend, model) = id.split_once('/')?;
        if model.is_empty() {
            return None;
        }
        if backend == "default" {
            return Some((self.llm.clone(), model));
        }
        let backend = self.backends.iter().find(|entry| entry.name == backend)?;
        Some((backend.resolve(&self.llm), model))
    }

    /// A copy without API keys, for output that gets pasted into issues.
    pub fn redacted(&self) -> Self {
        let mut config = self.clone();
        let keys = std::iter::once(&mut config.llm.api_key)
            .chain(config.backends.iter_mut().map(|backend| &mut backend.api_key));
        for key in keys {
            if key.as_ref().is_some_and(|key| !key.is_empty()) {
                *key = Some("<redacted>".into());
            }
        }
        config
    }

    /// The chat completions URL derived from `llm.base_url`.
    pub fn completions_url(&self) -> String {
        format!("{}/chat/completions", self.llm.base_url.trim_end_matches('/'))
    }

    pub fn models_url(&self) -> String {
        format!("{}/models", self.llm.base_url.trim_end_matches('/'))
    }
}

/// Where the API key of an endpoint comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    None,
    /// The profile or the environment.
    Given,
    /// [`Credentials`].
    Stored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySources {
    /// The endpoint of `[llm]`.
    pub main: KeySource,
    /// In the order of [`Config::backends`].
    pub backends: Vec<KeySource>,
}

impl std::fmt::Display for KeySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::Given => "from the profile or environment",
            Self::Stored => "stored by login",
        })
    }
}

/// Whether two URLs point at the same scheme, host, and port.
fn same_origin(a: &str, b: &str) -> bool {
    matches!((origin(a), origin(b)), (Ok(a), Ok(b)) if a == b)
}

fn parse_bool(name: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => anyhow::bail!("{name} must be a boolean, got {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completions_url_normalises_trailing_slash() {
        let mut cfg = Config::default();
        cfg.llm.base_url = "http://localhost:1234/v1/".into();
        assert_eq!(cfg.completions_url(), "http://localhost:1234/v1/chat/completions");
    }

    #[test]
    fn parses_partial_toml_with_defaults() {
        let cfg: Config = toml::from_str(
            r#"
            [llm]
            base_url = "http://localhost:8080/v1"
            model = "local-model"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.llm.model, "local-model");
        assert_eq!(cfg.llm.api_key, None);
        // untouched sections keep their defaults
        assert_eq!(cfg.limits.max_iterations, 80);
        assert!(!cfg.console.allow_network);
    }

    #[test]
    fn rejects_unknown_keys() {
        let err = toml::from_str::<Config>(
            r#"
            [llm]
            model = "x"
            not_a_field = 1
            "#,
        );
        assert!(err.is_err());
    }

    fn with_backend() -> Config {
        toml::from_str(
            r#"
            [llm]
            api_key = "main-secret"
            [[backends]]
            name = "remote"
            base_url = "http://remote/v1"
            api_key = "remote-secret"
            [[virtual_models]]
            name = "local-first"
            driver = "default/small"
            [virtual_models.decisions]
            model = "default/tiny"
            [virtual_models.advisor]
            model = "remote/org/large"
            "#,
        )
        .unwrap()
    }

    #[test]
    fn virtual_models_parse_with_their_defaults() {
        let config = with_backend();
        let model = &config.virtual_models[0];
        assert_eq!(model.subagent, None);
        assert_eq!(model.decisions.as_ref().unwrap().timeout_secs, 10);
        let advisor = model.advisor.as_ref().unwrap();
        assert_eq!(
            (advisor.max_calls_per_turn, advisor.max_calls_per_session, advisor.max_context_tokens),
            (3, 20, 6000)
        );
        assert!(Config::default().virtual_models.is_empty());
    }

    #[test]
    fn model_ids_split_at_the_first_slash_only() {
        let config = with_backend();
        let (llm, model) = config.split_model_id("remote/org/large").unwrap();
        assert_eq!((llm.base_url.as_str(), model), ("http://remote/v1", "org/large"));
        assert_eq!(config.split_model_id("default/m").unwrap().1, "m");
        for bad in ["nope/m", "m", "remote/", ""] {
            assert!(config.split_model_id(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn redaction_covers_every_backend() {
        let text = toml::to_string_pretty(&with_backend().redacted()).unwrap();
        assert!(!text.contains("secret"), "{text}");
        assert_eq!(text.matches("<redacted>").count(), 2);
    }

    #[test]
    fn stored_keys_fill_only_what_is_left_open() {
        use KeySource::{Given, None as Nothing, Stored};
        let mut stored = Credentials::default();
        stored.set("https://main.test/v1", "STORED-MAIN").unwrap();
        stored.set("https://other.test/v1", "STORED-OTHER").unwrap();

        // Applies them to `[llm]` and one backend: the sources, and the keys sent.
        let apply = |main: Option<&str>, url: &str, key: Option<&str>| {
            let mut config = Config::default();
            config.llm.base_url = "https://main.test/v1".into();
            config.llm.api_key = main.map(str::to_string);
            config.backends.push(BackendConfig {
                name: "b".into(),
                base_url: url.into(),
                api_key: key.map(str::to_string),
                ..BackendConfig::default()
            });
            let sources = config.apply_stored_keys(&stored);
            let sent = |id| config.split_model_id(id).unwrap().0.api_key.unwrap_or_default();
            (sources, sent("default/m"), sent("b/m"))
        };
        let (same, other) = ("https://main.test/x", "https://other.test/v1");
        let case = |[first, second]: [KeySource; 2], main: &str, backend: &str| {
            let sources = KeySources { main: first, backends: vec![second] };
            (sources, main.to_string(), backend.to_string())
        };
        assert_eq!(
            apply(None, other, None),
            case([Stored, Stored], "STORED-MAIN", "STORED-OTHER")
        );
        assert_eq!(apply(Some("M"), other, Some("B")), case([Given, Given], "M", "B"));
        // The key of `[llm]` goes before a stored one on the same server.
        assert_eq!(apply(Some("M"), same, None), case([Given, Given], "M", "M"));
        assert_eq!(apply(None, same, None), case([Stored, Stored], "STORED-MAIN", "STORED-MAIN"));
        // An empty key means none, whatever is stored.
        assert_eq!(apply(Some(""), other, Some("")), case([Nothing, Nothing], "", ""));
        assert_eq!(apply(Some(""), same, None), case([Nothing, Nothing], "", ""));
        // Nothing is stored for this port.
        assert_eq!(
            apply(None, "https://main.test:1/v1", None),
            case([Stored, Nothing], "STORED-MAIN", "")
        );
    }

    #[test]
    fn backend_resolve_overrides_and_inherits() {
        let fallback = LlmConfig {
            base_url: "http://fallback:1/v1".into(),
            model: "fallback-model".into(),
            api_key: Some("fallback-key".into()),
            temperature: Some(0.3),
            max_tokens: Some(512),
            max_tokens_field: "max_tokens".into(),
            echo_reasoning: true,
            ..LlmConfig::default()
        };
        let backend = BackendConfig {
            name: "second".into(),
            base_url: "http://second:2/v1".into(),
            model: Some("second-model".into()),
            api_key: None,
            temperature: Some(0.7),
            ..BackendConfig::default()
        };
        let resolved = backend.resolve(&fallback);
        // Own values win.
        assert_eq!(resolved.base_url, "http://second:2/v1");
        assert_eq!(resolved.model, "second-model");
        assert_eq!(resolved.temperature, Some(0.7));
        // Inherited when unset.
        assert_eq!(resolved.max_tokens, Some(512));
        assert_eq!(resolved.max_tokens_field, "max_tokens");
        assert!(resolved.echo_reasoning);
        // The key is not a request-shape setting: another host never gets it.
        assert_eq!(resolved.api_key, None);
        let same_server =
            BackendConfig { base_url: "http://fallback:1/other/v1".into(), ..backend };
        assert_eq!(same_server.resolve(&fallback).api_key.as_deref(), Some("fallback-key"));
        // The fallback is untouched.
        assert_eq!(fallback.model, "fallback-model");
    }
}
