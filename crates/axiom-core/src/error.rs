//! Stable error codes and error payloads shared by every AxIom layer.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Stable v1 error codes. Numeric values are part of the C ABI and are append-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArgument,
    InvalidState,
    NotFound,
    SessionBusy,
    ProviderError,
    Cancelled,
    Internal,
    AbiMismatch,
    PermissionDenied,
}

impl ErrorCode {
    /// Every v1 error code in numeric order.
    pub const ALL: [ErrorCode; 9] = [
        ErrorCode::InvalidArgument,
        ErrorCode::InvalidState,
        ErrorCode::NotFound,
        ErrorCode::SessionBusy,
        ErrorCode::ProviderError,
        ErrorCode::Cancelled,
        ErrorCode::Internal,
        ErrorCode::AbiMismatch,
        ErrorCode::PermissionDenied,
    ];

    /// Wire-code spelling (`snake_case`).
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::InvalidArgument => "invalid_argument",
            ErrorCode::InvalidState => "invalid_state",
            ErrorCode::NotFound => "not_found",
            ErrorCode::SessionBusy => "session_busy",
            ErrorCode::ProviderError => "provider_error",
            ErrorCode::Cancelled => "cancelled",
            ErrorCode::Internal => "internal",
            ErrorCode::AbiMismatch => "abi_mismatch",
            ErrorCode::PermissionDenied => "permission_denied",
        }
    }

    /// Stable ABI integer mapping.
    pub const fn to_i32(self) -> i32 {
        match self {
            ErrorCode::InvalidArgument => -1,
            ErrorCode::InvalidState => -2,
            ErrorCode::NotFound => -3,
            ErrorCode::SessionBusy => -4,
            ErrorCode::ProviderError => -5,
            ErrorCode::Cancelled => -6,
            ErrorCode::Internal => -7,
            ErrorCode::AbiMismatch => -8,
            ErrorCode::PermissionDenied => -9,
        }
    }

    /// Returns the code for an ABI integer; `0` and unknown values are rejected.
    pub const fn from_i32(value: i32) -> Option<Self> {
        match value {
            -1 => Some(ErrorCode::InvalidArgument),
            -2 => Some(ErrorCode::InvalidState),
            -3 => Some(ErrorCode::NotFound),
            -4 => Some(ErrorCode::SessionBusy),
            -5 => Some(ErrorCode::ProviderError),
            -6 => Some(ErrorCode::Cancelled),
            -7 => Some(ErrorCode::Internal),
            -8 => Some(ErrorCode::AbiMismatch),
            -9 => Some(ErrorCode::PermissionDenied),
            _ => None,
        }
    }

    /// Parses a wire-code spelling; unknown spellings are rejected.
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == code)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The uniform error payload crossing every AxIom boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AxiomError {
    pub code: ErrorCode,
    pub message: String,
}

impl AxiomError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArgument, message)
    }

    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidState, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    pub fn session_busy(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::SessionBusy, message)
    }

    pub fn provider_error(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ProviderError, message)
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Cancelled, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    pub fn abi_mismatch(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::AbiMismatch, message)
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::PermissionDenied, message)
    }

    /// Stable ABI integer for this error's code.
    pub const fn code_i32(&self) -> i32 {
        self.code.to_i32()
    }
}

impl fmt::Display for AxiomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for AxiomError {}

/// Alias used by [`crate::Tool::call`].
pub type ToolError = AxiomError;

/// Provider stream/runtime error. `code` is fixed to `"provider_error"` on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub message: String,
    pub status: Option<u16>,
    pub network: Option<bool>,
    pub retry_after_ms: Option<u64>,
}

impl ProviderError {
    pub const CODE: &'static str = "provider_error";

    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            network: None,
            retry_after_ms: None,
        }
    }

    pub fn http(status: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: Some(status),
            network: None,
            retry_after_ms: None,
        }
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            network: Some(true),
            retry_after_ms: None,
        }
    }

    pub fn with_retry_after_ms(mut self, ms: Option<u64>) -> Self {
        self.retry_after_ms = ms;
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    /// True for 429, 5xx, and network failures (frozen retry policy table #9).
    pub fn is_retryable(&self) -> bool {
        if self.network == Some(true) {
            return true;
        }
        matches!(self.status, Some(429) | Some(500..=599))
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "provider_error: {}", self.message)
    }
}

