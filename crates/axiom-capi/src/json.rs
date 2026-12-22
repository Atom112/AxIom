//! JSON parse/serialize helpers for the C ABI boundary.

use axiom_core::{AxiomError, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub(crate) fn parse_json<T: DeserializeOwned>(text: &str, what: &str) -> Result<T> {
    serde_json::from_str(text)
        .map_err(|e| AxiomError::invalid_argument(format!("invalid {what} JSON: {e}")))
}

pub(crate) fn to_json<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value)
        .map_err(|_| AxiomError::internal("failed to serialize JSON"))
}
