//! Runtime, provider, session, profile and subagent configuration with shared validation.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::{AxiomError, Result};
use crate::model::{GenerationParams, Message, validate_history};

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
        validate_history(&self.initial_messages)
    }
}

/// Maximum accepted length of a turn input text, in bytes.
pub const MAX_TURN_INPUT_BYTES: usize = 4 * 1024 * 1024;

/// Maximum accepted length of the session-level context, in bytes.
pub const MAX_SESSION_CONTEXT_BYTES: usize = 1024 * 1024;

/// Maximum UTF-8 byte length of a single `tool.progress` delta.
pub const MAX_TOOL_PROGRESS_DELTA_BYTES: usize = 16 * 1024;

/// One user turn input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnInput {
    pub text: String,
}

impl TurnInput {
    pub fn validate(&self) -> Result<()> {
        if self.text.trim().is_empty() {
            return Err(AxiomError::invalid_argument(
                "turn input text must not be blank",
            ));
        }
        if self.text.len() > MAX_TURN_INPUT_BYTES {
            return Err(AxiomError::invalid_argument(
                "turn input exceeds maximum size",
            ));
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

/// Helper used by schema export to include every named input/backfill type.
pub fn config_schema_types_marker(_: &Value) {}
