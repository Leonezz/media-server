use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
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

use yams_diagnostics::{Diagnostic, FailureCount, Reason, ResultExt, frame, log_failure, reason};

use super::{OtlpConfig, TraceExportStats};
use crate::errors::{ObservabilityError, ObservabilityResult};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(4);
// After cancelling the last HTTP future the SDK must still account for the
// bounded queue and acknowledge shutdown before it can join its batch worker.
const SDK_JOIN_RESERVE: Duration = Duration::from_millis(250);

// The SDK reduces a transport failure to a generic string. Keep the concrete
// cause until the owning exporter knows how many spans were affected.
#[derive(thiserror::Error)]
enum CollectorFailure {
    #[error("collector rejected the batch")]
    Rejected(u16),
    #[error("collector rejected some spans")]
    Partial(u64),
    #[error("invalid collector response")]
    Decode(#[source] prost::DecodeError),
    #[error("invalid rejected span count")]
    InvalidCount(i64),
    #[error("trace export shutdown deadline reached")]
    DrainExpired,
    #[error("collector request timed out")]
    Timeout(#[source] HttpError),
    #[error("collector request failed")]
    Transport(#[source] HttpError),
}

impl std::fmt::Debug for CollectorFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl CollectorFailure {
    fn reason(&self) -> Reason {
        match self {
            Self::Rejected(status) => reason!("otlp.rejected", status = *status),
            Self::Partial(count) => reason!("otlp.partial", rejected = *count),
            Self::Decode(_) => reason!("otlp.invalid_reply"),
            Self::InvalidCount(count) => reason!("otlp.invalid_count", rejected = *count),
            Self::DrainExpired => reason!("otlp.shutdown_timeout"),
            Self::Timeout(_) => reason!("otlp.timeout"),
            Self::Transport(error) if error.is::<opentelemetry_http::ResponseBodyTooLarge>() => {
                reason!("otlp.reply_too_large")
            }
            Self::Transport(_) => reason!("otlp.transport"),
        }
    }
}

#[derive(Debug, Default)]
struct BatchFailures {
    cause: Option<CollectorFailure>,
    count: FailureCount,
}

// The SDK exports batches serially. Wake its one in-flight request when
// shutdown starts and apply the same absolute deadline to every later batch.
#[derive(Debug, Default)]
struct Drain {
    deadline: OnceLock<Instant>,
    started: tokio::sync::Notify,
    timed_out: AtomicBool,
}

impl Drain {
    fn begin(&self, timeout: Duration) {
        let budget = timeout
            .min(SHUTDOWN_TIMEOUT)
            .saturating_sub(SDK_JOIN_RESERVE);
        self.deadline.get_or_init(|| Instant::now() + budget);
        self.started.notify_one();
    }

    async fn expired(&self) {
        // notify_one retains a permit if begin races between the check and wait.
        let deadline = loop {
            if let Some(deadline) = self.deadline.get() {
                break *deadline;
            }
            self.started.notified().await;
        };
        if deadline > Instant::now() {
            tokio::time::sleep_until(deadline.into()).await;
        }
    }
}

#[derive(Debug, Default)]
struct Counts {
    drain: Drain,
    queued: AtomicUsize,
    dropped: AtomicU64,
    accepted: AtomicU64,
    failed: AtomicU64,
    timeouts: AtomicU64,
    rejections: AtomicU64,
    // Only the export worker uses this lock. One attempt per serialized SDK
    // batch, no overlapping requests or retries.
    batch: Mutex<BatchFailures>,
}

impl Counts {
    fn observe_failure(&self, cause: CollectorFailure) {
        self.batch.lock().unwrap_or_else(|e| e.into_inner()).cause = Some(cause);
    }

    fn finish_export(&self, size: u64, result: &OTelSdkResult) {
        let mut batch = self.batch.lock().unwrap_or_else(|e| e.into_inner());
        let cause = match batch.cause.take() {
            Some(CollectorFailure::Partial(n)) if n > size => {
                Some(CollectorFailure::InvalidCount(n as i64))
            }
            cause => cause,
        };
        let failed = match (&cause, result) {
            (Some(CollectorFailure::Partial(n)), Ok(())) => *n,
            (None, Ok(())) => 0,
            _ => size,
        };
        let sample = if failed > 0 {
            batch.count.record()
        } else {
            None
        };
        drop(batch);

        self.failed.fetch_add(failed, Relaxed);
        self.accepted.fetch_add(size - failed, Relaxed);
        if failed > 0 {
            crate::counter!("yams_trace_spans_exported_total","outcome"=>"failed")
                .increment(failed);
        }
        if size > failed {
            crate::counter!("yams_trace_spans_exported_total","outcome"=>"ok")
                .increment(size - failed);
        }
        if let Some(count) = sample {
            let (error, reason): (&(dyn std::error::Error + 'static), _) = match (&cause, result) {
                (Some(cause), _) => (cause, cause.reason()),
                (None, Err(error)) => (error, reason!("otlp.sdk")),
                (None, Ok(())) => return,
            };
            log_failure!(
                WARN,
                "otlp.export",
                error,
                reason,
                "Trace batch export lost spans",
                count = count,
                spans = size,
                failed = failed
            );
        }
    }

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
        self.counts.drain.begin(timeout);
        let result = self.inner.shutdown_with_timeout(timeout);
        // The provider wraps processor errors in InternalFailure.
        if matches!(result, Err(OTelSdkError::Timeout(_))) {
            self.counts.drain.timed_out.store(true, Relaxed);
        }
        result
    }
    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource)
    }
}

#[derive(Debug)]
struct MonitoredHttp {
    client: reqwest::Client,
    counts: Arc<Counts>,
}

#[async_trait::async_trait]
impl HttpClient for MonitoredHttp {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let mut response = match self.client.send_bytes(request).await {
            Ok(response) => response,
            Err(error) => {
                let timeout = error
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout)
                    || error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut);
                let outcome = if timeout {
                    self.counts.timeouts.fetch_add(1, Relaxed);
                    self.counts
                        .observe_failure(CollectorFailure::Timeout(error));
                    "timeout"
                } else {
                    self.counts
                        .observe_failure(CollectorFailure::Transport(error));
                    "transport_error"
                };
                crate::counter!("yams_trace_http_requests_total","outcome"=>outcome).increment(1);
                return Err("collector transport failed".into());
            }
        };
        // The collector may echo credentials in an error body or partial-success
        // message. Consume the body here, before the SDK formats its own errors.
        let body = std::mem::take(response.body_mut());
        let outcome = if !response.status().is_success() {
            self.counts.rejections.fetch_add(1, Relaxed);
            self.counts
                .observe_failure(CollectorFailure::Rejected(response.status().as_u16()));
            "rejected"
        } else {
            let rejected = ExportTraceServiceResponse::decode(body)
                .map_err(CollectorFailure::Decode)
                .and_then(|reply| {
                    let n = reply.partial_success.map_or(0, |p| p.rejected_spans);
                    u64::try_from(n).map_err(|_| CollectorFailure::InvalidCount(n))
                });
            match rejected {
                Ok(0) => "ok",
                Ok(n) => {
                    self.counts.observe_failure(CollectorFailure::Partial(n));
                    "partial"
                }
                Err(error) => {
                    self.counts.observe_failure(error);
                    crate::counter!("yams_trace_http_requests_total","outcome"=>"invalid_response")
                        .increment(1);
                    return Err("invalid collector reply".into());
                }
            }
        };
        crate::counter!("yams_trace_http_requests_total","outcome"=>outcome).increment(1);
        Ok(response)
    }
}

