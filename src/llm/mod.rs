//! OpenAI-protocol compatible model access.

pub mod client;
pub mod types;

pub use client::{CANCELLED, LlmClient, LlmEvent, UsageMeter};
pub use types::{
    AssistantTurn, ChatRequest, FunctionCall, Message, TokenLimit, ToolCall, ToolDefinition,
    Usage,
};
