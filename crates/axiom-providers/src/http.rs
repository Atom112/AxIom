//! Shared HTTP helpers for built-in providers.

use std::time::Duration;

use axiom_core::{AxiomError, ProviderConfig, ProviderError};
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};

pub const OPENAI_DEFAULT_BASE: &str = "https://api.openai.com/v1";
pub const ANTHROPIC_DEFAULT_BASE: &str = "https://api.anthropic.com/v1";

/// Upper bound for establishing a connection to a provider endpoint.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum time a stream may go without producing bytes before failing with a network error.
/// Deliberately not a total-request timeout: healthy long generations must survive.
pub(crate) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub fn build_client() -> Result<reqwest::Client, AxiomError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|_| AxiomError::internal("failed to build HTTP client"))
}

pub fn resolve_base_url(configured: Option<&str>, default: &str) -> String {
    let base = configured.unwrap_or(default).trim_end_matches('/');
    base.to_owned()
}

pub fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

pub fn apply_custom_headers(
    mut builder: reqwest::RequestBuilder,
    headers: &std::collections::BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder
}

pub fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    let seconds: u64 = value.parse().ok()?;
    seconds.checked_mul(1000)
}

pub fn status_error(status: StatusCode, headers: &HeaderMap) -> ProviderError {
    let code = status.as_u16();
    ProviderError::http(code, format!("provider returned HTTP {code}"))
        .with_retry_after_ms(parse_retry_after(headers))
}

pub fn reject_reserved_extra(
    extra: &Map<String, Value>,
    reserved: &[&str],
) -> Result<(), ProviderError> {
    for key in extra.keys() {
        if reserved.contains(&key.as_str()) {
            return Err(ProviderError::new(format!(
                "generation params.extra must not override reserved field {key:?}"
            )));
        }
    }
    Ok(())
}

pub fn cancelled_error() -> ProviderError {
    ProviderError::new("cancelled")
}

/// Ensures a custom ProviderConfig can be turned into an HTTP provider (called by build_provider).
// Retained pending the dead-code audit (plan 012); do not remove here.
#[allow(dead_code)]
pub fn validate_config(config: &ProviderConfig) -> Result<(), AxiomError> {
    axiom_core::config::validate_provider_config(config)
}
