//! v1 wire model: IDs, messages, tools, generation params, and stream chunks.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use futures::Stream;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::error::{AxiomError, Result};

/// Largest integer representable exactly by JavaScript numbers; JSON IDs and seq must not exceed it.
pub const MAX_SAFE_ID: u64 = 9_007_199_254_740_991;

/// Convenience stream alias used by [`crate::Provider`].
pub type ChunkStream = std::pin::Pin<
    Box<dyn Stream<Item = std::result::Result<StreamChunk, crate::ProviderError>> + Send + 'static>,
>;

pub fn check_wire_id(value: u64, what: &str) -> Result<()> {
    if value == 0 || value > MAX_SAFE_ID {
        return Err(AxiomError::invalid_argument(format!(
            "{what} must be in 1..={MAX_SAFE_ID}"
        )));
    }
    Ok(())
}

macro_rules! wire_id {
    ($(#[$meta:meta])* $name:ident, $label:literal) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub u64);

        impl $name {
            /// Validated constructor: rejects zero and values above [`MAX_SAFE_ID`].
            pub fn new(value: u64) -> Result<Self> {
                check_wire_id(value, $label)?;
                Ok(Self(value))
            }

            pub const fn get(self) -> u64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
                serializer.serialize_u64(self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
                let value = u64::deserialize(deserializer)?;
                Self::new(value).map_err(D::Error::custom)
            }
        }

        impl JsonSchema for $name {
            fn inline_schema() -> bool { true }
            fn schema_name() -> Cow<'static, str> { stringify!($name).into() }
            fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
                json_schema!({
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_SAFE_ID
                })
            }
        }

        impl FromStr for $name {
            type Err = AxiomError;
            fn from_str(s: &str) -> Result<Self> {
                let value: u64 = s
                    .parse()
                    .map_err(|_| AxiomError::invalid_argument(format!("invalid {}", $label)))?;
                Self::new(value)
            }
        }
    };
}

wire_id!(
    /// Session identity, allocated by the runtime.
    #[doc = "Session identity allocated by the runtime."]
    SessionId,
    "session_id"
);
wire_id!(
    /// Turn identity, allocated by the runtime.
    TurnId,
    "turn_id"
);
wire_id!(
    /// Tool invocation identity, allocated by the runtime.
    InvocationId,
    "invocation_id"
);
wire_id!(
    /// Bridge provider request identity, allocated by the runtime.
    RequestId,
    "request_id"
);
wire_id!(
    /// Host hook registration identity, allocated by the runtime.
    HookId,
    "hook_id"
);
wire_id!(
    /// Host hook request identity, allocated by the runtime.
    HookRequestId,
    "request_id"
);

/// Message role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub const fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// Message content; v1 accepts text only. `image` is reserved and unmatchable in schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text { text: String },
}

impl ContentPart {
    pub fn text(text: impl Into<String>) -> Self {
        ContentPart::Text { text: text.into() }
    }

    pub fn as_text(&self) -> &str {
        match self {
            ContentPart::Text { text } => text,
        }
    }
}

/// Reserved placeholder type: its JSON Schema is `false`, so it never matches.
#[doc(hidden)]
#[derive(Debug, Clone, Copy)]
pub struct ImageContentPart;

impl JsonSchema for ImageContentPart {
    fn schema_name() -> Cow<'static, str> {
        "image".into()
    }
    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        Schema::from(false)
    }
}

impl JsonSchema for ContentPart {
    fn schema_name() -> Cow<'static, str> {
        "ContentPart".into()
    }
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let _ = generator.subschema_for::<ImageContentPart>();
        let value = serde_json::json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "type": { "const": "text" },
                        "text": { "type": "string" }
                    },
                    "required": ["type", "text"],
                    "additionalProperties": false
                },
                { "$ref": "#/$defs/image" }
            ]
        });
        Schema::try_from(value).expect("valid content part schema")
    }
}

/// A model-requested tool call. `arguments` is always a JSON object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

