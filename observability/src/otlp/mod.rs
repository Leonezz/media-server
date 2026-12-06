//! Optional compile-time OpenTelemetry OTLP/HTTP v1 JSON trace exporter (`--features otlp`).
//!
//! Design goals:
//! - **Zero business-crate changes**: attaches as a `tracing_subscriber::Layer`.
//! - **Zero heavy gRPC/tonic bloat**: batches spans asynchronously over non-blocking HTTP/1.1 JSON
//!   (`POST /v1/traces`) compatible with Jaeger (`:4318`), Grafana Tempo, OTel Collector & SigNoz.
//! - **Correlated media lifecycle traces**: groups `obs_event!` signaling/media events belonging to
//!   the same `app/stream` or `session_id` under a shared W3C `traceId` alongside explicit HTTP/RPC spans.

mod config;
#[cfg(feature = "otlp")]
mod exporter;
#[cfg(feature = "otlp")]
mod layer;
#[cfg(feature = "otlp")]
mod model;

pub use config::{OtlpConfig, normalize_otlp_traces_endpoint};

#[cfg(feature = "otlp")]
pub use layer::OtlpTraceLayer;

#[cfg(not(feature = "otlp"))]
mod noop {
    use super::OtlpConfig;

    #[derive(Debug, Clone, Copy, Default)]
    pub struct OtlpTraceLayer;

    impl OtlpTraceLayer {
        pub fn new(_config: OtlpConfig) -> Self {
            Self
        }
    }

    #[cfg(feature = "enabled")]
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for OtlpTraceLayer {}
}

#[cfg(not(feature = "otlp"))]
pub use noop::OtlpTraceLayer;
