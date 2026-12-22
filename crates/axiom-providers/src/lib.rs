//! Built-in streaming model providers and shared retry/SSE machinery.

pub mod anthropic;
mod http;
pub mod openai;
pub mod retry;
pub mod sse;

use std::sync::Arc;

use axiom_core::config::{ProviderConfig, ProviderKind, validate_provider_config};
use axiom_core::{AxiomError, Provider};

pub use anthropic::Anthropic;
pub use openai::OpenAiCompatible;
pub use retry::RetryPolicy;

/// Constructs the built-in provider selected by `config.kind`, validating URL/headers first.
pub fn build_provider(config: ProviderConfig) -> Result<Arc<dyn Provider>, AxiomError> {
    validate_provider_config(&config)?;
    let provider: Arc<dyn Provider> = match config.kind {
        ProviderKind::OpenAiCompatible => Arc::new(OpenAiCompatible::new(config)?),
        ProviderKind::Anthropic => Arc::new(Anthropic::new(config)?),
    };
    Ok(provider)
}
