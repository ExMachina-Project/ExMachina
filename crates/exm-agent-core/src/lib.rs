//! Shared protocol and provider contracts for ExMachina agents.
//!
//! Product-specific prompts, tools, workspace access, approval flows and
//! persistence remain in the applications that implement this contract.

mod context;
mod engine;
pub mod openai;
mod prompt;
mod protocol;
mod tools;

pub use context::{ContextAssembler, ContextAssembly, ContextBlock};
pub use engine::{
    AgentEngine, AgentEngineCompletion, AgentEngineConfig, AgentEngineError, AgentEngineEvent,
    AgentEngineReply, AgentToolExecutor, CancellationToken, ModelCandidate, ToolExecutionKind,
};
pub use prompt::{PromptConfig, PromptFragment};
pub use protocol::{
    ChatMessage, ChatRequest, ChatResponse, LlmProvider, StreamDelta, ToolCall, ToolSpec,
};
pub use tools::{AgentTool, RegistryExecutor, ToolRegistry, ToolRegistryError};