impl std::error::Error for ProviderError {}

impl From<ProviderError> for AxiomError {
    fn from(value: ProviderError) -> Self {
        AxiomError::provider_error(value.message)
    }
}

impl Serialize for ProviderError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("code", Self::CODE)?;
        map.serialize_entry("message", &self.message)?;
        if let Some(status) = self.status {
            map.serialize_entry("status", &status)?;
        }
        if let Some(network) = self.network {
            map.serialize_entry("network", &network)?;
        }
        if let Some(ra) = self.retry_after_ms {
            map.serialize_entry("retry_after_ms", &ra)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ProviderError {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as DeError;
        let mut map = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        if let Some(code) = map.remove("code") {
            let code = code
                .as_str()
                .ok_or_else(|| DeError::custom("provider error code must be a string"))?;
            if code != Self::CODE {
                return Err(DeError::custom(format!(
                    "provider error code must be {:?}",
                    Self::CODE
                )));
            }
        }
        let message = match map.remove("message") {
            Some(v) => v
                .as_str()
                .ok_or_else(|| DeError::custom("provider error message must be a string"))?
                .to_owned(),
            None => return Err(DeError::missing_field("message")),
        };
        let status = match map.remove("status") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                v.as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .ok_or_else(|| DeError::custom("provider error status must be u16"))?,
            ),
        };
        let network = match map.remove("network") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                v.as_bool()
                    .ok_or_else(|| DeError::custom("provider error network must be bool"))?,
            ),
        };
        let retry_after_ms = match map.remove("retry_after_ms") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                v.as_u64()
                    .ok_or_else(|| DeError::custom("provider error retry_after_ms must be u64"))?,
            ),
        };
        if !map.is_empty() {
            return Err(DeError::custom("unknown field in provider error"));
        }
        Ok(Self {
            message,
            status,
            network,
            retry_after_ms,
        })
    }
}

impl JsonSchema for ProviderError {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ProviderError".into()
    }

    fn json_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "object",
            "properties": {
                "code": { "const": "provider_error" },
                "message": { "type": "string" },
                "status": { "type": "integer", "minimum": 0, "maximum": 65535 },
                "network": { "type": "boolean" },
                "retry_after_ms": { "type": "integer", "minimum": 0 }
            },
            "required": ["code", "message"],
            "additionalProperties": false
        })
    }
}

/// Alias for the crate-wide result type.
pub type Result<T, E = AxiomError> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eight_error_codes_are_bijective_and_unknowns_rejected() {
        let pairs = [
            (ErrorCode::InvalidArgument, -1, "invalid_argument"),
            (ErrorCode::InvalidState, -2, "invalid_state"),
            (ErrorCode::NotFound, -3, "not_found"),
            (ErrorCode::SessionBusy, -4, "session_busy"),
            (ErrorCode::ProviderError, -5, "provider_error"),
            (ErrorCode::Cancelled, -6, "cancelled"),
            (ErrorCode::Internal, -7, "internal"),
            (ErrorCode::AbiMismatch, -8, "abi_mismatch"),
            (ErrorCode::PermissionDenied, -9, "permission_denied"),
        ];
        for (code, numeric, text) in pairs {
            assert_eq!(code.to_i32(), numeric);
            assert_eq!(ErrorCode::from_i32(numeric), Some(code));
            assert_eq!(code.as_str(), text);
            assert_eq!(ErrorCode::from_code(text), Some(code));
        }
        assert_eq!(ErrorCode::from_i32(0), None);
        assert_eq!(ErrorCode::from_i32(-10), None);
        assert_eq!(ErrorCode::from_i32(42), None);
        assert_eq!(ErrorCode::from_code("ok"), None);
        assert_eq!(ErrorCode::from_code("unknown"), None);
        for code in ErrorCode::ALL {
            let round = ErrorCode::from_i32(code.to_i32()).expect("round trip");
            assert_eq!(round, code);
            assert_eq!(ErrorCode::from_code(round.as_str()), Some(code));
        }
    }
}
