//! Session event envelope and typed payloads (schema v1).

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::config::{ActionRiskConfig, AgentProfile, HookKind};
use crate::error::{AxiomError, ProviderError};
use crate::model::{
    ChatRequest, HookId, HookRequestId, InvocationId, Message, RequestId, SessionId, ToolCall,
    ToolOutput, TurnId, Usage, check_wire_id,
};

/// Data for `session.created`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionCreatedData {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<SessionId>,
    pub profile: AgentProfile,
}

/// Data for `turn.started`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnStartedData {
    pub turn_id: TurnId,
}

/// Data for `iteration.started`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IterationStartedData {
    pub turn_id: TurnId,
    pub iteration: u32,
}

/// Data for `text.delta` and `reasoning.delta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeltaData {
    pub delta: String,
}

/// Data for `message.completed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MessageCompletedData {
    pub message: Message,
}

/// Data for `tool.invocation_requested`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolInvocationRequestedData {
    pub invocation_id: InvocationId,
    pub tool_call_id: String,
    pub tool_name: String,
    pub arguments: Value,
}

/// Data for `tool.progress`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ToolProgressData {
    pub invocation_id: InvocationId,
    pub tool_call_id: String,
    pub delta: String,
}

/// Data for `tool.completed`; `ToolOutput` fields are flattened into `data`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCompletedData {
    pub invocation_id: InvocationId,
    pub tool_call_id: String,
    #[serde(flatten)]
    pub output: ToolOutput,
}

impl JsonSchema for ToolCompletedData {
    fn schema_name() -> Cow<'static, str> {
        "ToolCompletedData".into()
    }
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let invocation = serde_json::to_value(generator.subschema_for::<InvocationId>()).unwrap();
        let error = serde_json::to_value(generator.subschema_for::<AxiomError>()).unwrap();
        let value = serde_json::json!({
            "type": "object",
            "properties": {
                "invocation_id": invocation,
                "tool_call_id": { "type": "string" }
            },
            "required": ["invocation_id", "tool_call_id"],
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "is_error": { "const": false },
                        "result": {},
                        "invocation_id": invocation,
                        "tool_call_id": { "type": "string" }
                    },
                    "required": ["is_error", "result"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "is_error": { "const": true },
                        "error": error,
                        "invocation_id": invocation,
                        "tool_call_id": { "type": "string" }
                    },
                    "required": ["is_error", "error"],
                    "additionalProperties": false
                }
            ]
        });
        Schema::try_from(value).expect("valid tool completed schema")
    }
}

/// Data for `hook.request` (host hooks only). `payload` is the kind-specific hook input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookRequestData {
    pub hook_id: HookId,
    pub request_id: HookRequestId,
    pub kind: HookKind,
    pub payload: Value,
}

impl JsonSchema for HookRequestData {
    fn schema_name() -> Cow<'static, str> {
        "HookRequestData".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let hook_id = serde_json::to_value(generator.subschema_for::<HookId>()).unwrap();
        let request_id = serde_json::to_value(generator.subschema_for::<HookRequestId>()).unwrap();
        let kind_schema = serde_json::to_value(generator.subschema_for::<HookKind>()).unwrap();
        let tool_call = serde_json::to_value(generator.subschema_for::<ToolCall>()).unwrap();
        let message = serde_json::to_value(generator.subschema_for::<Message>()).unwrap();
        let chat_request = serde_json::to_value(generator.subschema_for::<ChatRequest>()).unwrap();
        let risk = serde_json::to_value(generator.subschema_for::<ActionRiskConfig>()).unwrap();
        let invocation_id =
            serde_json::to_value(generator.subschema_for::<InvocationId>()).unwrap();
        let empty_payload = serde_json::json!({
            "type": "object",
            "additionalProperties": false
        });
        let iteration = serde_json::json!({
            "type": "integer",
            "minimum": 1,
            "maximum": crate::model::MAX_SAFE_ID
        });
        let invocation_payload = serde_json::json!({
            "type": "object",
            "properties": {
                "invocation_id": invocation_id,
                "tool_call_id": { "type": "string" },
                "call": tool_call
            },
            "required": ["invocation_id", "tool_call_id", "call"],
            "additionalProperties": false
        });
        let approval_payload = serde_json::json!({
            "type": "object",
            "properties": {
                "invocation_id": invocation_id,
                "tool_call_id": { "type": "string" },
                "call": tool_call,
                "approval": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "risk": risk
                    },
                    "required": ["title", "risk"],
                    "additionalProperties": false
                }
            },
            "required": ["invocation_id", "tool_call_id", "call", "approval"],
            "additionalProperties": false
        });
        let before_payload = serde_json::json!({
            "type": "object",
            "properties": {
                "iteration": iteration,
                "request": chat_request
            },
            "required": ["iteration", "request"],
            "additionalProperties": false
        });
        let after_payload = serde_json::json!({
            "type": "object",
            "properties": {
                "iteration": iteration,
                "messages": { "type": "array", "items": message }
            },
            "required": ["iteration", "messages"],
            "additionalProperties": false
        });
        let variant = |kind: &str, payload: Value| {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "hook_id": hook_id,
                    "request_id": request_id,
                    "kind": { "allOf": [kind_schema, { "const": kind }] },
                    "payload": payload
                },
                "required": ["hook_id", "request_id", "kind", "payload"],
                "additionalProperties": false
            })
        };
        let variants = vec![
            variant("prompt_source", empty_payload.clone()),
            variant("tool_provider", empty_payload),
            variant("before_iteration", before_payload),
            variant("on_tool_call", invocation_payload),
            variant("on_tool_call", approval_payload),
            variant("after_iteration", after_payload),
        ];
        Schema::try_from(serde_json::json!({ "oneOf": variants }))
            .expect("valid hook request schema")
    }
}

