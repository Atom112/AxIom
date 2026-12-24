//! Structured observability constants shared by core, providers, and runtime.
//!
//! Span hierarchy: `axiom.session -> axiom.turn -> axiom.iteration -> axiom.provider / axiom.tool`.
//! Only allow-listed metadata fields may be recorded; message content, tool arguments/results,
//! signatures, API keys, and headers are never logged.

/// Unified tracing target for every AxIom structured event/span.
pub const TARGET: &str = "axiom";

/// Span name constants.
pub const SPAN_SESSION: &str = "axiom.session";
pub const SPAN_TURN: &str = "axiom.turn";
pub const SPAN_ITERATION: &str = "axiom.iteration";
pub const SPAN_PROVIDER: &str = "axiom.provider";
pub const SPAN_TOOL: &str = "axiom.tool";

/// Fields permitted on AxIom spans and log records.
pub const ALLOWED_FIELDS: &[&str] = &[
    "session_id",
    "parent_session_id",
    "child_session_id",
    "turn_id",
    "invocation_id",
    "request_id",
    "parent_invocation_id",
    "iteration",
    "provider_id",
    "model",
    "tool_name",
    "attempt",
    "delay_ms",
    "duration_ms",
    "input_tokens",
    "output_tokens",
    "dropped_messages",
    "budget_tokens",
    "status",
    "error_code",
    "level",
    "target",
    "message",
];

/// Returns true when a field name is on the metadata allow-list.
pub fn is_allowed_field(name: &str) -> bool {
    ALLOWED_FIELDS.contains(&name)
}
