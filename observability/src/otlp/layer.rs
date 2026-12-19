use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

use opentelemetry::{Context, trace::TracerProvider};
use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_otlp::{RetryPolicy, SpanExporter, WithExportConfig, WithHttpConfig};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceResponse;
use opentelemetry_sdk::{
    Resource,
    error::{OTelSdkError, OTelSdkResult},
    trace::{
        BatchConfigBuilder, BatchSpanProcessor, SdkTracerProvider, Span, SpanData,
        SpanExporter as Export, SpanProcessor,
    },
};
use prost::Message;
use tracing_subscriber::{Layer, Registry, filter::filter_fn};

use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

use super::{OtlpConfig, TraceExportStats};
use crate::errors::{ObservabilityError, ObservabilityResult, worker_reason};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Default)]
struct Counts {
    queued: AtomicUsize,
    dropped: AtomicU64,
    accepted: AtomicU64,
    failed: AtomicU64,
    timeouts: AtomicU64,
    rejections: AtomicU64,
    // The SDK issues at most one export at a time per processor.
    partial_rejections: AtomicU64,
}

impl Counts {
    fn snapshot(&self) -> TraceExportStats {
        TraceExportStats {
            queued: self.queued.load(Relaxed),
            dropped: self.dropped.load(Relaxed),
            accepted: self.accepted.load(Relaxed),
            failed: self.failed.load(Relaxed),
            timed_out_requests: self.timeouts.load(Relaxed),
            rejected_requests: self.rejections.load(Relaxed),
        }
    }
}

// The SDK uses a non-blocking queue but exposes no per-drop callback. Reserve
// one slot before submitting a span, release it when the SDK starts a batch.
// The SDK queue has the exact same capacity, so there is no second backlog.
#[derive(Debug)]
struct BoundedProcessor {
    inner: BatchSpanProcessor,
    counts: Arc<Counts>,
    capacity: usize,
}

impl SpanProcessor for BoundedProcessor {
    fn on_start(&self, span: &mut Span, cx: &Context) {
        self.inner.on_start(span, cx)
    }
    fn on_end(&self, span: SpanData) {
        if self
            .counts
            .queued
            .try_update(Relaxed, Relaxed, |n| (n < self.capacity).then_some(n + 1))
            .is_err()
        {
            self.counts.dropped.fetch_add(1, Relaxed);
            crate::counter!("yams_trace_spans_dropped_total","reason"=>"queue_full").increment(1);
            return;
        }
        self.inner.on_end(span);
    }
    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }
    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }
    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource)
    }
}

#[derive(Debug)]
struct MonitoredHttp {
    client: reqwest::blocking::Client,
    counts: Arc<Counts>,
}

#[async_trait::async_trait]
impl HttpClient for MonitoredHttp {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let result = self.client.send_bytes(request).await;
        let outcome = match &result {
            Ok(response) if !response.status().is_success() => {
                self.counts.rejections.fetch_add(1, Relaxed);
                "rejected"
            }
            Ok(response) => {
                let Ok(reply) = ExportTraceServiceResponse::decode(response.body().clone()) else {
                    crate::counter!("yams_trace_http_requests_total","outcome"=>"invalid_response")
                        .increment(1);
                    return Err("invalid collector reply".into());
                };
                if let Some(partial) = reply.partial_success
                    && partial.rejected_spans > 0
                {
                    self.counts
                        .partial_rejections
                        .store(partial.rejected_spans as u64, Relaxed);
                    "partial"
                } else {
                    "ok"
                }
            }
            Err(error)
                if error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout)
                    || error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut) =>
            {
                self.counts.timeouts.fetch_add(1, Relaxed);
                "timeout"
            }
            Err(_) => "transport_error",
        };
        crate::counter!("yams_trace_http_requests_total","outcome"=>outcome).increment(1);
        result
    }
}

#[derive(Debug)]
struct MonitoredExporter {
    inner: SpanExporter,
    counts: Arc<Counts>,
}

impl Export for MonitoredExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let size = batch.len() as u64;
        self.counts.queued.fetch_sub(batch.len(), Relaxed);
        let result = self.inner.export(batch).await;
        let rejected = self.counts.partial_rejections.swap(0, Relaxed).min(size);
        let failed = if result.is_err() { size } else { rejected };
        self.counts.failed.fetch_add(failed, Relaxed);
        self.counts.accepted.fetch_add(size - failed, Relaxed);
        if failed > 0 {
            crate::counter!("yams_trace_spans_exported_total","outcome"=>"failed")
                .increment(failed);
        }
        if size > failed {
            crate::counter!("yams_trace_spans_exported_total","outcome"=>"ok")
                .increment(size - failed);
        }
        result
    }
    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }
    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }
    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

/// No global provider is installed. The host attaches this layer to its subscriber.
pub struct OtlpRuntime(Option<(SdkTracerProvider, Arc<Counts>)>);

impl OtlpRuntime {
    pub async fn start(config: OtlpConfig) -> ObservabilityResult<Self> {
        Self::start_with_limits(config, 2048, 128, Duration::from_secs(3)).await
    }

