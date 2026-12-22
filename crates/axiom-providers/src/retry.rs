//! Shared retry policy (frozen decision #9). Only the runtime executes retries.

use std::time::Duration;

use axiom_core::{ProviderError, RetryConfig};

/// Retry decision helper derived from [`RetryConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

impl From<RetryConfig> for RetryPolicy {
    fn from(value: RetryConfig) -> Self {
        Self {
            max_retries: value.max_retries,
            base_delay_ms: value.base_delay_ms,
            max_delay_ms: value.max_delay_ms,
        }
    }
}

impl RetryPolicy {
    /// Returns the delay before retry `retry_no` (1-based) for `error`.
    ///
    /// Only 429, 5xx, and network errors are retryable. Delay is
    /// `floor(min(max_delay_ms, base_delay_ms * 2^(retry_no-1)) * jitter)`, raised to at least
    /// `retry_after_ms` when the provider supplied a valid value. All arithmetic saturates.
    pub fn delay(&self, error: &ProviderError, retry_no: u32, jitter: f64) -> Option<Duration> {
        if retry_no == 0 || retry_no > self.max_retries || !error.is_retryable() {
            return None;
        }
        let cap = self.cap_delay(retry_no);
        let jitter = if jitter.is_finite() {
            jitter.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let scaled = ((cap as f64) * jitter).floor();
        let mut delay_ms = if scaled.is_finite() && scaled >= 0.0 {
            scaled.min(u64::MAX as f64) as u64
        } else {
            0
        };
        if let Some(retry_after) = error.retry_after_ms {
            delay_ms = delay_ms.max(retry_after);
        }
        Some(Duration::from_millis(delay_ms))
    }

    fn cap_delay(&self, retry_no: u32) -> u64 {
        let shift = retry_no.saturating_sub(1).min(63);
        let factor = 1u64 << shift;
        let exp = self.base_delay_ms.saturating_mul(factor);
        exp.min(self.max_delay_ms)
    }
}