impl ToolCall {
    pub fn validate(&self) -> Result<()> {
        if self.id.is_empty() {
            return Err(AxiomError::invalid_argument(
                "tool call id must not be empty",
            ));
        }
        if self.name.is_empty() {
            return Err(AxiomError::invalid_argument(
                "tool call name must not be empty",
            ));
        }
        if !self.arguments.is_object() {
            return Err(AxiomError::invalid_argument(
                "tool call arguments must be a JSON object",
            ));
        }
        Ok(())
    }
}

/// Wire message; optional fields are omitted when absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentPart>,
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_blocks: Option<Vec<Value>>,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Self {
        Self::with_role(Role::System, text)
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::with_role(Role::User, text)
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::with_role(Role::Assistant, text)
    }

    pub fn with_role(role: Role, text: impl Into<String>) -> Self {
        let text = text.into();
        let content = if text.is_empty() && role == Role::Assistant {
            Vec::new()
        } else {
            vec![ContentPart::text(text)]
        };
        Self {
            role,
            content,
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            anthropic_blocks: None,
        }
    }

    /// Concatenates all text parts in order.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for part in &self.content {
            out.push_str(part.as_text());
        }
        out
    }

    pub fn has_text(&self) -> bool {
        self.content.iter().any(|p| !p.as_text().is_empty())
    }

    pub fn validate_shape(&self) -> Result<()> {
        match self.role {
            Role::Assistant => {
                if self.tool_call_id.is_some() {
                    return Err(AxiomError::invalid_argument(
                        "assistant message must not carry tool_call_id",
                    ));
                }
            }
            Role::Tool => {
                if self.tool_call_id.is_none() {
                    return Err(AxiomError::invalid_argument(
                        "tool message must carry tool_call_id",
                    ));
                }
                if !self.tool_calls.is_empty() {
                    return Err(AxiomError::invalid_argument(
                        "tool message must not carry tool_calls",
                    ));
                }
            }
            Role::System | Role::User => {
                if self.tool_call_id.is_some() {
                    return Err(AxiomError::invalid_argument(format!(
                        "{} message must not carry tool_call_id",
                        self.role.as_str()
                    )));
                }
                if !self.tool_calls.is_empty() {
                    return Err(AxiomError::invalid_argument(format!(
                        "{} message must not carry tool_calls",
                        self.role.as_str()
                    )));
                }
            }
        }
        for call in &self.tool_calls {
            call.validate()?;
        }
        if self.role == Role::Tool {
            let text = self.text();
            let parsed: ToolOutput = serde_json::from_str(&text).map_err(|_| {
                AxiomError::invalid_argument("tool message text must serialize a ToolOutput")
            })?;
            parsed.validate()?;
        }
        Ok(())
    }
}

/// Tool declaration: name, description, and object JSON Schema for arguments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

impl ToolSpec {
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(AxiomError::invalid_argument("tool name must not be empty"));
        }
        if !self.parameters.is_object() {
            return Err(AxiomError::invalid_argument(
                "tool parameters must be a JSON Schema object",
            ));
        }
        let ty = self.parameters.get("type").and_then(Value::as_str);
        if ty != Some("object") {
            return Err(AxiomError::invalid_argument(
                "tool parameters must declare type \"object\"",
            ));
        }
        Ok(())
    }
}

/// Token usage; non-negative cumulative totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: Usage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
    }
}

/// Stream finish reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    Other,
}

/// Generation parameters. `extra` defaults to an empty object.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GenerationParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extra: Map<String, Value>,
}

impl GenerationParams {
    pub fn validate(&self) -> Result<()> {
        if let Some(t) = self.temperature
            && (!t.is_finite() || t < 0.0)
        {
            return Err(AxiomError::invalid_argument(
                "temperature must be a finite non-negative number",
            ));
        }
        if let Some(max_tokens) = self.max_tokens
            && max_tokens == 0
        {
            return Err(AxiomError::invalid_argument(
                "max_tokens must be a positive integer",
            ));
        }
        Ok(())
    }
}

/// Provider request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub params: GenerationParams,
}

