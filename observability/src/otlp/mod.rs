//! Application-owned OpenTelemetry trace provider with bounded batching.
mod config;

/// Process-local counts for one exporter. Spans and HTTP attempts have
/// different units, since a successful response may reject part of a batch.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub struct TraceExportStats {
    pub queued: usize,
    pub dropped: u64,
    pub accepted: u64,
    pub failed: u64,
    pub timed_out_requests: u64,
    pub rejected_requests: u64,
}

#[cfg(feature = "otlp")]
mod layer;
pub use config::{InvalidEndpoint, OtlpConfig, OtlpEndpoint};
#[cfg(feature = "otlp")]
pub use layer::OtlpRuntime;

#[cfg(not(feature = "otlp"))]
pub struct OtlpRuntime<'scope>(std::marker::PhantomData<&'scope ()>);
#[cfg(not(feature = "otlp"))]
impl<'scope> OtlpRuntime<'scope> {
    pub async fn start(
        _: &'scope std::thread::Scope<'scope, '_>,
        _: OtlpConfig,
    ) -> crate::ObservabilityResult<Self> {
        Ok(Self(std::marker::PhantomData))
    }
    pub fn stats(&self) -> Option<TraceExportStats> {
        None
    }
    pub async fn shutdown(self) -> crate::ObservabilityResult<()> {
        Ok(())
    }
}
