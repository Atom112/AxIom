//! Core trait contracts implemented by providers, tools, stores, and runtime extensions.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::config::MAX_TOOL_PROGRESS_DELTA_BYTES;
use crate::error::{AxiomError, ProviderError, Result, ToolError};
use crate::model::{
    ChatRequest, ChunkStream, InvocationId, Message, SessionId, StreamChunk, ToolCall, ToolOutput,
    ToolSpec, TurnId,
};

/// Sink that emits progress deltas for one active tool invocation.
pub trait ProgressSink: Send + Sync {
    /// Emits one text delta. Returns `invalid_state` with message `tool_progress_queue_full`
    /// when the progress queue is full (the host must yield and retry the same delta).
    fn emit(&self, delta: &str) -> Result<()>;
}

/// Validates a progress delta shared by every `ToolProgress` implementation.
fn validate_delta(delta: &str) -> Result<()> {
    if delta.is_empty() {
        return Err(AxiomError::invalid_argument("tool progress delta is empty"));
    }
    if delta.len() > MAX_TOOL_PROGRESS_DELTA_BYTES {
        return Err(AxiomError::invalid_argument(
            "tool progress delta exceeds maximum size",
        ));
    }
    Ok(())
}

/// Per-invocation progress handle handed to tools. `silent()` is for tests and contexts
/// with no progress channel; `emit` on it returns `invalid_state`.
#[derive(Clone, Default)]
pub struct ToolProgress {
    sink: Option<Arc<dyn ProgressSink>>,
}

impl std::fmt::Debug for ToolProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolProgress")
            .field("available", &self.sink.is_some())
            .finish()
    }
}

impl ToolProgress {
    /// Creates a handle with no progress channel; every `emit` fails with `invalid_state`.
    pub fn silent() -> Self {
        Self { sink: None }
    }

    /// Creates a handle backed by `sink`.
    pub fn new(sink: Arc<dyn ProgressSink>) -> Self {
        Self { sink: Some(sink) }
    }

    /// Emits one progress delta for the current invocation.
    ///
    /// # Errors
    ///
    /// Returns `invalid_argument` when `delta` is empty or larger than
    /// `MAX_TOOL_PROGRESS_DELTA_BYTES`, `invalid_state` when no progress channel is attached or
    /// the queue is full (`tool_progress_queue_full`; yield and retry the same delta).
    pub fn emit(&self, delta: &str) -> Result<()> {
        validate_delta(delta)?;
        let Some(sink) = &self.sink else {
            return Err(AxiomError::invalid_state("tool progress is not available"));
        };
        sink.emit(delta)
    }
}

/// Context handed to every tool invocation.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub invocation_id: InvocationId,
    pub tool_call_id: String,
    pub cancel: CancellationToken,
    pub progress: ToolProgress,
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

    async fn call(
        &self,
        args: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError>;
}

/// Persistent session store extension.
#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn load(&self, id: SessionId) -> std::result::Result<Vec<Message>, AxiomError>;
    async fn append(&self, id: SessionId, msgs: &[Message]) -> std::result::Result<(), AxiomError>;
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
