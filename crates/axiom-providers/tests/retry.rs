//! Unit tests for the shared retry policy decision table.

use std::time::Duration;

use axiom_core::{ProviderError, RetryConfig};
use axiom_providers::RetryPolicy;

fn policy(max_retries: u32, base: u64, max: u64) -> RetryPolicy {
    RetryPolicy::from(RetryConfig {
        max_retries,
        base_delay_ms: base,
        max_delay_ms: max,
    })
}

#[test]
fn only_retryable_errors_and_attempt_bounds_yield_delays() {
    let p = policy(3, 250, 8000);
    let err429 = ProviderError::http(429, "slow");
    let err500 = ProviderError::http(500, "err");
    let err503 = ProviderError::http(503, "err");
    let net = ProviderError::network("offline");
    let err401 = ProviderError::http(401, "no");
    let err400 = ProviderError::http(400, "bad");
    let plain = ProviderError::new("protocol");
    assert!(p.delay(&err429, 1, 0.5).is_some());
    assert!(p.delay(&err500, 1, 0.5).is_some());
    assert!(p.delay(&err503, 1, 0.5).is_some());
    assert!(p.delay(&net, 1, 0.5).is_some());
    assert!(p.delay(&err401, 1, 0.5).is_none());
    assert!(p.delay(&err400, 1, 0.5).is_none());
    assert!(p.delay(&plain, 1, 0.5).is_none());
    assert!(p.delay(&err429, 0, 0.5).is_none());
    assert!(p.delay(&err429, 4, 0.5).is_none());
    assert!(p.delay(&err429, 3, 0.5).is_some());
    let disabled = policy(0, 250, 8000);
    assert!(disabled.delay(&err429, 1, 0.5).is_none());
}

#[test]
fn exponential_cap_jitter_floor_and_retry_after() {
    let p = policy(10, 100, 800);
    // cap = min(800, 100 * 2^(n-1)); jitter 0.5 => floor(cap * 0.5)
    assert_eq!(
        p.delay(&ProviderError::http(429, "x"), 1, 0.5),
        Some(Duration::from_millis(50))
    );
    assert_eq!(
        p.delay(&ProviderError::http(429, "x"), 2, 0.5),
        Some(Duration::from_millis(100))
    );
    assert_eq!(
        p.delay(&ProviderError::http(429, "x"), 3, 0.5),
        Some(Duration::from_millis(200))
    );
    assert_eq!(
        p.delay(&ProviderError::http(429, "x"), 4, 0.5),
        Some(Duration::from_millis(400))
    );
    assert_eq!(
        p.delay(&ProviderError::http(429, "x"), 5, 0.5),
        Some(Duration::from_millis(400))
    ); // capped at 800
    assert_eq!(
        p.delay(&ProviderError::http(429, "x"), 1, 0.0),
        Some(Duration::from_millis(0))
    );
    assert_eq!(
        p.delay(&ProviderError::http(429, "x"), 1, 0.9999),
        Some(Duration::from_millis(99))
    );
    assert_eq!(
        p.delay(&ProviderError::http(429, "x"), 1, 1.0),
        Some(Duration::from_millis(100))
    );
    // Unknown jitter falls back to 0.
    assert_eq!(
        p.delay(&ProviderError::http(429, "x"), 1, f64::NAN),
        Some(Duration::from_millis(0))
    );

    // Retry-After is a lower bound, even above the exponential cap.
    let ra = ProviderError::http(429, "x").with_retry_after_ms(Some(500));
    assert_eq!(p.delay(&ra, 1, 0.5), Some(Duration::from_millis(500)));
    let ra_big = ProviderError::http(429, "x").with_retry_after_ms(Some(5000));
    assert_eq!(p.delay(&ra_big, 1, 0.5), Some(Duration::from_millis(5000)));
    // A small Retry-After leaves the exponential delay unchanged.
    let ra_small = ProviderError::http(429, "x").with_retry_after_ms(Some(10));
    assert_eq!(p.delay(&ra_small, 2, 0.5), Some(Duration::from_millis(100)));
}

#[test]
fn saturating_arithmetic_does_not_overflow() {
    let p = policy(64, u64::MAX / 2, u64::MAX);
    let d = p.delay(&ProviderError::http(429, "x"), 64, 0.5).unwrap();
    assert!(d.as_secs() > 100);
    let p2 = policy(64, 1000, 0);
    assert_eq!(
        p2.delay(&ProviderError::http(429, "x"), 1, 0.5),
        Some(Duration::from_millis(0))
    );
    let p3 = policy(64, 0, 1000);
    assert_eq!(
        p3.delay(&ProviderError::http(429, "x"), 3, 0.5),
        Some(Duration::from_millis(0))
    );
    let ra = ProviderError::http(429, "x").with_retry_after_ms(Some(u64::MAX));
    assert_eq!(p2.delay(&ra, 1, 0.5), Some(Duration::from_millis(u64::MAX)));
}