/// Data for `provider.request` (bridge providers only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderRequestData {
    pub request_id: RequestId,
    pub provider_id: String,
    pub request: ChatRequest,
}

/// Data for `provider.retry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderRetryData {
    pub attempt: u32,
    pub delay_ms: u64,
    pub error: ProviderError,
}

/// Turn completion reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnCompletedReason {
    Complete,
    MaxIterations,
}

/// Data for `turn.completed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TurnCompletedData {
    pub reason: TurnCompletedReason,
    pub final_message: Message,
    pub usage: Usage,
}

/// Data for `turn.failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnFailedData {
    pub error: AxiomError,
}

/// Data for `turn.cancelled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnCancelledData {
    pub turn_id: TurnId,
}

/// Status carried by `subagent.started` (always `running`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubagentRunningStatus {
    Running,
}

/// Data for `subagent.started`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubagentStartedData {
    pub parent_session_id: SessionId,
    pub child_session_id: SessionId,
    pub invocation_id: InvocationId,
    pub status: SubagentRunningStatus,
}

/// Terminal status carried by `subagent.finished`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubagentFinishedStatus {
    Completed,
    Failed,
    Cancelled,
}

/// Data for `subagent.finished`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubagentFinishedData {
    pub parent_session_id: SessionId,
    pub child_session_id: SessionId,
    pub invocation_id: InvocationId,
    pub status: SubagentFinishedStatus,
}

/// Diagnostic level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl DiagnosticLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            DiagnosticLevel::Trace => "trace",
            DiagnosticLevel::Debug => "debug",
            DiagnosticLevel::Info => "info",
            DiagnosticLevel::Warn => "warn",
            DiagnosticLevel::Error => "error",
        }
    }
}

/// Data for `diagnostic`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DiagnosticData {
    pub level: DiagnosticLevel,
    pub target: String,
    pub message: String,
    #[serde(default)]
    pub fields: Map<String, Value>,
}

/// Typed event payload.
#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    SessionCreated(SessionCreatedData),
    TurnStarted(TurnStartedData),
    IterationStarted(IterationStartedData),
    TextDelta(DeltaData),
    ReasoningDelta(DeltaData),
    MessageCompleted(MessageCompletedData),
    ToolInvocationRequested(ToolInvocationRequestedData),
    ToolProgress(ToolProgressData),
    ToolCompleted(ToolCompletedData),
    HookRequest(HookRequestData),
    ProviderRequest(ProviderRequestData),
    ProviderRetry(ProviderRetryData),
    TurnCompleted(TurnCompletedData),
    TurnFailed(TurnFailedData),
    TurnCancelled(TurnCancelledData),
    SubagentStarted(SubagentStartedData),
    SubagentFinished(SubagentFinishedData),
    Diagnostic(DiagnosticData),
}

impl EventKind {
    pub const fn type_name(&self) -> &'static str {
        match self {
            EventKind::SessionCreated(_) => "session.created",
            EventKind::TurnStarted(_) => "turn.started",
            EventKind::IterationStarted(_) => "iteration.started",
            EventKind::TextDelta(_) => "text.delta",
            EventKind::ReasoningDelta(_) => "reasoning.delta",
            EventKind::MessageCompleted(_) => "message.completed",
            EventKind::ToolInvocationRequested(_) => "tool.invocation_requested",
            EventKind::ToolProgress(_) => "tool.progress",
            EventKind::ToolCompleted(_) => "tool.completed",
            EventKind::HookRequest(_) => "hook.request",
            EventKind::ProviderRequest(_) => "provider.request",
            EventKind::ProviderRetry(_) => "provider.retry",
            EventKind::TurnCompleted(_) => "turn.completed",
            EventKind::TurnFailed(_) => "turn.failed",
            EventKind::TurnCancelled(_) => "turn.cancelled",
            EventKind::SubagentStarted(_) => "subagent.started",
            EventKind::SubagentFinished(_) => "subagent.finished",
            EventKind::Diagnostic(_) => "diagnostic",
        }
    }
}

