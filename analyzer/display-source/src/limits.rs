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
pub struct ReplayCooldown(Option<(Configuration, Instant)>);

impl ReplayCooldown {
    pub fn blocked(&self, key: Configuration, now: Instant) -> bool {
        self.0
            .is_some_and(|(failed, until)| key == failed && now < until)
    }

    pub fn failed(&mut self, key: Configuration, now: Instant) {
        self.0 = Some((key, now + Duration::from_secs(5)));
    }

    pub fn succeeded(&mut self) {
        self.0 = None;
    }
}