/// Streaming chunk wire type. `AnthropicBlocks` is internal and excluded from bridge schemas.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamChunk {
    TextDelta {
        delta: String,
    },
    ReasoningDelta {
        delta: String,
    },
    ToolCallDelta {
        index: u32,
        id: Option<String>,
        name: Option<String>,
        arguments_delta: String,
    },
    Usage {
        usage: Usage,
    },
    Finish {
        reason: FinishReason,
    },
    /// Native Anthropic content blocks (with signatures) saved only when `preserve_thinking = true`.
    AnthropicBlocks(Vec<Value>),
}

impl StreamChunk {
    pub fn text(delta: impl Into<String>) -> Self {
        StreamChunk::TextDelta {
            delta: delta.into(),
        }
    }

    pub fn reasoning(delta: impl Into<String>) -> Self {
        StreamChunk::ReasoningDelta {
            delta: delta.into(),
        }
    }

    pub fn usage(input_tokens: u64, output_tokens: u64) -> Self {
        StreamChunk::Usage {
            usage: Usage {
                input_tokens,
                output_tokens,
            },
        }
    }

    pub fn finish(reason: FinishReason) -> Self {
        StreamChunk::Finish { reason }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ChunkRef<'a> {
    TextDelta {
        delta: &'a str,
    },
    ReasoningDelta {
        delta: &'a str,
    },
    ToolCallDelta {
        index: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        id: &'a Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: &'a Option<String>,
        arguments_delta: &'a str,
    },
    Usage {
        usage: Usage,
    },
    Finish {
        reason: FinishReason,
    },
    AnthropicBlocks {
        blocks: &'a [Value],
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireChunk {
    TextDelta {
        delta: String,
    },
    ReasoningDelta {
        delta: String,
    },
    ToolCallDelta {
        index: u32,
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        name: Option<String>,
        arguments_delta: String,
    },
    Usage {
        usage: Usage,
    },
    Finish {
        reason: FinishReason,
    },
    AnthropicBlocks {
        blocks: Vec<Value>,
    },
}

impl Serialize for StreamChunk {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let wire = match self {
            StreamChunk::TextDelta { delta } => ChunkRef::TextDelta { delta },
            StreamChunk::ReasoningDelta { delta } => ChunkRef::ReasoningDelta { delta },
            StreamChunk::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => ChunkRef::ToolCallDelta {
                index: *index,
                id,
                name,
                arguments_delta,
            },
            StreamChunk::Usage { usage } => ChunkRef::Usage { usage: *usage },
            StreamChunk::Finish { reason } => ChunkRef::Finish { reason: *reason },
            StreamChunk::AnthropicBlocks(blocks) => ChunkRef::AnthropicBlocks { blocks },
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StreamChunk {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        match WireChunk::deserialize(deserializer)? {
            WireChunk::TextDelta { delta } => Ok(StreamChunk::TextDelta { delta }),
            WireChunk::ReasoningDelta { delta } => Ok(StreamChunk::ReasoningDelta { delta }),
            WireChunk::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => Ok(StreamChunk::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            }),
            WireChunk::Usage { usage } => Ok(StreamChunk::Usage { usage }),
            WireChunk::Finish { reason } => Ok(StreamChunk::Finish { reason }),
            WireChunk::AnthropicBlocks { blocks } => Ok(StreamChunk::AnthropicBlocks(blocks)),
        }
    }
}

impl JsonSchema for StreamChunk {
    fn schema_name() -> Cow<'static, str> {
        "StreamChunk".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let usage = serde_json::to_value(generator.subschema_for::<Usage>()).unwrap();
        let value = serde_json::json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "type": { "const": "text_delta" },
                        "delta": { "type": "string" }
                    },
                    "required": ["type", "delta"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "type": { "const": "reasoning_delta" },
                        "delta": { "type": "string" }
                    },
                    "required": ["type", "delta"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "type": { "const": "tool_call_delta" },
                        "index": { "type": "integer", "minimum": 0, "maximum": 4294967295u32 },
                        "id": { "type": "string" },
                        "name": { "type": "string" },
                        "arguments_delta": { "type": "string" }
                    },
                    "required": ["type", "index", "arguments_delta"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "type": { "const": "usage" },
                        "usage": usage
                    },
                    "required": ["type", "usage"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "type": { "const": "finish" },
                        "reason": { "enum": ["stop", "tool_calls", "length", "other"] }
                    },
                    "required": ["type", "reason"],
                    "additionalProperties": false
                }
            ]
        });
        Schema::try_from(value).expect("valid stream chunk schema")
    }
}

