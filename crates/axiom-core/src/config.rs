//! Runtime, provider, session, profile and subagent configuration with shared validation.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::{AxiomError, Result};
use crate::model::{GenerationParams, ImagePart, Message, validate_history_bounded};

pub fn default_event_capacity() -> usize {
    4096
}
pub fn default_max_subagent_depth() -> u32 {
    3
}
pub fn default_max_concurrent_subagents() -> usize {
    4
}
pub fn default_max_retries() -> u32 {
    3
}
pub fn default_base_delay_ms() -> u64 {
    250
}
pub fn default_max_delay_ms() -> u64 {
    8000
}
pub fn default_max_iterations() -> u32 {
    16
}
pub fn default_tool_concurrency() -> u32 {
    1
}

/// Retry policy configuration; `max_retries = 0` disables retries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RetryConfig {
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_base_delay_ms")]
    pub base_delay_ms: u64,
    #[serde(default = "default_max_delay_ms")]
    pub max_delay_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: default_max_retries(),
            base_delay_ms: default_base_delay_ms(),
            max_delay_ms: default_max_delay_ms(),
        }
    }
}

/// Built-in provider kinds (frozen decision #8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum ProviderKind {
    #[serde(rename = "openai-compatible")]
    OpenAiCompatible,
    #[serde(rename = "anthropic")]
    Anthropic,
}

/// Provider registration. Secrets never appear in `Debug`, profiles, events, or errors.
#[derive(Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderConfig {
    pub id: String,
    pub kind: ProviderKind,
    pub api_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_thinking: Option<bool>,
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field(
                "headers",
                &format_args!("<{} redacted header(s)>", self.headers.len()),
            )
            .field("preserve_thinking", &self.preserve_thinking)
            .finish()
    }
}

/// Bridge provider registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BridgeConfig {
    pub id: String,
}

/// Runtime configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RuntimeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_threads: Option<usize>,
    #[serde(default = "default_event_capacity")]
    pub event_capacity: usize,
    #[serde(default = "default_max_subagent_depth")]
    pub max_subagent_depth: u32,
    #[serde(default = "default_max_concurrent_subagents")]
    pub max_concurrent_subagents: usize,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    #[serde(default)]
    pub retry: RetryConfig,
    #[serde(default)]
    pub diagnostics: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            worker_threads: None,
            event_capacity: default_event_capacity(),
            max_subagent_depth: default_max_subagent_depth(),
            max_concurrent_subagents: default_max_concurrent_subagents(),
            providers: Vec::new(),
            retry: RetryConfig::default(),
            diagnostics: false,
        }
    }
}

impl RuntimeConfig {
    /// Validates all entry-level constraints before any runtime state is created.
    pub fn validate(&self) -> Result<()> {
        if let Some(threads) = self.worker_threads
            && threads == 0
        {
            return Err(AxiomError::invalid_argument(
                "worker_threads must be a positive integer",
            ));
        }
        if self.event_capacity == 0 {
            return Err(AxiomError::invalid_argument(
                "event_capacity must be a positive integer",
            ));
        }
        if self.max_concurrent_subagents == 0 {
            return Err(AxiomError::invalid_argument(
                "max_concurrent_subagents must be a positive integer",
            ));
        }
        let mut ids = std::collections::HashSet::new();
        for provider in &self.providers {
            if !ids.insert(provider.id.clone()) {
                return Err(AxiomError::invalid_argument(format!(
                    "duplicate provider id {:?}",
                    provider.id
                )));
            }
            validate_provider_config(provider)?;
        }
        Ok(())
    }
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn is_valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..=0x7e).contains(&b))
        && !value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

/// Header names that must never be overridden by custom provider headers.
pub fn is_protected_provider_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "x-api-key" | "content-type" | "anthropic-version" | "host"
    )
}

