//! Central [`ObservabilityHub`] coordinating runtime introspection, event timeline,
//! and optional Prometheus `/metrics` exposition.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{cpu::CpuOverheadSnapshot, event_layer::EventStoreConfig};

#[derive(Debug, Clone)]
pub struct ObservabilityConfig {
    pub closed_archive_capacity: usize,
    pub events: EventStoreConfig,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            closed_archive_capacity: 128,
            events: EventStoreConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct OverviewReport {
    pub uptime_ms: u64,
    pub active_nodes_by_kind: BTreeMap<String, usize>,
    pub closed_archived_nodes: usize,
    pub total_events_emitted: u64,
    pub event_stats: crate::EventStats,
    pub recent_warn_events: usize,
    pub recent_error_events: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<CpuOverheadSnapshot>,
}

// ============================================================================
// Enabled implementation
// ============================================================================
#[cfg(feature = "enabled")]
mod imp {
    use std::{collections::BTreeMap, sync::Arc, time::Instant};

    #[cfg(feature = "prometheus")]
    use std::sync::OnceLock;

    #[cfg(feature = "prometheus")]
    use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};

    use crate::{
        cpu::{
            CpuOverheadSnapshot, CpuProfileReport, CpuSampler, ObservabilityCapabilities,
            capture_cpu_profile,
        },
        errors::{ObservabilityError, ObservabilityResult},
        event_layer::{EventPage, EventQuery, EventReceiver, EventSink, EventStore},
        introspect::{IntrospectRegistry, Introspectable, NodeGuard, NodeReport},
    };

    use super::{ObservabilityConfig, OverviewReport};

    #[cfg(feature = "prometheus")]
    type RecorderState = Result<PrometheusHandle, Arc<ObservabilityError>>;

    #[cfg(feature = "prometheus")]
    static GLOBAL_PROMETHEUS: OnceLock<RecorderState> = OnceLock::new();

    #[cfg(feature = "prometheus")]
    fn install_recorder() -> RecorderState {
        use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure, reason};

