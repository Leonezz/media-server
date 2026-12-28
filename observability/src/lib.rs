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
pub use rate_meter::clock;
pub mod cpu;
pub mod errors;
pub mod event_layer;
pub mod hub;
pub mod introspect;
#[cfg(feature = "host-logging")]
mod log_filter;
mod macros;
#[cfg(feature = "otlp-config")]
pub mod otlp;
pub mod window;

/// Apply as a global metadata filter on host subscribers, in addition to
/// their configured verbosity. Quinn's DEBUG and TRACE call sites can dump
/// transport errors and whole frames, including arbitrary peer close text.
/// Application events with the reviewed connection code remain available.
#[cfg(feature = "enabled")]
pub fn allow_transport_log(metadata: &tracing::Metadata<'_>) -> bool {
    let target = metadata.target();
    *metadata.level() <= tracing::Level::INFO
        || (target != "quinn_proto" && !target.starts_with("quinn_proto::"))
}

/// An immutable causal link to the span that registered a publication.
/// Does not keep the request or its span alive for the duration of the stream.
#[derive(Clone, Default)]
pub struct PublicationTrace {
    #[cfg(feature = "otlp")]
    context: Option<std::sync::Arc<opentelemetry::trace::SpanContext>>,
}

impl std::fmt::Debug for PublicationTrace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublicationTrace").finish_non_exhaustive()
    }
}

impl PublicationTrace {
    pub fn capture() -> Self {
        #[cfg(feature = "otlp")]
        {
            use opentelemetry::trace::TraceContextExt;
            use tracing_opentelemetry::OpenTelemetrySpanExt;
            let cx = tracing::Span::current().context();
            let span = cx.span();
            let context = span.span_context();
            Self {
                context: context
                    .is_valid()
                    .then(|| std::sync::Arc::new(context.clone())),
            }
        }
        #[cfg(not(feature = "otlp"))]
        Self::default()
    }

    pub fn link_current(&self) {
        #[cfg(feature = "otlp")]
        if let Some(context) = self.context.as_deref() {
            use tracing_opentelemetry::OpenTelemetrySpanExt;
            tracing::Span::current().add_link(context.clone());
        }
    }
}

#[cfg(test)]
mod tests;

pub use cell::{StateCell, ThrottledCell};
pub use cpu::{
    CpuFunctionHotspot, CpuModuleShare, CpuOverheadSnapshot, CpuProfileReport,
    CpuProfilingUnavailable, CpuSampler, CpuThreadShare, ObservabilityCapabilities,
    capture_cpu_profile,
};
pub use errors::{ObservabilityError, ObservabilityResult};
pub use event_layer::{
    EVENT_TARGET, EventLevel, EventPage, EventQuery, EventReceiver, EventRecord, EventSink,
    EventStats, EventStoreConfig, PageStatus,
};
#[cfg(feature = "json-schema")]
pub use hub::snapshot_json_schema;
pub use hub::{ObservabilityConfig, ObservabilityHub, OverviewReport, TelemetryRuntime};
pub use introspect::{Introspectable, NodeGuard, NodeLifecycle, NodeMeta, NodeReport};
#[cfg(feature = "host-logging")]
pub use log_filter::env_filter_or;
#[cfg(feature = "otlp-config")]
pub use otlp::{OtlpConfig, OtlpEndpoint, OtlpRuntime};
pub use window::{
    Counter, LatencyStats, LatencyWindow, RateStats, RateWindow, StallStats, StallTracker,
    VideoProgress,
};

#[doc(hidden)]
pub mod __private {
    pub use serde_json;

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
