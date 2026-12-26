//! Fast process-relative monotonic clock helpers (`1`-based milliseconds so `0` means unset).

use std::{
    sync::OnceLock,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

static PROCESS_EPOCH: OnceLock<Instant> = OnceLock::new();

#[inline]
pub fn process_epoch() -> Instant {
    *PROCESS_EPOCH.get_or_init(Instant::now)
}

/// Convert a monotonic [`Instant`] to a 1-based millisecond offset from process start.
///
/// Always returns `>= 1` so `AtomicU64::new(0)` unambiguously represents "never recorded".
#[inline]
pub fn instant_to_ms(now: Instant) -> u64 {
    let base = process_epoch();
    now.checked_duration_since(base)
        .map_or(0, |d| d.as_millis() as u64)
        .saturating_add(1)
}

/// Current 1-based monotonic millisecond offset from process start.
#[inline]
pub fn now_ms() -> u64 {
    instant_to_ms(Instant::now())
}

/// Current wall-clock Unix timestamp in milliseconds.
#[inline]
pub fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