        PrometheusBuilder::new()
            .install_recorder()
            .ctx(ObservabilityError::RecorderInstall, |error| {
                let cause = match error {
                    metrics_exporter_prometheus::BuildError::FailedToSetGlobalRecorder(_) => {
                        reason!("metrics.recorder_conflict")
                    }
                    _ => reason!("metrics.install"),
                };
                frame!("metrics.install").with_reason(cause)
            })
            .map_err(|error| {
                // Invoked once per process. Scrapes and later hosts share this
                // error without repeated logs or recorder installation attempts.
                log_failure!(
                    WARN,
                    "metrics.install",
                    &error,
                    error.diagnostic_or("metrics.install"),
                    "Process metrics unavailable"
                );
                Arc::new(error)
            })
    }

    #[derive(Debug)]
    struct HubInner {
        started_at: Instant,
        registry: Arc<IntrospectRegistry>,
        events: Arc<EventStore>,
        cpu_sampler: CpuSampler,
        #[cfg(feature = "prometheus")]
        recorder: OnceLock<RecorderState>,
    }

    #[derive(Debug, Clone, Default)]
    pub struct ObservabilityHub {
        inner: Option<Arc<HubInner>>,
    }

    impl ObservabilityHub {
        pub fn new(config: ObservabilityConfig) -> Self {
            let events = Arc::new(EventStore::new(config.events));
            let registry = Arc::new(IntrospectRegistry::new(
                config.closed_archive_capacity,
                Arc::clone(&events),
            ));
            Self {
                inner: Some(Arc::new(HubInner {
                    started_at: Instant::now(),
                    registry,
                    events,
                    cpu_sampler: CpuSampler::new(),
                    #[cfg(feature = "prometheus")]
                    recorder: OnceLock::new(),
                })),
            }
        }

        pub fn with_defaults() -> Self {
            Self::new(ObservabilityConfig::default())
        }

        /// Lightweight inert hub (useful in isolated unit tests or disabled configs).
        pub const fn noop() -> Self {
            Self { inner: None }
        }

        pub fn is_active(&self) -> bool {
            self.inner.is_some()
        }

        /// A disabled hub has no exporter. Only a started runtime can expose
        /// the process recorder, including a shared installation failure.
        pub fn render_prometheus(&self) -> Result<Option<String>, Arc<ObservabilityError>> {
            #[cfg(feature = "prometheus")]
            if let Some(inner) = &self.inner {
                let recorder = inner
                    .recorder
                    .get()
                    .ok_or_else(|| Arc::new(ObservabilityError::RecorderNotStarted))?;
                return recorder
                    .as_ref()
                    .map(|handle| Some(handle.render()))
                    .map_err(Arc::clone);
            }
            Ok(None)
        }

        pub fn register<N: Introspectable>(
            &self,
            key: impl Into<String>,
            labels: BTreeMap<String, String>,
            node: N,
        ) -> NodeGuard<N> {
            let key = key.into();
            if let Some(ref inner) = self.inner {
                inner.registry.register(key, labels, node)
            } else {
                NodeGuard::noop(key, node)
            }
        }

        pub fn register_simple<N: Introspectable>(
            &self,
            key: impl Into<String>,
            node: N,
        ) -> NodeGuard<N> {
            self.register(key, BTreeMap::new(), node)
        }

        pub fn overview(&self) -> OverviewReport {
            let Some(ref inner) = self.inner else {
                return OverviewReport::default();
            };
            let (total_events_emitted, warns, errors, event_stats) = inner.events.summary();
            OverviewReport {
                uptime_ms: inner.started_at.elapsed().as_millis() as u64,
                active_nodes_by_kind: inner.registry.active_counts_by_kind(),
                closed_archived_nodes: inner.registry.closed_count(),
                total_events_emitted,
                event_stats,
                recent_warn_events: warns,
                recent_error_events: errors,
                cpu: inner.cpu_sampler.sample(),
            }
        }

        pub const fn capabilities(&self) -> ObservabilityCapabilities {
            ObservabilityCapabilities::for_instance(self.inner.is_some())
        }

        /// Disabled samplers return no data. A failed reading remains
        /// distinguishable until the sampler's next refresh.
        pub fn sample_cpu(&self) -> Result<Option<CpuOverheadSnapshot>, Arc<ObservabilityError>> {
            self.inner
                .as_ref()
                .map_or(Ok(None), |inner| inner.cpu_sampler.try_sample())
        }

        pub async fn capture_cpu_profile(
            &self,
            duration_secs: u64,
            frequency_hz: u32,
        ) -> ObservabilityResult<CpuProfileReport> {
            let inner = self
                .inner
                .as_ref()
                .ok_or(ObservabilityError::ProfilingUnavailable(
                    crate::cpu::CpuProfilingUnavailable::Inactive,
                ))?;
            capture_cpu_profile(Some(&inner.cpu_sampler), duration_secs, frequency_hz).await
        }

        pub fn list_nodes(
            &self,
            kind_filter: Option<&str>,
            include_closed: bool,
        ) -> Vec<NodeReport> {
            let Some(ref inner) = self.inner else {
                return Vec::new();
            };
            inner
                .registry
                .list_page(kind_filter, include_closed, 0, 200, None)
        }

        pub fn get_node(
            &self,
            kind_filter: Option<&str>,
            key: &str,
            include_closed: bool,
        ) -> Option<NodeReport> {
            let inner = self.inner.as_ref()?;
            inner.registry.get_node(kind_filter, key, include_closed)
        }

        pub fn get_instance(&self, id: &str) -> Option<NodeReport> {
            self.inner.as_ref()?.registry.get_instance(id)
        }
        pub fn list_page(
            &self,
            kind: Option<&str>,
            include_closed: bool,
            offset: usize,
            limit: usize,
            exclude: Option<&str>,
        ) -> Vec<NodeReport> {
            self.inner.as_ref().map_or_else(Vec::new, |i| {
                i.registry
                    .list_page(kind, include_closed, offset, limit, exclude)
            })
        }
        pub fn events(&self) -> EventSink {
            self.inner
                .as_ref()
                .map(|i| i.events.sink(None))
                .unwrap_or_default()
        }
        pub fn read_events(&self, q: &EventQuery) -> EventPage {
            self.inner
                .as_ref()
                .map(|i| i.events.read(q))
                .unwrap_or_default()
        }
        pub fn subscribe_events(&self, query: EventQuery) -> Option<EventReceiver> {
            self.inner.as_ref().map(|i| i.events.subscribe(query))
        }
    }

    /// Application-owned timers. The process recorder is installed at startup only.
    #[must_use]
    pub struct TelemetryRuntime(Option<tokio::task::JoinHandle<()>>);
    impl TelemetryRuntime {
        pub fn start(hub: &ObservabilityHub) -> Self {
            let Some(inner) = hub.inner.clone() else {
                return Self(None);
            };
            #[cfg(feature = "prometheus")]
            inner
                .recorder
                .get_or_init(|| GLOBAL_PROMETHEUS.get_or_init(install_recorder).clone());
            Self(Some(tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    inner.events.tick();
                    inner.cpu_sampler.sample();
                }
            })))
        }
    }
    impl Drop for TelemetryRuntime {
        fn drop(&mut self) {
            if let Some(task) = self.0.take() {
                task.abort()
            }
        }
    }
}

