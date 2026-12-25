//! Per-cursor limits for attempts to replay indexed samples. Decoders keep
//! their own device state and supply the clock at each decision.
use std::time::{Duration, Instant};

use crate::Configuration;

pub(super) const MAX_SAMPLE: usize = 16 << 20;
pub const MAX_REPLAY_BYTES: usize = 64 << 20;
pub const REPLAY_TIMEOUT: Duration = Duration::from_secs(2);

/// Delay repeated failures of the same source configuration. A new source,
/// revision or track can try immediately. Cancellation is not a failure.
#[derive(Debug, Default)]
pub struct ReplayCooldown(Vec<(Configuration, Instant)>);

impl ReplayCooldown {
    pub fn blocked(&self, key: Configuration, now: Instant) -> bool {
        self.0
            .iter()
            .any(|&(failed, until)| key == failed && now < until)
    }

    pub fn failed(&mut self, key: Configuration, now: Instant) {
        // A stream can alternate output layouts, or publish a fresh
        // configuration on every key. Bound retained failures per cursor.
        const MAX_FAILURES: usize = 8;
        self.0
            .retain(|&(failed, until)| failed != key && now < until);
        if self.0.len() == MAX_FAILURES {
            self.0.remove(0);
        }
        self.0.push((key, now + Duration::from_secs(5)));
    }

    pub fn succeeded(&mut self, key: Configuration) {
        self.0.retain(|&(failed, _)| failed != key);
    }
}
