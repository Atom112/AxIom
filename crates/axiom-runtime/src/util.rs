//! Small runtime utilities.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current Unix time in milliseconds. Informational only; events are ordered by `seq`.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

static JITTER_SEED: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// Cheap pseudo-random value in `[0, 1)` used for retry jitter.
pub(crate) fn jitter_unit() -> f64 {
    let mut x = JITTER_SEED.load(Ordering::Relaxed)
        ^ now_ms().wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ 0x94D0_49BB_1331_11EB;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    JITTER_SEED.store(x, Ordering::Relaxed);
    ((x >> 11) as f64) / ((1u64 << 53) as f64)
}