    async fn start_with_limits(
        config: OtlpConfig,
        capacity: usize,
        batch_size: usize,
        timeout: Duration,
    ) -> ObservabilityResult<Self> {
        if !config.enabled {
            return Ok(Self(None));
        }
        tokio::task::spawn_blocking(move || {
            let counts = Arc::<Counts>::default();
            let client = reqwest::blocking::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(timeout)
                .build()
                .ctx(ObservabilityError::OtlpClient, |_| {
                    frame!("otlp.http_client", timeout_ms = timeout.as_millis() as u64)
                        .with_reason(reason!("otlp.http_client"))
                })?;
            let exporter = SpanExporter::builder()
                .with_http()
                .with_http_client(MonitoredHttp {
                    client,
                    counts: counts.clone(),
                })
                .with_endpoint(config.endpoint.0.to_string())
                .with_timeout(timeout)
                // One bounded attempt per batch. Backoff and retry belong at
                // the local collector, never on the media service's queue.
                .with_retry_policy(RetryPolicy::disabled())
                .build()
                .ctx(ObservabilityError::OtlpExporter, |error| {
                    let reason = match error {
                        opentelemetry_otlp::ExporterBuildError::InvalidConfiguration(_) => {
                            reason!("otlp.config")
                        }
                        opentelemetry_otlp::ExporterBuildError::InternalFailure(_) => {
                            reason!("otlp.exporter")
                        }
                    };
                    frame!("otlp.exporter", capacity, batch_size).with_reason(reason)
                })?;
            let batch = BatchConfigBuilder::default()
                .with_max_queue_size(capacity)
                .with_max_export_batch_size(batch_size)
                .with_scheduled_delay(Duration::from_secs(1))
                .build();
            let processor = BatchSpanProcessor::builder(MonitoredExporter {
                inner: exporter,
                counts: counts.clone(),
            })
            .with_batch_config(batch)
            .build();
            let provider = SdkTracerProvider::builder()
                .with_span_processor(BoundedProcessor {
                    inner: processor,
                    counts: counts.clone(),
                    capacity,
                })
                .with_resource(
                    Resource::builder_empty()
                        .with_service_name(config.service_name)
                        .build(),
                )
                .build();
            Ok(Self(Some((provider, counts))))
        })
        .await
        .ctx(ObservabilityError::OtlpStartupWorker, |error| {
            frame!("otlp.start_worker").with_reason(worker_reason(error))
        })?
    }

    pub fn stats(&self) -> Option<TraceExportStats> {
        self.0.as_ref().map(|(_, counts)| counts.snapshot())
    }

    /// Only explicitly approved spans can reach the collector. Diagnostic events,
    /// including raw media captures and endpoint attributes, are never exported.
    pub fn layer(&self) -> Option<impl Layer<Registry> + Send + Sync + 'static> {
        self.0.as_ref().map(|(p, _)| {
            tracing_opentelemetry::layer()
                .with_tracer(p.tracer("yams"))
                .with_location(false)
                .with_filter(filter_fn(|m| m.is_span() && m.target() == "yams.span"))
        })
    }

    /// Drain off the async runtime. The host decides how to report a secondary
    /// telemetry failure without replacing its application exit status.
    pub async fn shutdown(mut self) -> ObservabilityResult<()> {
        let Some((provider, counts)) = self.0.take() else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || shutdown_provider(provider, &counts))
            .await
            .ctx(ObservabilityError::OtlpShutdownWorker, |error| {
                frame!("otlp.shutdown_worker").with_reason(worker_reason(error))
            })
            .and_then(|result| result)
            .inspect_err(|_| record_shutdown_failure())
    }
}

fn record_shutdown_failure() {
    crate::counter!("yams_trace_shutdown_failures_total").increment(1);
}

fn shutdown_provider(provider: SdkTracerProvider, counts: &Counts) -> ObservabilityResult<()> {
    provider.shutdown_with_timeout(SHUTDOWN_TIMEOUT).ctx(
        ObservabilityError::OtlpShutdown,
        |error| {
            let reason = match error {
                OTelSdkError::AlreadyShutdown => reason!("otlp.already_shutdown"),
                OTelSdkError::Timeout(_) => reason!("otlp.shutdown_timeout"),
                OTelSdkError::InternalFailure(_) => reason!("otlp.shutdown"),
            };
            frame!(
                "otlp.shutdown",
                timeout_ms = SHUTDOWN_TIMEOUT.as_millis() as u64,
                queued = counts.queued.load(Relaxed),
                failed = counts.failed.load(Relaxed)
            )
            .with_reason(reason)
        },
    )
}

impl Drop for OtlpRuntime {
    fn drop(&mut self) {
        if let Some((provider, counts)) = self.0.take() {
            // SDK shutdown is synchronous, including the provider's Drop.
            // Cancellation can drop this object on a Tokio worker or outside a runtime.
            if let Err(error) = std::thread::Builder::new()
                .name("yams-otlp-shutdown".into())
                .spawn(move || {
                    if let Err(error) = shutdown_provider(provider, &counts) {
                        record_shutdown_failure();
                        log_failure!(
                            WARN,
                            "otlp.drop",
                            &error,
                            error.diagnostic_or("otlp.shutdown"),
                            "OTLP shutdown failed after owner drop"
                        );
                    }
                })
            {
                record_shutdown_failure();
                log_failure!(
                    WARN,
                    "otlp.drop_worker",
                    &error,
                    error.diagnostic_or("otlp.shutdown_worker"),
                    "Could not start OTLP shutdown worker"
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
