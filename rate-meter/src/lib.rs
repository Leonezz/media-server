//! Monotonic clocks and rate values shared by protocol and observation code.
//! Only consumers collecting real samples need the atomic window implementation.
use serde::{Deserialize, Serialize};

pub mod clock;
#[cfg(feature = "window")]
mod window;
#[cfg(feature = "window")]
pub use window::{Buckets, RateWindow};

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct RateStats {
    pub total: u64,
    pub per_sec: f64,
}

impl RateStats {
    /// Convert a byte-rate (`bytes/s`) into kilobits per second (`kbps`).
    #[inline]
    pub fn kbps(&self) -> f64 {
        (self.per_sec * 8.0) / 1000.0
    }
}
