//! Core trait contracts implemented by providers, tools, stores, and runtime extensions.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::{AxiomError, ProviderError, Result, ToolError};
use crate::model::{
    ChatRequest, ChunkStream, InvocationId, Message, SessionId, StreamChunk, ToolCall, ToolOutput,
    ToolSpec, TurnId,
};

/// Context handed to every tool invocation.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub invocation_id: InvocationId,
    pub tool_call_id: String,
    pub cancel: CancellationToken,
}

/// Context for turn-scoped extension calls.
#[derive(Debug, Clone)]
pub struct TurnContext {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub cancel: CancellationToken,
}

/// Context for iteration-scoped extension hooks.
#[derive(Debug, Clone)]
pub struct IterationContext {
    pub turn: TurnContext,
    pub iteration: u32,
}

/// Custom model provider. The runtime owns retry and cancellation semantics.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Stable provider identifier (matches `ProviderConfig::id`).
    fn id(&self) -> &str;

    /// Opens a streaming chat completion. Must yield exactly one `Usage` (before `Finish`) and a
    /// final `Finish` chunk only after reading the provider's end marker.
    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> std::result::Result<ChunkStream, ProviderError>;
}

/// A Rust-hosted tool.
#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    async fn call(&self, args: Value, ctx: ToolContext) -> std::result::Result<ToolOutput, ToolError>;
}

/// Persistent session store extension.
#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn load(&self, id: SessionId) -> std::result::Result<Vec<Message>, AxiomError>;
    async fn append(
        &self,
        id: SessionId,
        msgs: &[Message],
    ) -> std::result::Result<(), AxiomError>;
    async fn delete(&self, id: SessionId) -> std::result::Result<(), AxiomError>;
}

/// Contributes temporary system/user prompt fragments at the start of a turn.
#[async_trait]
pub trait PromptSource: Send + Sync {
    async fn contribute(&self, ctx: &TurnContext) -> Result<Vec<Message>>;
}

/// Dynamically provides tools for a turn.
#[async_trait]
pub trait ToolProvider: Send + Sync {
    async fn tools(&self, ctx: &TurnContext) -> Result<Vec<Arc<dyn Tool>>>;
}

/// Turn lifecycle hook.
#[async_trait]
pub trait TurnHook: Send + Sync {
    async fn before_iteration(&self, ctx: &IterationContext, req: &mut ChatRequest) -> Result<()>;

    async fn on_tool_call(
        &self,
        ctx: &ToolContext,
        call: &mut ToolCall,
    ) -> Result<Option<ToolOutput>>;

    async fn after_iteration(&self, ctx: &IterationContext, messages: &[Message]) -> Result<()>;
}

/// Re-exported stream item alias for convenience.
pub type Chunk = StreamChunk;
