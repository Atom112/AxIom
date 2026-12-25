//! AxIom v2 core: wire types, errors, configuration, events, and traits.
//!
//! This crate is the single source of truth for every language boundary. Bindings must reuse
//! these types, defaults, and validation functions instead of duplicating policy.

pub mod config;
pub mod error;
pub mod event;
pub mod model;
pub mod schema;
pub mod telemetry;
pub mod traits;

pub use config::{
    ActionConfig, ActionRiskConfig, AgentProfile, ApprovalPolicyConfig, BridgeConfig,
    ContextBudget, HookConfig, HookKind, HookResponse, MAX_HISTORY_BYTES, MAX_HISTORY_IMAGE_BYTES,
    MAX_IMAGE_BYTES, MAX_IMAGES_PER_MESSAGE, MAX_MESSAGE_IMAGE_BYTES, MAX_SESSION_CONTEXT_BYTES,
    MAX_TOOL_PROGRESS_DELTA_BYTES, MAX_TURN_IMAGE_BYTES, MAX_TURN_INPUT_BYTES, ProfileOverrides,
    ProviderConfig, ProviderKind, RetryConfig, RuntimeConfig, SessionConfig, SpawnArgs, TurnInput,
    TurnPolicy,
};
pub use error::{AxiomError, ErrorCode, ProviderError, Result, ToolError};
pub use event::{Event, EventBatch, EventKind, HookRequestData};
pub use model::{
    ALLOWED_IMAGE_MEDIA_TYPES, ChatRequest, ChunkStream, ContentPart, FinishReason,
    GenerationParams, HookId, HookRequestId, ImageDetail, ImagePart, ImageSource, InvocationId,
    MAX_SAFE_ID, Message, RequestId, Role, SessionId, StreamChunk, ToolCall, ToolOutput, ToolSpec,
    TurnId, Usage, base64_decoded_len, check_wire_id,
};
pub use traits::{
    IterationContext, ProgressSink, PromptSource, Provider, SessionStore, Tool, ToolContext,
    ToolProgress, ToolProvider, TurnContext, TurnHook,
};

/// Event/config JSON schema version.
pub const SCHEMA_VERSION: u32 = 2;

/// Stable C ABI version.
pub const ABI_VERSION: u32 = 1;