fn validate_base_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if trimmed != url || url.is_empty() {
        return Err(AxiomError::invalid_argument("base_url must be a valid URL"));
    }
    let (is_cleartext, rest) = if let Some(rest) = url.strip_prefix("https://") {
        (false, rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        (true, rest)
    } else {
        return Err(AxiomError::invalid_argument(
            "base_url must use http or https",
        ));
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty()
        || authority.contains(' ')
        || authority.contains('?')
        || authority.contains('#')
    {
        return Err(AxiomError::invalid_argument("base_url must be a valid URL"));
    }
    if is_cleartext && !is_loopback_authority(authority) {
        return Err(AxiomError::invalid_argument(
            "base_url must use https for non-loopback hosts",
        ));
    }
    Ok(())
}

fn is_loopback_authority(authority: &str) -> bool {
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let Some((inside, suffix)) = rest.split_once(']') else {
            return false;
        };
        if !suffix.is_empty() && !valid_port_suffix(suffix) {
            return false;
        }
        inside
    } else if let Some(suffix) = authority.strip_prefix("::1:") {
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        "::1"
    } else if authority == "::1" {
        "::1"
    } else {
        let (host, port) = match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        if let Some(port) = port
            && (port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        host
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn valid_port_suffix(suffix: &str) -> bool {
    match suffix.strip_prefix(':') {
        Some(port) => !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}

/// Validates a provider config (URL, header names/values, protected headers, duplicate names).
pub fn validate_provider_config(config: &ProviderConfig) -> Result<()> {
    if config.id.trim().is_empty() {
        return Err(AxiomError::invalid_argument(
            "provider id must not be empty",
        ));
    }
    if config.id.trim() != config.id {
        return Err(AxiomError::invalid_argument(
            "provider id must not have surrounding whitespace",
        ));
    }
    if config.api_key.is_empty() {
        return Err(AxiomError::invalid_argument("api_key must not be empty"));
    }
    if let Some(base_url) = &config.base_url {
        validate_base_url(base_url)?;
    }
    let mut seen = std::collections::HashSet::new();
    for (name, value) in &config.headers {
        if !is_valid_header_name(name) {
            return Err(AxiomError::invalid_argument(format!(
                "invalid header name {name:?}"
            )));
        }
        if is_protected_provider_header(name) {
            return Err(AxiomError::invalid_argument(format!(
                "header {name:?} may not override authentication or content type"
            )));
        }
        if !is_valid_header_value(value) {
            return Err(AxiomError::invalid_argument(format!(
                "invalid header value for {name:?}"
            )));
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(AxiomError::invalid_argument(
                "duplicate header name (case-insensitive)",
            ));
        }
    }
    if config.kind != ProviderKind::Anthropic && config.preserve_thinking == Some(true) {
        return Err(AxiomError::invalid_argument(
            "preserve_thinking is only supported for anthropic providers",
        ));
    }
    Ok(())
}

/// Policy for a turn submitted while another turn is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TurnPolicy {
    #[default]
    Reject,
    Fifo,
}

/// Optional input-token budget for request trimming.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContextBudget {
    pub max_input_tokens: u32,
}

/// Conversation profile captured at session creation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AgentProfile {
    pub provider_id: String,
    pub model: String,
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub params: GenerationParams,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default = "default_max_iterations")]
    pub max_iterations: u32,
    #[serde(default = "default_tool_concurrency")]
    pub tool_concurrency: u32,
    #[serde(default)]
    pub turn_policy: TurnPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_budget: Option<ContextBudget>,
}