/// Tool execution result; success (`result`) and failure (`error`) are mutually exclusive.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub is_error: bool,
    pub result: Option<Value>,
    pub error: Option<AxiomError>,
}

impl ToolOutput {
    pub fn success(result: impl Into<Value>) -> Self {
        Self {
            is_error: false,
            result: Some(result.into()),
            error: None,
        }
    }

    pub fn failure(code: crate::ErrorCode, message: impl Into<String>) -> Self {
        Self {
            is_error: true,
            result: None,
            error: Some(AxiomError::new(code, message)),
        }
    }

    pub fn failure_error(error: AxiomError) -> Self {
        Self {
            is_error: true,
            result: None,
            error: Some(error),
        }
    }

    pub fn cancelled() -> Self {
        Self::failure(crate::ErrorCode::Cancelled, "cancelled")
    }

    pub fn validate(&self) -> Result<()> {
        match (self.is_error, &self.result, &self.error) {
            (false, Some(_), None) | (true, None, Some(_)) => Ok(()),
            _ => Err(AxiomError::invalid_argument(
                "ToolOutput must carry exactly one of result (is_error=false) or error (is_error=true)",
            )),
        }
    }
}

impl Serialize for ToolOutput {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("is_error", &self.is_error)?;
        if self.is_error {
            map.serialize_entry("error", self.error.as_ref().expect("validated ToolOutput"))?;
        } else {
            map.serialize_entry(
                "result",
                self.result.as_ref().expect("validated ToolOutput"),
            )?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ToolOutput {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let Value::Object(map) = value else {
            return Err(D::Error::custom("ToolOutput must be an object"));
        };
        let is_error = map
            .get("is_error")
            .ok_or_else(|| D::Error::missing_field("is_error"))?
            .as_bool()
            .ok_or_else(|| D::Error::custom("is_error must be a boolean"))?;
        let has_result = map.contains_key("result");
        let has_error = map.contains_key("error");
        for key in map.keys() {
            if !matches!(key.as_str(), "is_error" | "result" | "error") {
                return Err(D::Error::custom(format!(
                    "unknown ToolOutput field {key:?}"
                )));
            }
        }
        if is_error {
            if has_result {
                return Err(D::Error::custom(
                    "ToolOutput with is_error=true must not carry result",
                ));
            }
            if !has_error {
                return Err(D::Error::missing_field("error"));
            }
            let error: AxiomError = serde_json::from_value(map.get("error").cloned().unwrap())
                .map_err(|e| D::Error::custom(format!("invalid ToolOutput error: {e}")))?;
            let out = ToolOutput {
                is_error: true,
                result: None,
                error: Some(error),
            };
            out.validate().map_err(D::Error::custom)?;
            Ok(out)
        } else {
            if has_error {
                return Err(D::Error::custom(
                    "ToolOutput with is_error=false must not carry error",
                ));
            }
            let result = map
                .get("result")
                .cloned()
                .ok_or_else(|| D::Error::missing_field("result"))?;
            Ok(ToolOutput {
                is_error: false,
                result: Some(result),
                error: None,
            })
        }
    }
}

impl JsonSchema for ToolOutput {
    fn schema_name() -> Cow<'static, str> {
        "ToolOutput".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let error = serde_json::to_value(generator.subschema_for::<AxiomError>()).unwrap();
        let value = serde_json::json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "is_error": { "const": false },
                        "result": {}
                    },
                    "required": ["is_error", "result"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "is_error": { "const": true },
                        "error": error
                    },
                    "required": ["is_error", "error"],
                    "additionalProperties": false
                }
            ]
        });
        Schema::try_from(value).expect("valid tool output schema")
    }
}

