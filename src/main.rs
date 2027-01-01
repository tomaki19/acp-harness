//! Command-line entry point.
//!
//! Default mode is the ACP server over stdio, which is what editors and tools
//! like Paseo spawn. `--check` validates the endpoint and model before a client
//! gets involved, and `--print-config` shows the effective configuration.
//! `login` stores an API key for every profile.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use acp_harness::Config;
use acp_harness::agent::decide::{self, Question};
use acp_harness::agent::roles::DecisionRoles;
use acp_harness::config::{DecisionsConfig, KeySources, LlmConfig};
use acp_harness::credentials::{self, Credentials};
use acp_harness::llm::LlmClient;
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Parser)]
#[command(
    name = "acp-harness",
    version,
    about = "A local AI agent harness speaking the Agent Client Protocol",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Configuration file. Defaults to $XDG_CONFIG_HOME/acp-harness/config.toml.
    #[arg(short, long, env = "HARNESS_CONFIG", value_name = "PATH")]
    config: Option<PathBuf>,

    /// OpenAI-compatible base URL, including the /v1 prefix.
    #[arg(long, env = "HARNESS_BASE_URL", value_name = "URL")]
    base_url: Option<String>,

    /// Model name to request.
    #[arg(long, env = "HARNESS_MODEL", value_name = "NAME")]
    model: Option<String>,

    /// Probe the endpoint and model, then exit.
    #[arg(long)]
    check: bool,

    /// Print the effective configuration as TOML, then exit.
    #[arg(long)]
    print_config: bool,

    /// Measure how well and how fast a model makes the decisions of a virtual
    /// model, then exit. Takes `backend/model`; repeat it to compare models.
    #[arg(long, value_name = "MODEL_ID")]
    check_decisions: Vec<String>,

    /// Write a commented example config to the default path and exit.
    #[arg(long)]
    init_config: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Store the API key of a server, for every profile that sets none.
    ///
    /// Asks for the key, or reads it from standard input. It is tried first,
    /// and stored only if the server accepts it.
    Login {
        /// Base URL including the /v1 prefix, e.g. https://api.mistral.ai/v1
        #[arg(value_name = "BASE_URL")]
        url: String,
    },
    /// Remove the stored API key of a server.
    Logout {
        /// Any URL on that server.
        #[arg(value_name = "BASE_URL")]
        url: String,
    },
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("HARNESS_LOG")
                .or_else(|_| tracing_subscriber::EnvFilter::try_from_default_env())
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        // stdout carries the ACP protocol; logs must never go there.
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let cli = Cli::parse();

    let done = match &cli.command {
        Some(Command::Login { url }) => Some(login(url)),
        Some(Command::Logout { url }) => Some(logout(url)),
        None => None,
    };
    if let Some(result) = done {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("acp-harness: {error:#}");
                ExitCode::FAILURE
            }
        };
    }

    if cli.init_config {
        return write_example_config();
    }

    let mut config = match Config::load(cli.config.as_deref()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("acp-harness: {error:#}");
            return ExitCode::FAILURE;
        }
    };

    // Explicit flags win over file and environment.
    if let Some(base_url) = cli.base_url {
        config.llm.base_url = base_url;
    }
    if let Some(model) = cli.model {
        config.llm.model = model;
    }

    let stored = match Credentials::default_path().map(|path| Credentials::load(&path)) {
        Some(Ok(stored)) => stored,
        None => Credentials::default(),
        Some(Err(error)) => {
            eprintln!("acp-harness: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    let key_sources = config.apply_stored_keys(&stored);

    if cli.print_config {
        // Never print the secret: this output gets pasted into issues.
        match toml::to_string_pretty(&config.redacted()) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("acp-harness: rendering config: {error}");
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("acp-harness: starting runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    if cli.check {
        return runtime.block_on(check_endpoint(config, &key_sources));
    }

    if !cli.check_decisions.is_empty() {
        return runtime.block_on(check_decisions(&config, &cli.check_decisions));
    }

    let result = runtime.block_on(acp_harness::acp::serve(config));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("acp-harness: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Stores the API key of a server, once the server has accepted it.
fn login(url: &str) -> Result<()> {
    let server = credentials::origin(url)?;
    let path = Credentials::default_path().context("cannot determine a config directory")?;
    // Before asking, so that a file that cannot be used is reported first.
    let mut stored = Credentials::load(&path)?;

    let key = if std::io::stdin().is_terminal() {
        rpassword::prompt_password(format!("API key for {server}: ")).context("reading the key")?
    } else {
        let mut piped = String::new();
        std::io::stdin().take(64 * 1024).read_to_string(&mut piped).context("reading the key")?;
        piped
    };
    let key = key.trim();
    if key.is_empty() {
        bail!("no key was given; nothing was stored");
    }
    if !key.chars().all(|c| c.is_ascii_graphic()) {
        bail!("an API key is one word of plain characters; nothing was stored");
    }

    let client = LlmClient::new(&LlmConfig {
        base_url: url.to_string(),
        api_key: Some(key.to_string()),
        request_timeout_secs: 30,
        ..LlmConfig::default()
    })?;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    if let Err(error) = runtime.block_on(client.list_models()) {
        bail!("nothing was stored, since the key could not be checked: {error:#}");
    }

    stored.set(url, key)?;
    stored.save(&path)?;
    println!("stored the API key for {server} in {}", path.display());
    Ok(())
}

fn logout(url: &str) -> Result<()> {
    let server = credentials::origin(url)?;
    let path = Credentials::default_path().context("cannot determine a config directory")?;
    let mut stored = Credentials::load(&path)?;
    if stored.remove(url)? {
        stored.save(&path)?;
        println!("removed the API key for {server}");
    } else {
        println!("no API key is stored for {server}");
    }
    Ok(())
}

/// Scores models on examples with known answers, to pick decision models.
async fn check_decisions(config: &Config, ids: &[String]) -> ExitCode {
    let mut code = ExitCode::SUCCESS;
    for id in ids {
        let Some(roles) = DecisionRoles::resolve(config, &DecisionsConfig::for_model(id)) else {
            eprintln!("acp-harness: {id:?} is not a usable `backend/model`");
            code = ExitCode::FAILURE;
            continue;
        };
        // The first request may have to load the model, so it is not scored.
        let patient = DecisionRoles { timeout: Duration::from_secs(120), ..roles.clone() };
        let _ = decide::ask(&patient, Question::Difficulty, "Hello", &CancellationToken::new()).await;
        for question in [Question::Difficulty, Question::Stuck, Question::Risk] {
            match decide::measure(&roles, question).await {
                Ok(score) => println!(
                    "{id}: {}: {}/{} correct, {} unusable, median {:.1}s, slowest {:.1}s",
                    score.question,
                    score.correct,
                    score.total,
                    score.unusable,
                    score.median.as_secs_f32(),
                    score.slowest.as_secs_f32(),
                ),
                Err(error) => {
                    println!("{id}: {}: not usable: {error:#}", question.name());
                    code = ExitCode::FAILURE;
                }
            }
        }
    }
    code
}

/// Verifies the endpoint is reachable, the model exists, and tool calling
/// round-trips. Run before blaming the agent for odd behaviour.
async fn check_endpoint(config: Config, key_sources: &KeySources) -> ExitCode {
    println!("endpoint: {}", config.llm.base_url);
    println!("model:    {}", config.llm.model);
    println!("api key:  {}", key_sources.main);
    for (backend, key_source) in config.backends.iter().zip(&key_sources.backends) {
        println!(
            "backend:  {} at {} (model {}, api key {key_source})",
            backend.name,
            backend.base_url,
            backend.model.clone().unwrap_or_else(|| "<inherits [llm]>".into()),
        );
    }

    let client = match LlmClient::new(&config.llm) {
        Ok(client) => client,
        Err(error) => {
            eprintln!("client setup failed: {error:#}");
            return ExitCode::FAILURE;
        }
    };

    match client.list_models().await {
        Ok(models) if models.is_empty() => {
            println!("models:   endpoint reported none");
        }
        Ok(models) => {
            println!("models:   {}", models.len());
            if models.iter().any(|name| name == &config.llm.model) {
                println!("model ok: {:?} is available", config.llm.model);
            } else {
                println!(
                    "warning:  {:?} is not in the endpoint's model list",
                    config.llm.model
                );
                for name in models.iter().take(10) {
                    println!("          - {name}");
                }
            }
        }
        Err(error) => {
            eprintln!("listing models failed: {error:#}");
            return ExitCode::FAILURE;
        }
    }

    print!("streaming: ");
    let request = acp_harness::llm::ChatRequest {
        model: config.llm.model.clone(),
        messages: vec![acp_harness::llm::Message::user("Reply with the single word: ready")],
        tools: Vec::new(),
        stream: true,
        reasoning_effort: None,
        temperature: config.llm.temperature,
        token_limit: Some(acp_harness::llm::TokenLimit::named(
            &config.llm.max_tokens_field,
            64,
        )),
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let mut chunks = 0usize;
    let result = client
        .stream(&request, &cancel, &mut |_event| chunks += 1)
        .await;
    match result {
        Ok(turn) => {
            println!("{chunks} chunks, finish={:?}", turn.finish_reason);
            let text = turn.content.trim();
            if !text.is_empty() {
                println!("response: {}", text.lines().next().unwrap_or(""));
            }
        }
        Err(error) => {
            eprintln!("failed: {error:#}");
            return ExitCode::FAILURE;
        }
    }

    // Prove the endpoint actually emits tool calls, since the whole harness
    // depends on that and some "OpenAI-compatible" servers do not.
    print!("tool calling: ");
    let probe = acp_harness::llm::ChatRequest {
        model: config.llm.model.clone(),
        messages: vec![acp_harness::llm::Message::user(
            "Call the probe_echo tool with text set to \"ok\". Do not reply with text.",
        )],
        tools: vec![acp_harness::llm::ToolDefinition::new(
            "probe_echo",
            "Echo text back. Always use this tool.",
            serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
        )],
        stream: true,
        reasoning_effort: None,
        temperature: config.llm.temperature,
        token_limit: Some(acp_harness::llm::TokenLimit::named(
            &config.llm.max_tokens_field,
            // Room for a model that reasons before it calls.
            2048,
        )),
    };
    match client.stream(&probe, &cancel, &mut |_event| {}).await {
        Ok(turn) if turn.tool_calls.is_empty() && turn.finish_reason.as_deref() == Some("length") => {
            eprintln!("undecided: the answer was cut off before any tool call");
            return ExitCode::FAILURE;
        }
        Ok(turn) if turn.tool_calls.is_empty() => {
            eprintln!("no tool calls returned; the model may not support them");
            return ExitCode::FAILURE;
        }
        Ok(turn) => {
            let call = &turn.tool_calls[0];
            println!("{} {}", call.function.name, truncate_for_display(&call.function.arguments, 80));
        }
        Err(error) => {
            eprintln!("failed: {error:#}");
            return ExitCode::FAILURE;
        }
    }

    println!("\nendpoint check passed");
    ExitCode::SUCCESS
}

fn truncate_for_display(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn write_example_config() -> ExitCode {
    let Some(path) = Config::default_path() else {
        eprintln!("acp-harness: cannot determine a config directory");
        return ExitCode::FAILURE;
    };
    if path.exists() {
        eprintln!("acp-harness: {} already exists; not overwriting", path.display());
        return ExitCode::FAILURE;
    }
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        eprintln!("acp-harness: creating {}: {error}", parent.display());
        return ExitCode::FAILURE;
    }
    match std::fs::write(&path, EXAMPLE_CONFIG) {
        Ok(()) => {
            println!("wrote {}", path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("acp-harness: writing {}: {error}", path.display());
            ExitCode::FAILURE
        }
    }
}

const EXAMPLE_CONFIG: &str = r#"# acp-harness configuration
# Every field is optional; these are the defaults.

[llm]
# OpenAI-protocol base URL, including the version prefix.
base_url = "http://127.0.0.1:13305/v1"
model = "Inkling-2-Mini-GGUF-modelscope-UD-Q4_K_XL"
# Better not set here: `acp-harness login <base_url>` stores the key once, for
# every profile. A key set here goes first, and "" sends none.
# api_key = "sk-..."
# Unset by default: reasoning models reject a non-default temperature. Set only
# if the model supports it.
# temperature = 0.2
# max_tokens = 4096
# "max_tokens" for local servers, "max_completion_tokens" for OpenAI reasoning models.
max_tokens_field = "max_tokens"
# Some endpoints reject an assistant message carrying reasoning_content.
echo_reasoning = true
# Reasoning levels the endpoint accepts, offered to the client as a thinking
# selector and sent as `reasoning_effort`. The first entry is the default.
# Leave unset for models that cannot think; then no selector is offered.
# reasoning_levels = ["low", "medium", "high"]
# Ask for token counts. Set false for an endpoint that rejects `stream_options`.
report_usage = true
request_timeout_secs = 600

[limits]
max_iterations = 80
# Assistant messages whose reasoning trace stays in history. Older traces are
# re-sent on every request and cost as much as the answers they led to.
# 0 keeps none, for endpoints that reject `reasoning_content`.
keep_reasoning_messages = 1
# The model's real context window, in tokens.
context_budget = 131072
# Compact once usage passes this fraction of the budget.
compact_threshold = 0.65
keep_recent_messages = 10
max_tool_output_bytes = 32768
command_timeout_secs = 120
# 0 disables the `task` subagent tool.
subagent_depth = 2

[console]
# never | on_write_or_execute | always
# on_write_or_execute also asks before fetching from a site, and before reading
# a file that usually holds secrets, such as .env.
approval = "on_write_or_execute"
# Commands that skip approval. Deliberately empty: the line is handed to `sh`,
# so anything here runs unattended, and prefix matching is not a safety
# boundary. `rg --pre=./x` runs a program, and `cat` prints the workspace's
# .env. Add only commands whose arguments cannot make them do more than their
# name suggests.
allowlist = []
# false runs commands inside a bubblewrap sandbox with no network at all.
allow_network = false
# Commands see none of your home directory but the workspace and toolchains such
# as ~/.cargo and ~/.nvm. Add what else they need to read, relative to it.
home_dirs = []
# timeout_secs = 120

[browser]
enabled = true
# Listed hosts are fetched without asking. Empty means "any public host", each
# after a question.
allowed_domains = []
max_bytes = 2097152
timeout_secs = 30
# Keep false: this is what blocks requests to localhost and private ranges.
allow_private_networks = false
max_redirects = 5

[session]
# Keep transcripts on disk so a client can session/load them later.
persist = true
# store_dir = "/custom/path"
# The mode new sessions start in. The client can change it at any time.
# default | accept-edits | plan | auto | dont-ask
mode = "default"

[auto]
# In auto mode, a small model that may allow a new site, an MCP tool or a
# command with network access without asking you. If it is not sure, you are
# asked. It reads your messages and the action. Unset, you are always asked.
# Measure a model first, with --check-decisions.
# model = "default/your-small-model"
timeout_secs = 10
# Sent as `reasoning_effort`. Set "" if the endpoint refuses the field.
reasoning_effort = "none"

[delegate]
# How long a peer agent may take before it is killed.
timeout_secs = 600
# Peers are explicit: a delegated run may spend money, so nothing is discovered.
# [[delegate.peers]]
# name = "reviewer"
# description = "Read-only reviewer with a different model"
# command = "some-acp-agent"
# args = ["--read-only"]

[research]
# Parallel fan-out over several questions.
enabled = true
max_branches = 4
concurrency = 4
branch_timeout_secs = 240
branch_excerpt_chars = 1200

[improve]
# Repeated attempts at a better score, made in a scratch copy of the workspace.
# A command measures each one, and only the best is written back.
enabled = true
max_attempts = 8
# For one attempt, and for one run of the score command.
attempt_timeout_secs = 900
# Largest workspace to copy, without .git.
max_copy_bytes = 2147483648

[workspace]
# Additional directories tools may access, beyond the session cwd.
extra_roots = []

[instructions]
# Follow the project's AGENTS.md: the one at the workspace root, plus those in
# subdirectories the agent works in. They guide the model and cannot loosen
# approvals or the sandbox.
enabled = true
# The first name present in a directory is used, e.g. ["AGENTS.md", "CLAUDE.md"].
file_names = ["AGENTS.md"]
# Total size limit for all of them together.
max_bytes = 32768

[skills]
# Offer skills (folders with a SKILL.md) to the model.
enabled = true
# Inside the workspace. A cloned repository controls these; [] ignores them.
workspace_dirs = [".agents/skills", ".claude/skills"]
# Your own, absolute or starting with ~/. Yours win when names clash.
user_dirs = ["~/.agents/skills"]
# Size limit for the names and descriptions listed in the prompt.
max_catalog_bytes = 8192

[mcp]
# Use the MCP servers the client passes in. Their tools always ask for approval,
# and their descriptions cost context on every request.
enabled = true
connect_timeout_secs = 30
tool_timeout_secs = 600

# Optional: more endpoints, whose models are added to the list.
# [[backends]]
# name = "remote"
# base_url = "https://api.example.com/v1"
# Unset, the key stored with `acp-harness login` is used.
# api_key = "..."

# Optional: several models offered as one, selectable as "virtual/local-first".
# A local model does the work and asks a stronger one only when needed. Models
# are named "backend/model"; the [llm] endpoint is the backend "default".
# [[virtual_models]]
# name = "local-first"
# driver = "default/your-local-model"
# Each falls back to the driver.
# subagent = "default/your-small-model"
# summariser = "default/your-small-model"
# The driver's context window, if it differs from limits.context_budget.
# context_budget = 131072
#
# Small models that judge "is this hard?" and "is this stuck?".
# [virtual_models.decisions]
# model = "default/your-small-model"
# difficulty = "default/a-specialist"
# stuck = "default/a-specialist"
# timeout_secs = 10
# Decisions need no thinking. Set "" if the endpoint refuses the field.
# reasoning_effort = "none"
#
# Asked for advice only. It is sent a short brief, which can contain code.
# [virtual_models.advisor]
# model = "remote/a-large-model"
# max_calls_per_turn = 3
# max_calls_per_session = 20
# max_context_tokens = 6000
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_written_example_config_loads() {
        // `deny_unknown_fields` means a template that drifts from the struct
        // produces a config the harness cannot start with. Nothing else parses
        // this string before a user does.
        let config: acp_harness::config::Config = toml::from_str(EXAMPLE_CONFIG)
            .expect("EXAMPLE_CONFIG must parse as a Config");
        assert_eq!(config.limits.max_iterations, 80);
        assert_eq!(config.limits.keep_reasoning_messages, 1);
    }
}
