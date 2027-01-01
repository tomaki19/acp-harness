//! A local, sandboxed AI agent harness.
//!
//! Layering, top to bottom:
//!
//! * [`acp`] — Agent Client Protocol transport. Knows nothing about how a turn
//!   is produced, only how to carry one.
//! * [`agent`] — the loop: model turn, tool execution, context upkeep
//!   (compaction and externalised notes).
//! * [`tools`] — filesystem, console, and browser capabilities.
//! * [`mcp`] — tools of the MCP servers a client passes in.
//! * [`policy`] — path containment and approval rules.
//! * [`llm`] — an OpenAI-protocol client, streaming or blocking.
//! * `http` — what the HTTP clients have in common.
//! * [`config`] — defaults, TOML, environment overrides.
//! * [`credentials`] — API keys stored once per server.

pub mod acp;
pub mod acp_client;
pub mod agent;
pub mod config;
pub mod credentials;
mod http;
pub mod llm;
pub mod mcp;
pub mod policy;
pub mod tools;

pub use config::Config;