/// Validates an imported/restored complete history for role order and tool-call pairing.
///
/// Allowed structure:
/// - optional leading `system` messages;
/// - a `user` message starts a turn and must be followed by an `assistant` message;
/// - an assistant message with tool calls must be followed immediately by exactly one `tool`
///   message per call id (no missing, duplicate, or unpaired results);
/// - after a complete assistant or complete tool results, another `assistant` or a new `user`
///   turn may follow (or the history may end there).
pub fn validate_history(messages: &[Message]) -> Result<()> {
    enum State {
        Start,
        ExpectAssistant,
        AfterComplete,
        AfterToolResults,
        InTools(std::collections::HashSet<String>),
    }

    let mut state = State::Start;
    for msg in messages {
        msg.validate_shape()?;
        match msg.role {
            Role::User if msg.content.is_empty() => {
                return Err(AxiomError::invalid_argument(
                    "user message must contain text",
                ));
            }
            Role::Assistant if msg.content.is_empty() && msg.tool_calls.is_empty() => {
                return Err(AxiomError::invalid_argument(
                    "assistant message must contain text or tool calls",
                ));
            }
            _ => {}
        }
        match (state, msg.role) {
            (State::Start, Role::System) => {
                if msg.content.is_empty() {
                    return Err(AxiomError::invalid_argument(
                        "system message must contain text",
                    ));
                }
                state = State::Start;
            }
            (State::Start, Role::User) => state = State::ExpectAssistant,
            (State::Start, _) => {
                return Err(AxiomError::invalid_argument(
                    "history must start with a user (or leading system) message",
                ));
            }
            (State::ExpectAssistant, Role::Assistant) => {
                state = if msg.tool_calls.is_empty() {
                    State::AfterComplete
                } else {
                    let mut ids = std::collections::HashSet::new();
                    for call in &msg.tool_calls {
                        if !ids.insert(call.id.clone()) {
                            return Err(AxiomError::invalid_argument(format!(
                                "duplicate tool call id {:?} in assistant message",
                                call.id
                            )));
                        }
                    }
                    State::InTools(ids)
                };
            }
            (State::ExpectAssistant, _) => {
                return Err(AxiomError::invalid_argument(
                    "user message must be followed by an assistant message",
                ));
            }
            (State::AfterComplete, Role::User) => state = State::ExpectAssistant,
            (State::AfterComplete, Role::System) => {
                return Err(AxiomError::invalid_argument(
                    "system message is only allowed at the start of history",
                ));
            }
            (State::AfterComplete, _) => {
                return Err(AxiomError::invalid_argument(
                    "assistant message must follow a user message",
                ));
            }
            (State::AfterToolResults, Role::User) => state = State::ExpectAssistant,
            (State::AfterToolResults, Role::Assistant) => {
                state = if msg.tool_calls.is_empty() {
                    State::AfterComplete
                } else {
                    let mut ids = std::collections::HashSet::new();
                    for call in &msg.tool_calls {
                        if !ids.insert(call.id.clone()) {
                            return Err(AxiomError::invalid_argument(format!(
                                "duplicate tool call id {:?} in assistant message",
                                call.id
                            )));
                        }
                    }
                    State::InTools(ids)
                };
            }
            (State::AfterToolResults, _) => {
                return Err(AxiomError::invalid_argument(
                    "tool results must be followed by a user or assistant message",
                ));
            }
            (State::InTools(mut remaining), Role::Tool) => {
                let id = msg.tool_call_id.clone().unwrap_or_default();
                if !remaining.remove(&id) {
                    return Err(AxiomError::invalid_argument(format!(
                        "unpaired or duplicate tool result for tool_call_id {id:?}"
                    )));
                }
                state = if remaining.is_empty() {
                    State::AfterToolResults
                } else {
                    State::InTools(remaining)
                };
            }
            (State::InTools(_), _) => {
                return Err(AxiomError::invalid_argument(
                    "assistant tool calls are missing one or more tool results",
                ));
            }
        }
    }

    match state {
        State::Start | State::AfterComplete | State::AfterToolResults => Ok(()),
        State::ExpectAssistant => Err(AxiomError::invalid_argument(
            "history ends with a user message without an assistant reply",
        )),
        State::InTools(_) => Err(AxiomError::invalid_argument(
            "assistant tool calls are missing one or more tool results",
        )),
    }
}