#[derive(Debug)]
struct MonitoredExporter {
    inner: SpanExporter,
    // The SDK polls this exporter on its own synchronous batch thread. A
    // current-thread runtime drives HTTP there without a detached I/O thread.
    runtime: tokio::runtime::Runtime,
    counts: Arc<Counts>,
}

impl Export for MonitoredExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let size = batch.len() as u64;
        self.counts.queued.fetch_sub(batch.len(), Relaxed);
        let result = self.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = self.counts.drain.expired() => {
                    self.counts.drain.timed_out.store(true, Relaxed);
                    self.counts.observe_failure(CollectorFailure::DrainExpired);
                    Err(OTelSdkError::Timeout(SHUTDOWN_TIMEOUT))
                }
                result = self.inner.export(batch) => result,
            }
        });
        self.counts.finish_export(size, &result);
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

/// The host scope owns the worker even if startup or shutdown is cancelled.
/// No global provider is installed. The host attaches the layer to its subscriber.
#[must_use = "await shutdown to observe the final export result"]
pub struct OtlpRuntime<'scope>(Option<ExportControl<'scope>>);

struct ExportControl<'scope> {
    provider: SdkTracerProvider,
    counts: Arc<Counts>,
    stop: tokio::sync::oneshot::Sender<()>,
    done: tokio::sync::oneshot::Receiver<ObservabilityResult<()>>,
    _worker: std::thread::ScopedJoinHandle<'scope, ()>,
}