impl AgentProfile {
    /// Minimal profile with v1 defaults.
    pub fn new(provider_id: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            model: model.into(),
            system_prompt: String::new(),
            params: GenerationParams::default(),
            tools: None,
            max_iterations: default_max_iterations(),
            tool_concurrency: default_tool_concurrency(),
            turn_policy: TurnPolicy::Reject,
            context_budget: None,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.provider_id.trim().is_empty() {
            return Err(AxiomError::invalid_argument(
                "profile.provider_id must not be empty",
            ));
        }
        if self.model.trim().is_empty() {
            return Err(AxiomError::invalid_argument(
                "profile.model must not be empty",
            ));
        }
        if self.max_iterations == 0 {
            return Err(AxiomError::invalid_argument(
                "profile.max_iterations must be a positive integer",
            ));
        }
        if self.tool_concurrency == 0 {
            return Err(AxiomError::invalid_argument(
                "profile.tool_concurrency must be a positive integer",
            ));
        }
        if let Some(budget) = &self.context_budget
            && budget.max_input_tokens == 0
        {
            return Err(AxiomError::invalid_argument(
                "profile.context_budget.max_input_tokens must be a positive integer",
            ));
        }
        self.params.validate()?;
        if let Some(tools) = &self.tools {
            let mut seen = std::collections::HashSet::new();
            for name in tools {
                if name.trim().is_empty() {
                    return Err(AxiomError::invalid_argument(
                        "profile.tools must not contain empty names",
                    ));
                }
                if !seen.insert(name.as_str()) {
                    return Err(AxiomError::invalid_argument(format!(
                        "duplicate tool name {name:?} in profile.tools"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Session creation input. `initial_messages` imports a complete history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionConfig {
    pub profile: AgentProfile,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initial_messages: Vec<Message>,
}

impl SessionConfig {
    pub fn validate(&self) -> Result<()> {
        self.profile.validate()?;
        validate_history_bounded(&self.initial_messages)
    }
}

/// Maximum accepted length of a turn input text, in bytes.
pub const MAX_TURN_INPUT_BYTES: usize = 4 * 1024 * 1024;

/// Maximum accepted length of the session-level context, in bytes.
pub const MAX_SESSION_CONTEXT_BYTES: usize = 1024 * 1024;

/// Maximum UTF-8 byte length of a single `tool.progress` delta.
pub const MAX_TOOL_PROGRESS_DELTA_BYTES: usize = 16 * 1024;

/// Maximum decoded bytes of one image part.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// Maximum image parts in one message (and in one `TurnInput.images`).
pub const MAX_IMAGES_PER_MESSAGE: usize = 8;

/// Maximum total decoded image bytes in one message.
pub const MAX_MESSAGE_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// Maximum total decoded image bytes accepted in one `TurnInput`.
pub const MAX_TURN_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// Maximum total decoded image bytes across imported/restored history.
pub const MAX_HISTORY_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum estimated serialized size of an imported or restored message history, in bytes.
pub const MAX_HISTORY_BYTES: usize = 32 * 1024 * 1024;

/// One user turn input. Images are appended after the text part by the runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnInput {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagePart>,
}

impl TurnInput {
    pub fn validate(&self) -> Result<()> {
        if self.text.trim().is_empty() && self.images.is_empty() {
            return Err(AxiomError::invalid_argument(
                "turn input text must not be blank",
            ));
        }
        if self.text.len() > MAX_TURN_INPUT_BYTES {
            return Err(AxiomError::invalid_argument(
                "turn input exceeds maximum size",
            ));
        }
        if self.images.len() > MAX_IMAGES_PER_MESSAGE {
            return Err(AxiomError::invalid_argument(
                "turn input exceeds MAX_IMAGES_PER_MESSAGE",
            ));
        }
        let mut image_bytes = 0usize;
        for image in &self.images {
            image_bytes = image_bytes.saturating_add(image.validate()?);
            if image_bytes > MAX_TURN_IMAGE_BYTES {
                return Err(AxiomError::invalid_argument(
                    "turn input exceeds MAX_TURN_IMAGE_BYTES",
                ));
            }
        }
        Ok(())
    }
}

/// Allowed profile overrides when spawning a subagent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
}

/// Built-in `axiom_spawn_subagent` arguments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnArgs {
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_overrides: Option<ProfileOverrides>,
}

impl SpawnArgs {
    pub fn validate(&self) -> Result<()> {
        if self.task.trim().is_empty() {
            return Err(AxiomError::invalid_argument(
                "subagent task must not be empty",
            ));
        }
        if let Some(overrides) = &self.profile_overrides {
            if let Some(model) = &overrides.model
                && model.trim().is_empty()
            {
                return Err(AxiomError::invalid_argument(
                    "profile_overrides.model must not be empty",
                ));
            }
            if let Some(tools) = &overrides.tools {
                let mut seen = std::collections::HashSet::new();
                for name in tools {
                    if name.trim().is_empty() {
                        return Err(AxiomError::invalid_argument(
                            "profile_overrides.tools must not contain empty names",
                        ));
                    }
                    if !seen.insert(name.as_str()) {
                        return Err(AxiomError::invalid_argument(
                            "profile_overrides.tools must not contain duplicate names",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Host hook kind (wire enum). All five values are reserved; phase 1 implements `prompt_source`
/// and `on_tool_call`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HookKind {
    PromptSource,
    BeforeIteration,
    OnToolCall,
    AfterIteration,
    ToolProvider,
}

impl HookKind {
    /// Wire spelling (`snake_case`).
    pub const fn as_str(self) -> &'static str {
        match self {
            HookKind::PromptSource => "prompt_source",
            HookKind::BeforeIteration => "before_iteration",
            HookKind::OnToolCall => "on_tool_call",
            HookKind::AfterIteration => "after_iteration",
            HookKind::ToolProvider => "tool_provider",
        }
    }
}

/// Risk classification wire value used by `ActionConfig` and approval payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionRiskConfig {
    Read,
    Write,
    Destructive,
}

/// Default approval policy: `read` actions run without asking the host.
pub fn default_auto_allow() -> Vec<ActionRiskConfig> {
    vec![ActionRiskConfig::Read]
}

/// Approval policy attached to an `on_tool_call` host hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalPolicyConfig {
    #[serde(default = "default_auto_allow")]
    pub auto_allow: Vec<ActionRiskConfig>,
}

impl Default for ApprovalPolicyConfig {
    fn default() -> Self {
        Self {
            auto_allow: default_auto_allow(),
        }
    }
}

/// Host hook registration configuration.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HookConfig {
    pub kind: HookKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<ApprovalPolicyConfig>,
}

impl<'de> Deserialize<'de> for HookConfig {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawHookConfig {
            kind: HookKind,
            #[serde(default)]
            approval_policy: Option<ApprovalPolicyConfig>,
        }
        let raw = RawHookConfig::deserialize(deserializer)?;
        if raw.approval_policy.is_some() && raw.kind != HookKind::OnToolCall {
            return Err(serde::de::Error::custom(
                "approval_policy is only valid for kind on_tool_call",
            ));
        }
        Ok(HookConfig {
            kind: raw.kind,
            approval_policy: raw.approval_policy,
        })
    }
}

impl JsonSchema for HookConfig {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "HookConfig".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let kind = serde_json::to_value(generator.subschema_for::<HookKind>()).unwrap();
        let policy =
            serde_json::to_value(generator.subschema_for::<ApprovalPolicyConfig>()).unwrap();
        let other_kinds = serde_json::json!([
            "prompt_source",
            "before_iteration",
            "after_iteration",
            "tool_provider"
        ]);
        let value = serde_json::json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "kind": { "allOf": [kind, { "const": "on_tool_call" }] },
                        "approval_policy": policy
                    },
                    "required": ["kind"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {
                        "kind": { "allOf": [kind, { "enum": other_kinds }] }
                    },
                    "required": ["kind"],
                    "additionalProperties": false
                }
            ]
        });
        schemars::Schema::try_from(value).expect("valid hook config schema")
    }
}

/// Host action registration: a host tool plus human-facing approval metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionConfig {
    pub tool: crate::model::ToolSpec,
    #[serde(default)]
    pub title: String,
    pub risk: ActionRiskConfig,
}

impl ActionConfig {
    /// Display title; a blank title falls back to the tool name.
    pub fn display_title(&self) -> &str {
        if self.title.trim().is_empty() {
            &self.tool.name
        } else {
            &self.title
        }
    }
}

/// Host reply to `hook.request`: exactly one of `result` or `error` must be present.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HookResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AxiomError>,
}