/// Event envelope. `ts_ms` is informational only; ordering is defined by `seq`.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub schema_version: u32,
    pub seq: u64,
    pub session_id: SessionId,
    pub turn_id: Option<TurnId>,
    pub ts_ms: u64,
    pub kind: EventKind,
}

impl Event {
    pub fn new(
        seq: u64,
        session_id: SessionId,
        turn_id: Option<TurnId>,
        kind: EventKind,
        ts_ms: u64,
    ) -> Self {
        Self {
            schema_version: crate::SCHEMA_VERSION,
            seq,
            session_id,
            turn_id,
            ts_ms,
            kind,
        }
    }

    /// Compact JSON value helper for tests and bindings.
    pub fn to_value(&self) -> std::result::Result<Value, serde_json::Error> {
        serde_json::to_value(self)
    }
}

impl Serialize for Event {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(7))?;
        map.serialize_entry("schema_version", &self.schema_version)?;
        map.serialize_entry("seq", &self.seq)?;
        map.serialize_entry("session_id", &self.session_id)?;
        map.serialize_entry("turn_id", &self.turn_id)?;
        map.serialize_entry("ts_ms", &self.ts_ms)?;
        map.serialize_entry("type", self.kind.type_name())?;
        match &self.kind {
            EventKind::SessionCreated(d) => map.serialize_entry("data", d)?,
            EventKind::TurnStarted(d) => map.serialize_entry("data", d)?,
            EventKind::IterationStarted(d) => map.serialize_entry("data", d)?,
            EventKind::TextDelta(d) => map.serialize_entry("data", d)?,
            EventKind::ReasoningDelta(d) => map.serialize_entry("data", d)?,
            EventKind::MessageCompleted(d) => map.serialize_entry("data", d)?,
            EventKind::ToolInvocationRequested(d) => map.serialize_entry("data", d)?,
            EventKind::ToolProgress(d) => map.serialize_entry("data", d)?,
            EventKind::ToolCompleted(d) => map.serialize_entry("data", d)?,
            EventKind::HookRequest(d) => map.serialize_entry("data", d)?,
            EventKind::ProviderRequest(d) => map.serialize_entry("data", d)?,
            EventKind::ProviderRetry(d) => map.serialize_entry("data", d)?,
            EventKind::TurnCompleted(d) => map.serialize_entry("data", d)?,
            EventKind::TurnFailed(d) => map.serialize_entry("data", d)?,
            EventKind::TurnCancelled(d) => map.serialize_entry("data", d)?,
            EventKind::SubagentStarted(d) => map.serialize_entry("data", d)?,
            EventKind::SubagentFinished(d) => map.serialize_entry("data", d)?,
            EventKind::Diagnostic(d) => map.serialize_entry("data", d)?,
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Event {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let Value::Object(mut obj) = value else {
            return Err(D::Error::custom("event must be a JSON object"));
        };
        let schema_version: u32 = serde_json::from_value(
            obj.remove("schema_version")
                .ok_or_else(|| D::Error::missing_field("schema_version"))?,
        )
        .map_err(D::Error::custom)?;
        if schema_version != crate::SCHEMA_VERSION {
            return Err(D::Error::custom(format!(
                "unsupported event schema_version {schema_version}"
            )));
        }
        let seq: u64 = serde_json::from_value(
            obj.remove("seq")
                .ok_or_else(|| D::Error::missing_field("seq"))?,
        )
        .map_err(D::Error::custom)?;
        check_wire_id(seq, "seq").map_err(D::Error::custom)?;
        let session_id: SessionId = serde_json::from_value(
            obj.remove("session_id")
                .ok_or_else(|| D::Error::missing_field("session_id"))?,
        )
        .map_err(D::Error::custom)?;
        let turn_raw = obj
            .remove("turn_id")
            .ok_or_else(|| D::Error::missing_field("turn_id"))?;
        let turn_id: Option<TurnId> = match turn_raw {
            Value::Null => None,
            other => Some(serde_json::from_value(other).map_err(D::Error::custom)?),
        };
        let ts_ms: u64 = serde_json::from_value(
            obj.remove("ts_ms")
                .ok_or_else(|| D::Error::missing_field("ts_ms"))?,
        )
        .map_err(D::Error::custom)?;
        let kind_name: String = serde_json::from_value(
            obj.remove("type")
                .ok_or_else(|| D::Error::missing_field("type"))?,
        )
        .map_err(D::Error::custom)?;
        let data = obj
            .remove("data")
            .ok_or_else(|| D::Error::missing_field("data"))?;
        let kind = match kind_name.as_str() {
            "session.created" => EventKind::SessionCreated(parse(data)?),
            "turn.started" => EventKind::TurnStarted(parse(data)?),
            "iteration.started" => EventKind::IterationStarted(parse(data)?),
            "text.delta" => EventKind::TextDelta(parse(data)?),
            "reasoning.delta" => EventKind::ReasoningDelta(parse(data)?),
            "message.completed" => EventKind::MessageCompleted(parse(data)?),
            "tool.invocation_requested" => EventKind::ToolInvocationRequested(parse(data)?),
            "tool.progress" => EventKind::ToolProgress(parse(data)?),
            "tool.completed" => EventKind::ToolCompleted(parse(data)?),
            "hook.request" => EventKind::HookRequest(parse(data)?),
            "provider.request" => EventKind::ProviderRequest(parse(data)?),
            "provider.retry" => EventKind::ProviderRetry(parse(data)?),
            "turn.completed" => EventKind::TurnCompleted(parse(data)?),
            "turn.failed" => EventKind::TurnFailed(parse(data)?),
            "turn.cancelled" => EventKind::TurnCancelled(parse(data)?),
            "subagent.started" => EventKind::SubagentStarted(parse(data)?),
            "subagent.finished" => EventKind::SubagentFinished(parse(data)?),
            "diagnostic" => EventKind::Diagnostic(parse(data)?),
            other => {
                return Err(D::Error::custom(format!("unknown event type {other:?}")));
            }
        };
        Ok(Event {
            schema_version,
            seq,
            session_id,
            turn_id,
            ts_ms,
            kind,
        })
    }
}