impl<'scope> OtlpRuntime<'scope> {
    pub async fn start(
        scope: &'scope std::thread::Scope<'scope, '_>,
        config: OtlpConfig,
    ) -> ObservabilityResult<Self> {
        Self::start_with_limits(scope, config, 2048, 128, Duration::from_secs(3)).await
    }

    async fn start_with_limits(
        scope: &'scope std::thread::Scope<'scope, '_>,
        config: OtlpConfig,
        capacity: usize,
        batch_size: usize,
        timeout: Duration,
    ) -> ObservabilityResult<Self> {
        if !config.enabled {
            return Ok(Self(None));
        }
        let (ready_tx, ready) = tokio::sync::oneshot::channel();
        let (stop, stopping) = tokio::sync::oneshot::channel();
        let (complete, done) = tokio::sync::oneshot::channel();
        let worker = std::thread::Builder::new()
            .name("yams-otlp".into())
            .spawn_scoped(scope, move || {
                let (provider, counts) = match build_provider(config, capacity, batch_size, timeout)
                {
                    Ok(parts) => parts,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                // Retain the last live provider here. Losing either the startup
                // receiver or the stop sender requests the same bounded drain.
                if ready_tx
                    .send(Ok((provider.clone(), counts.clone())))
                    .is_ok()
                {
                    let _ = stopping.blocking_recv();
                }
                let result = shutdown_provider(provider, &counts);
                if result.is_err() {
                    record_shutdown_failure();
                }
                if let Err(Err(error)) = complete.send(result) {
                    log_failure!(
                        WARN,
                        "otlp.drop",
                        &error,
                        error.diagnostic_or("otlp.shutdown"),
                        "OTLP shutdown failed after owner drop"
                    );
                }
            })
            .ctx(ObservabilityError::OtlpStartupWorker, |_| {
                frame!("otlp.start_worker").with_reason(reason!("otlp.start_worker"))
            })?;
        let (provider, counts) = ready
            .await
            .ctx(ObservabilityError::OtlpStartupWorker, |_| {
                frame!("otlp.start_worker").with_reason(reason!("task.cancelled"))
            })??;
        Ok(Self(Some(ExportControl {
            provider,
            counts,
            stop,
            done,
            _worker: worker,
        })))
    }

    pub fn stats(&self) -> Option<TraceExportStats> {
        self.0.as_ref().map(|control| control.counts.snapshot())
    }

    /// Only explicitly approved spans can reach the collector. Diagnostic events,
    /// including raw media captures and endpoint attributes, are never exported.
    pub fn layer(&self) -> Option<impl Layer<Registry> + Send + Sync + 'static + use<>> {
        self.0.as_ref().map(|control| {
            tracing_opentelemetry::layer()
                .with_tracer(control.provider.tracer("yams"))
                .with_location(false)
                .with_filter(filter_fn(|m| m.is_span() && m.target() == "yams.span"))
        })
    }

    /// A dropped sender requests the same drain. The host scope joins the
    /// worker after the async entry point returns, outside any Tokio executor.
    pub async fn shutdown(self) -> ObservabilityResult<()> {
        let Some(control) = self.0 else {
            return Ok(());
        };
        let _ = control.stop.send(());
        control
            .done
            .await
            .ctx(ObservabilityError::OtlpShutdownWorker, |_| {
                frame!("otlp.shutdown_worker").with_reason(reason!("task.cancelled"))
            })
            .inspect_err(|_| record_shutdown_failure())?
    }
}

fn build_provider(
    config: OtlpConfig,
    capacity: usize,
    batch_size: usize,
    timeout: Duration,
) -> ObservabilityResult<(SdkTracerProvider, Arc<Counts>)> {
    let counts = Arc::<Counts>::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ctx(ObservabilityError::OtlpClient, |e| {
            frame!("otlp.http_runtime").with_reason(e.diagnostic())
        })?;
    let client = reqwest::Client::builder()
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
        runtime,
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
    Ok((provider, counts))
}

fn record_shutdown_failure() {
    crate::counter!("yams_trace_shutdown_failures_total").increment(1);
}

fn shutdown_provider(provider: SdkTracerProvider, counts: &Counts) -> ObservabilityResult<()> {
    let result = provider.shutdown_with_timeout(SHUTDOWN_TIMEOUT);
    let result = if counts.drain.timed_out.load(Relaxed)
        && !matches!(result, Err(OTelSdkError::AlreadyShutdown))
    {
        Err(OTelSdkError::Timeout(SHUTDOWN_TIMEOUT))
    } else {
        result
    };
    result.ctx(ObservabilityError::OtlpShutdown, |error| {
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
    })
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