impl HookResponse {
    /// Success response carrying a result object.
    pub fn from_result(result: Value) -> Self {
        Self {
            result: Some(result),
            error: None,
        }
    }

    /// Error response terminating (or cancelling) the hook call.
    pub fn from_error(error: AxiomError) -> Self {
        Self {
            result: None,
            error: Some(error),
        }
    }
}

impl<'de> Deserialize<'de> for HookResponse {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let Value::Object(mut map) = value else {
            return Err(serde::de::Error::custom(
                "hook response must be a JSON object",
            ));
        };
        if let Some(key) = map
            .keys()
            .find(|k| k.as_str() != "result" && k.as_str() != "error")
        {
            return Err(serde::de::Error::custom(format!(
                "unknown hook response field {key:?}"
            )));
        }
        let has_result = map.contains_key("result");
        let has_error = map.contains_key("error");
        match (has_result, has_error) {
            (true, false) => Ok(Self {
                result: map.remove("result"),
                error: None,
            }),
            (false, true) => {
                let raw = map.remove("error").unwrap_or(Value::Null);
                let error: AxiomError =
                    serde_json::from_value(raw).map_err(serde::de::Error::custom)?;
                Ok(Self {
                    result: None,
                    error: Some(error),
                })
            }
            _ => Err(serde::de::Error::custom(
                "hook response must contain exactly one of result or error",
            )),
        }
    }
}

impl JsonSchema for HookResponse {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "HookResponse".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let error = serde_json::to_value(generator.subschema_for::<AxiomError>()).unwrap();
        let value = serde_json::json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": { "result": {} },
                    "required": ["result"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": { "error": error },
                    "required": ["error"],
                    "additionalProperties": false
                }
            ]
        });
        schemars::Schema::try_from(value).expect("valid hook response schema")
    }
}

/// Helper used by schema export to include every named input/backfill type.
pub fn config_schema_types_marker(_: &Value) {}