fn parse<T: serde::de::DeserializeOwned, E: serde::de::Error>(
    data: Value,
) -> std::result::Result<T, E> {
    serde_json::from_value(data).map_err(E::custom)
}

impl JsonSchema for Event {
    fn schema_name() -> Cow<'static, str> {
        "Event".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        fn variant(generator: &mut SchemaGenerator, type_name: &str, data: Value) -> Value {
            let _ = generator;
            serde_json::json!({
                "type": "object",
                "properties": {
                    "schema_version": { "const": crate::SCHEMA_VERSION },
                    "seq": { "type": "integer", "minimum": 1, "maximum": crate::model::MAX_SAFE_ID },
                    "session_id": { "type": "integer", "minimum": 1, "maximum": crate::model::MAX_SAFE_ID },
                    "turn_id": {
                        "oneOf": [
                            { "type": "integer", "minimum": 1, "maximum": crate::model::MAX_SAFE_ID },
                            { "type": "null" }
                        ]
                    },
                    "ts_ms": { "type": "integer", "minimum": 0 },
                    "type": { "const": type_name },
                    "data": data
                },
                "required": ["schema_version", "seq", "session_id", "turn_id", "ts_ms", "type", "data"]
            })
        }

        macro_rules! variant {
            ($type_name:expr, $ty:ty) => {{
                let data = serde_json::to_value(generator.subschema_for::<$ty>()).unwrap();
                variant(generator, $type_name, data)
            }};
        }

        let variants = vec![
            variant!("session.created", SessionCreatedData),
            variant!("turn.started", TurnStartedData),
            variant!("iteration.started", IterationStartedData),
            variant!("text.delta", DeltaData),
            variant!("reasoning.delta", DeltaData),
            variant!("message.completed", MessageCompletedData),
            variant!("tool.invocation_requested", ToolInvocationRequestedData),
            variant!("tool.progress", ToolProgressData),
            variant!("tool.completed", ToolCompletedData),
            variant!("hook.request", HookRequestData),
            variant!("provider.request", ProviderRequestData),
            variant!("provider.retry", ProviderRetryData),
            variant!("turn.completed", TurnCompletedData),
            variant!("turn.failed", TurnFailedData),
            variant!("turn.cancelled", TurnCancelledData),
            variant!("subagent.started", SubagentStartedData),
            variant!("subagent.finished", SubagentFinishedData),
            variant!("diagnostic", DiagnosticData),
        ];
        Schema::try_from(serde_json::json!({ "oneOf": variants })).expect("valid event schema")
    }
}

/// A batch of events produced by one `stream_poll` call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventBatch(pub Vec<Event>);

impl JsonSchema for EventBatch {
    fn schema_name() -> Cow<'static, str> {
        "EventBatch".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let event = serde_json::to_value(generator.subschema_for::<Event>()).unwrap();
        Schema::try_from(serde_json::json!({
            "type": "array",
            "items": event
        }))
        .expect("valid event batch schema")
    }
}
