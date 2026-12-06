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
    use std::{
        collections::BTreeMap,
        sync::{Arc, OnceLock},
        time::Instant,
    };

    #[cfg(feature = "prometheus")]
    use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};

    use crate::{
        cpu::{
            CpuOverheadSnapshot, CpuProfileReport, CpuSampler, ObservabilityCapabilities,
            capture_cpu_profile,
        },
        errors::{ObservabilityError, ObservabilityResult},
        event_layer::{EventQuery, EventReceiver, EventRecord, EventRingLayer, EventStore},
        introspect::{IntrospectRegistry, Introspectable, NodeGuard, NodeReport},
    };

    use super::{ObservabilityConfig, OverviewReport};

    #[cfg(feature = "prometheus")]
    static GLOBAL_PROMETHEUS: OnceLock<Result<PrometheusHandle, String>> = OnceLock::new();

    #[derive(Debug)]
    struct HubInner {
        started_at: Instant,
        registry: Arc<IntrospectRegistry>,
        events: Arc<EventStore>,
        cpu_sampler: CpuSampler,
    }

    #[derive(Debug, Clone, Default)]
    pub struct ObservabilityHub {
        inner: Option<Arc<HubInner>>,
    }

    impl ObservabilityHub {
        pub fn new(config: ObservabilityConfig) -> (Self, EventRingLayer) {
            let events = Arc::new(EventStore::new(config.events));
            let registry = Arc::new(IntrospectRegistry::new(
                config.closed_archive_capacity,
                Arc::clone(&events),
            ));
            let layer = EventRingLayer::new(Arc::clone(&events));
            let hub = Self {
                inner: Some(Arc::new(HubInner {
                    started_at: Instant::now(),
                    registry,
                    events,
                    cpu_sampler: CpuSampler::new(),
                })),
            };
            (hub, layer)
        }

        pub fn with_defaults() -> (Self, EventRingLayer) {
            Self::new(ObservabilityConfig::default())
        }

        /// Lightweight inert hub (useful in isolated unit tests or disabled configs).
        pub const fn noop() -> Self {
            Self { inner: None }
        }

        pub fn is_active(&self) -> bool {
            self.inner.is_some()
        }

        /// Install the process-wide Prometheus recorder (idempotent across calls/tests).
        pub fn install_prometheus_recorder(&self) -> ObservabilityResult<()> {
            #[cfg(feature = "prometheus")]
            {
                let res = GLOBAL_PROMETHEUS.get_or_init(|| {
                    PrometheusBuilder::new()
                        .install_recorder()
                        .map_err(|e| e.to_string())
                });
                match res {
                    Ok(_) => Ok(()),
                    Err(msg) => Err(ObservabilityError::RecorderInstall(msg.clone())),
                }
            }
            #[cfg(not(feature = "prometheus"))]
            {
                let _ = ObservabilityError::RecorderInstall;
                Ok(())
            }
        }

        /// Render OpenMetrics / Prometheus exposition text if the `prometheus` feature is enabled.
        pub fn render_prometheus(&self) -> Option<String> {
            #[cfg(feature = "prometheus")]
            {
                if let Some(Ok(handle)) = GLOBAL_PROMETHEUS.get() {
                    return Some(handle.render());
                }
                if self.install_prometheus_recorder().is_ok()
                    && let Some(Ok(handle)) = GLOBAL_PROMETHEUS.get()
                {
                    return Some(handle.render());
                }
                None
            }
            #[cfg(not(feature = "prometheus"))]
            {
                None
            }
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
            let (warns, errors) = inner.events.recent_severity_counts();
            OverviewReport {
                uptime_ms: inner.started_at.elapsed().as_millis() as u64,
                active_nodes_by_kind: inner.registry.active_counts_by_kind(),
                closed_archived_nodes: inner.registry.closed_count(),
                total_events_emitted: inner.events.total_emitted(),
                recent_warn_events: warns,
                recent_error_events: errors,
                cpu: inner.cpu_sampler.sample(),
            }
        }

        pub const fn capabilities(&self) -> ObservabilityCapabilities {
            ObservabilityCapabilities::current()
        }

        pub fn sample_cpu(&self) -> Option<CpuOverheadSnapshot> {
            self.inner
                .as_ref()
                .and_then(|inner| inner.cpu_sampler.sample())
        }

        pub async fn capture_cpu_profile(
            &self,
            duration_secs: u64,
            frequency_hz: u32,
        ) -> ObservabilityResult<CpuProfileReport> {
            let sampler = self.inner.as_ref().map(|i| &i.cpu_sampler);
            capture_cpu_profile(sampler, duration_secs, frequency_hz).await
        }

        pub fn list_nodes(
            &self,
            kind_filter: Option<&str>,
            include_closed: bool,
        ) -> Vec<NodeReport> {
            let Some(ref inner) = self.inner else {
                return Vec::new();
            };
            inner.registry.list_nodes(kind_filter, include_closed)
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

        pub fn query_events(&self, query: &EventQuery) -> Vec<EventRecord> {
            let Some(ref inner) = self.inner else {
                return Vec::new();
            };
            inner.events.query(query)
        }

        pub fn subscribe_events(&self) -> Option<EventReceiver> {
            self.inner.as_ref().map(|inner| inner.events.subscribe())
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
        event_layer::{EventQuery, EventReceiver, EventRecord, EventRingLayer},
        introspect::{Introspectable, NodeGuard, NodeReport},
    };

    use super::{ObservabilityConfig, OverviewReport};

    #[derive(Debug, Clone, Copy, Default)]
    pub struct ObservabilityHub;

    impl ObservabilityHub {
        pub fn new(_config: ObservabilityConfig) -> (Self, EventRingLayer) {
            (Self, EventRingLayer)
        }

        pub fn with_defaults() -> (Self, EventRingLayer) {
            (Self, EventRingLayer)
        }

        pub const fn noop() -> Self {
            Self
        }

        pub const fn is_active(&self) -> bool {
            false
        }

        pub fn install_prometheus_recorder(&self) -> ObservabilityResult<()> {
            let _ = ObservabilityError::RecorderInstall;
            Ok(())
        }

        pub fn render_prometheus(&self) -> Option<String> {
            None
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
            ObservabilityCapabilities::current()
        }

        pub const fn sample_cpu(&self) -> Option<CpuOverheadSnapshot> {
            None
        }

        pub async fn capture_cpu_profile(
            &self,
            _duration_secs: u64,
            _frequency_hz: u32,
        ) -> ObservabilityResult<CpuProfileReport> {
            Err(ObservabilityError::ProfilingDisabled)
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

        pub fn query_events(&self, _query: &EventQuery) -> Vec<EventRecord> {
            Vec::new()
        }

        pub fn subscribe_events(&self) -> Option<EventReceiver> {
            None
        }
    }
}

pub use imp::ObservabilityHub;

/// Generate a JSON Schema document for any Snapshot type when `json-schema` feature is enabled.
#[cfg(feature = "json-schema")]
pub fn snapshot_json_schema<T: schemars::JsonSchema>() -> serde_json::Value {
    let schema = schemars::schema_for!(T);
    serde_json::to_value(schema).unwrap_or(serde_json::Value::Null)
}