// ============================================================================
// Disabled ZST implementation
// ============================================================================
#[cfg(not(feature = "enabled"))]
mod imp {
    use std::collections::BTreeMap;

    use crate::{
        cpu::{CpuOverheadSnapshot, CpuProfileReport, ObservabilityCapabilities},
        errors::{ObservabilityError, ObservabilityResult},
        event_layer::{EventPage, EventQuery, EventReceiver, EventSink},
        introspect::{Introspectable, NodeGuard, NodeReport},
    };

    use super::{ObservabilityConfig, OverviewReport};

    #[derive(Debug, Clone, Copy, Default)]
    pub struct ObservabilityHub;

    impl ObservabilityHub {
        pub fn new(_config: ObservabilityConfig) -> Self {
            Self
        }

        pub fn with_defaults() -> Self {
            Self
        }

        pub const fn noop() -> Self {
            Self
        }

        pub const fn is_active(&self) -> bool {
            false
        }

        pub fn render_prometheus(
            &self,
        ) -> Result<Option<String>, std::sync::Arc<ObservabilityError>> {
            Ok(None)
        }

        pub fn register<N: Introspectable>(
            &self,
            key: impl Into<String>,
            _labels: BTreeMap<String, String>,
            node: N,
        ) -> NodeGuard<N> {
            NodeGuard::noop(key.into(), node)
        }

        pub fn register_simple<N: Introspectable>(
            &self,
            key: impl Into<String>,
            node: N,
        ) -> NodeGuard<N> {
            NodeGuard::noop(key.into(), node)
        }

        pub fn overview(&self) -> OverviewReport {
            OverviewReport::default()
        }

        pub const fn capabilities(&self) -> ObservabilityCapabilities {
            ObservabilityCapabilities::for_instance(false)
        }

        pub const fn sample_cpu(
            &self,
        ) -> Result<Option<CpuOverheadSnapshot>, std::sync::Arc<ObservabilityError>> {
            Ok(None)
        }

        pub async fn capture_cpu_profile(
            &self,
            _duration_secs: u64,
            _frequency_hz: u32,
        ) -> ObservabilityResult<CpuProfileReport> {
            Err(ObservabilityError::ProfilingUnavailable(
                crate::cpu::CpuProfilingUnavailable::Inactive,
            ))
        }

        pub fn list_nodes(
            &self,
            _kind_filter: Option<&str>,
            _include_closed: bool,
        ) -> Vec<NodeReport> {
            Vec::new()
        }

        pub fn get_node(
            &self,
            _kind_filter: Option<&str>,
            _key: &str,
            _include_closed: bool,
        ) -> Option<NodeReport> {
            None
        }

        pub fn get_instance(&self, _: &str) -> Option<NodeReport> {
            None
        }
        pub fn list_page(
            &self,
            _: Option<&str>,
            _: bool,
            _: usize,
            _: usize,
            _: Option<&str>,
        ) -> Vec<NodeReport> {
            Vec::new()
        }
        pub fn events(&self) -> EventSink {
            EventSink
        }
        pub fn read_events(&self, _: &EventQuery) -> EventPage {
            EventPage::default()
        }
        pub fn subscribe_events(&self, _: EventQuery) -> Option<EventReceiver> {
            None
        }
    }
    #[must_use]
    pub struct TelemetryRuntime;
    impl TelemetryRuntime {
        pub fn start(_: &ObservabilityHub) -> Self {
            Self
        }
    }
}
pub use imp::{ObservabilityHub, TelemetryRuntime};

/// Generate a JSON Schema document for any Snapshot type when `json-schema` feature is enabled.
#[cfg(feature = "json-schema")]
pub fn snapshot_json_schema<T: schemars::JsonSchema>() -> serde_json::Value {
    let schema = schemars::schema_for!(T);
    serde_json::to_value(schema).unwrap_or(serde_json::Value::Null)
}
