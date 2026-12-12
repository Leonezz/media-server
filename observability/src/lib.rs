//! Protocol-agnostic observability, sliding-window meters, runtime introspection, and
//! key-event timeline for `yams`.
//!
//! Business crates interact exclusively with four unified, zero-convention facets:
//! 1. **Low-cardinality TSDB metrics**: [`counter!`], [`gauge!`], [`histogram!`]
//! 2. **Key signaling & protocol events**: [`obs_event!`]
//! 3. **In-process lock-free instruments & cells**: [`Counter`], [`RateWindow`], [`StallTracker`],
//!    [`LatencyWindow`], [`StateCell`], [`ThrottledCell`]
//! 4. **High-cardinality entity introspection**: [`Introspectable`], [`NodeGuard`], [`ObservabilityHub`]

pub mod cell;
pub mod clock;
pub mod cpu;
pub mod errors;
pub mod event_layer;
pub mod hub;
pub mod introspect;
mod macros;
#[cfg(feature = "otlp-config")]
pub mod otlp;
pub mod window;

#[cfg(test)]
mod tests;

pub use cell::{StateCell, ThrottledCell};
pub use cpu::{
    CpuFunctionHotspot, CpuModuleShare, CpuOverheadSnapshot, CpuProfileReport, CpuSampler,
    CpuThreadShare, ObservabilityCapabilities, capture_cpu_profile,
};
pub use errors::{ObservabilityError, ObservabilityResult};
pub use event_layer::{
    EVENT_TARGET, EventLevel, EventQuery, EventReceiver, EventRecord, EventRingLayer,
    EventStoreConfig,
};
#[cfg(feature = "json-schema")]
pub use hub::snapshot_json_schema;
pub use hub::{ObservabilityConfig, ObservabilityHub, OverviewReport};
pub use introspect::{Introspectable, NodeGuard, NodeLifecycle, NodeMeta, NodeReport};
#[cfg(feature = "otlp-config")]
pub use otlp::{OtlpConfig, OtlpEndpoint, OtlpTraceLayer};
pub use window::{
    Counter, LatencyStats, LatencyWindow, RateStats, RateWindow, StallStats, StallTracker,
};

#[doc(hidden)]
pub mod __private {
    pub use tracing;

    #[cfg(feature = "enabled")]
    pub use metrics;

    #[cfg(not(feature = "enabled"))]
    #[derive(Debug, Clone, Copy)]
    pub struct NoopCounter;

    #[cfg(not(feature = "enabled"))]
    impl NoopCounter {
        #[inline(always)]
        pub fn increment(&self, _v: u64) {}
        #[inline(always)]
        pub fn absolute(&self, _v: u64) {}
    }

    #[cfg(not(feature = "enabled"))]
    #[derive(Debug, Clone, Copy)]
    pub struct NoopGauge;

    #[cfg(not(feature = "enabled"))]
    impl NoopGauge {
        #[inline(always)]
        pub fn increment(&self, _v: f64) {}
        #[inline(always)]
        pub fn decrement(&self, _v: f64) {}
        #[inline(always)]
        pub fn set(&self, _v: f64) {}
    }

    #[cfg(not(feature = "enabled"))]
    pub trait NoopRecordValue {}
    #[cfg(not(feature = "enabled"))]
    impl NoopRecordValue for f64 {}
    #[cfg(not(feature = "enabled"))]
    impl NoopRecordValue for f32 {}
    #[cfg(not(feature = "enabled"))]
    impl NoopRecordValue for u64 {}
    #[cfg(not(feature = "enabled"))]
    impl NoopRecordValue for u32 {}
    #[cfg(not(feature = "enabled"))]
    impl NoopRecordValue for usize {}
    #[cfg(not(feature = "enabled"))]
    impl NoopRecordValue for std::time::Duration {}

    #[cfg(not(feature = "enabled"))]
    #[derive(Debug, Clone, Copy)]
    pub struct NoopHistogram;

    #[cfg(not(feature = "enabled"))]
    impl NoopHistogram {
        #[inline(always)]
        pub fn record<V: NoopRecordValue>(&self, _v: V) {}
    }
}
