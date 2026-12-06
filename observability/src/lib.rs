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
pub mod otlp;
pub mod window;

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
pub use otlp::{OtlpConfig, OtlpTraceLayer, normalize_otlp_traces_endpoint};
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

// ============================================================================
// Facet 1: Low-cardinality TSDB metrics (Prometheus / OTLP)
// ============================================================================

#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! counter {
    ($($tt:tt)*) => {
        $crate::__private::metrics::counter!($($tt)*)
    };
}

#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! counter {
    ($name:expr $(, $k:expr => $v:expr)* $(,)?) => {{
        if false {
            let _ = &$name;
            $( let _ = (&$k, &$v); )*
        }
        $crate::__private::NoopCounter
    }};
}

#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! gauge {
    ($($tt:tt)*) => {
        $crate::__private::metrics::gauge!($($tt)*)
    };
}

#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! gauge {
    ($name:expr $(, $k:expr => $v:expr)* $(,)?) => {{
        if false {
            let _ = &$name;
            $( let _ = (&$k, &$v); )*
        }
        $crate::__private::NoopGauge
    }};
}

#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! histogram {
    ($($tt:tt)*) => {
        $crate::__private::metrics::histogram!($($tt)*)
    };
}

#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! histogram {
    ($name:expr $(, $k:expr => $v:expr)* $(,)?) => {{
        if false {
            let _ = &$name;
            $( let _ = (&$k, &$v); )*
        }
        $crate::__private::NoopHistogram
    }};
}

// ============================================================================
// Facet 2: Structured signaling & protocol events (`target = "yams.event"`)
// ============================================================================

#[cfg(feature = "enabled")]
#[macro_export]
macro_rules! obs_event {
    (info, $($fields:tt)+) => {
        $crate::__private::tracing::event!(
            target: $crate::EVENT_TARGET,
            $crate::__private::tracing::Level::INFO,
            $($fields)+
        )
    };
    (warn, $($fields:tt)+) => {
        $crate::__private::tracing::event!(
            target: $crate::EVENT_TARGET,
            $crate::__private::tracing::Level::WARN,
            $($fields)+
        )
    };
    (error, $($fields:tt)+) => {
        $crate::__private::tracing::event!(
            target: $crate::EVENT_TARGET,
            $crate::__private::tracing::Level::ERROR,
            $($fields)+
        )
    };
}

#[cfg(not(feature = "enabled"))]
#[macro_export]
macro_rules! obs_event {
    (info, $($fields:tt)+) => {
        if false {
            $crate::__private::tracing::event!(
                target: $crate::EVENT_TARGET,
                $crate::__private::tracing::Level::INFO,
                $($fields)+
            );
        }
    };
    (warn, $($fields:tt)+) => {
        if false {
            $crate::__private::tracing::event!(
                target: $crate::EVENT_TARGET,
                $crate::__private::tracing::Level::WARN,
                $($fields)+
            );
        }
    };
    (error, $($fields:tt)+) => {
        if false {
            $crate::__private::tracing::event!(
                target: $crate::EVENT_TARGET,
                $crate::__private::tracing::Level::ERROR,
                $($fields)+
            );
        }
    };
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde::Serialize;

    use crate::{
        Counter, Introspectable, LatencyWindow, ObservabilityHub, RateWindow, StallTracker,
        StateCell, ThrottledCell,
    };
    #[cfg(feature = "enabled")]
    use crate::{EventLevel, EventQuery, NodeLifecycle, ObservabilityConfig};

    #[derive(Debug, Default)]
    struct DummySessionNode {
        rx_bytes: RateWindow,
        stall: StallTracker,
        latency: LatencyWindow,
        stage: StateCell<String>,
        sampled_seq: ThrottledCell<u64>,
        errors: Counter,
    }

    #[derive(Debug, Serialize)]
    #[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
    struct DummySnapshot {
        kbps: f64,
        freeze_ms: u64,
        p95_ms: f64,
        stage: Option<String>,
        sampled_seq: Option<u64>,
        errors: u64,
    }

    impl Introspectable for DummySessionNode {
        const KIND: &'static str = "dummy_session";
        type Snapshot = DummySnapshot;

        fn inspect(&self, now: Instant) -> Self::Snapshot {
            DummySnapshot {
                kbps: self.rx_bytes.snapshot(now).kbps(),
                freeze_ms: self.stall.snapshot(now).current_freeze_ms,
                p95_ms: self.latency.snapshot().p95_ms,
                stage: self.stage.get_cloned(),
                sampled_seq: self.sampled_seq.get_cloned(),
                errors: self.errors.get(),
            }
        }
    }

    #[test]
    fn test_facets_compile_without_cfg() {
        let proto = "webrtc";
        crate::counter!("yams.test.packets", "protocol" => proto).increment(1);
        crate::gauge!("yams.test.sessions", "protocol" => proto).increment(1.0);
        crate::histogram!("yams.test.handshake_ms", "protocol" => proto).record(12.5);

        let session_id = "sess-1";
        crate::obs_event!(
            info,
            node = %session_id,
            domain = "webrtc",
            kind = "dtls.connected",
            handshake_ms = 14_u64,
        );
    }

    #[cfg(not(feature = "enabled"))]
    #[test]
    fn test_disabled_zero_sized_erasure() {
        use std::mem::size_of;

        assert_eq!(size_of::<Counter>(), 0);
        assert_eq!(size_of::<RateWindow>(), 0);
        assert_eq!(size_of::<StallTracker>(), 0);
        assert_eq!(size_of::<LatencyWindow>(), 0);
        assert_eq!(size_of::<StateCell<String>>(), 0);
        assert_eq!(size_of::<ThrottledCell<Vec<u8>>>(), 0);
        assert_eq!(size_of::<DummySessionNode>(), 0);
        assert_eq!(size_of::<ObservabilityHub>(), 0);

        let (hub, _layer) = ObservabilityHub::with_defaults();
        let guard = hub.register_simple("sess-zst", DummySessionNode::default());
        guard.rx_bytes.add(1500);
        guard.stall.beat(200);
        guard.latency.record(Duration::from_millis(5));
        guard.stage.set("connected".to_owned());
        let mut closure_runs = 0;
        guard.sampled_seq.sample(Duration::from_millis(250), || {
            closure_runs += 1;
            42
        });
        assert_eq!(
            closure_runs, 0,
            "disabled ThrottledCell must never invoke closure"
        );
        assert!(hub.list_nodes(None, true).is_empty());
        assert!(hub.render_prometheus().is_none());
        guard.close_with("done");
    }

    #[cfg(feature = "enabled")]
    #[test]
    fn test_rate_window_accuracy_and_idle_decay() {
        let base = crate::clock::process_epoch();
        let win = RateWindow::new();

        // Push 1000 bytes/sec for 4 seconds (4 * 1000 = 4000 bytes)
        for sec in 0..4 {
            win.add_at(1000, base + Duration::from_millis(sec * 1000 + 100));
        }

        let snap = win.snapshot(base + Duration::from_millis(4100));
        assert_eq!(snap.total, 4000);
        assert!(
            (snap.per_sec - 1000.0).abs() < 50.0,
            "expected ~1000 B/s, got {}",
            snap.per_sec
        );

        // Advance 10s without new traffic -> rate must decay automatically to 0.0!
        let idle_snap = win.snapshot(base + Duration::from_secs(15));
        assert_eq!(idle_snap.total, 4000);
        assert_eq!(idle_snap.per_sec, 0.0);
    }

    #[cfg(feature = "enabled")]
    #[test]
    fn test_stall_tracker_completed_and_ongoing_freeze() {
        let base = crate::clock::process_epoch();
        let tracker = StallTracker::new();

        tracker.beat_at(base + Duration::from_millis(100), 200);
        tracker.beat_at(base + Duration::from_millis(133), 200); // 33ms normal
        tracker.beat_at(base + Duration::from_millis(1133), 200); // 1000ms stall!

        let s1 = tracker.snapshot(base + Duration::from_millis(1200));
        assert_eq!(s1.stall_count, 1);
        assert_eq!(s1.total_stall_ms, 1000);
        assert_eq!(s1.current_freeze_ms, 0);

        // Stream freezes completely with NO new beats for 2500ms:
        let s2 = tracker.snapshot(base + Duration::from_millis(3633));
        assert_eq!(s2.current_freeze_ms, 2500);
        assert_eq!(s2.stall_count, 2);
        assert_eq!(s2.max_stall_ms, 2500);
        assert!(s2.stall_ratio_60s > 0.8);
    }

    #[cfg(feature = "enabled")]
    #[test]
    fn test_throttled_cell_gates_closure_execution() {
        let base = crate::clock::process_epoch();
        let cell = ThrottledCell::new();
        let mut invocations = 0u64;

        for step_ms in (0..1000).step_by(10) {
            cell.sample_at(
                base + Duration::from_millis(step_ms),
                Duration::from_millis(250),
                || {
                    invocations += 1;
                    step_ms
                },
            );
        }

        // 0ms, 250ms, 500ms, 750ms -> exactly 4 executions out of 100 hot-path calls!
        assert_eq!(invocations, 4);
        assert_eq!(cell.get_cloned(), Some(750));
    }

    #[cfg(feature = "enabled")]
    #[test]
    fn test_latency_window_stats() {
        let lat = LatencyWindow::new();
        for ms in 1..=20 {
            lat.record(Duration::from_millis(ms));
        }
        let s = lat.snapshot();
        assert_eq!(s.count, 20);
        assert!((s.min_ms - 1.0).abs() < 0.1);
        assert!((s.max_ms - 20.0).abs() < 0.1);
        assert!((s.p95_ms - 19.0).abs() <= 1.1);
    }

    #[cfg(feature = "enabled")]
    #[test]
    fn test_node_guard_lifecycle_and_event_coalescing() {
        use tracing_subscriber::layer::SubscriberExt;

        let mut cfg = ObservabilityConfig::default();
        cfg.events.max_events_per_node_per_sec = 5;
        let (hub, layer) = ObservabilityHub::new(cfg);

        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            let guard = hub.register_simple("sess-42", DummySessionNode::default());
            guard.stage.set("dtls_connected".to_owned());
            guard.errors.inc();

            crate::obs_event!(
                info,
                node = "sess-42",
                domain = "webrtc",
                kind = "dtls.connected",
                cipher = "AES_128_GCM",
            );

            // Emit 10 identical warnings in a burst -> must coalesce into 1 record with occurrences=10!
            for _ in 0..10 {
                crate::obs_event!(
                    warn,
                    node = "sess-42",
                    domain = "webrtc",
                    kind = "srtp.auth_failed",
                    ssrc = 12345_u64,
                );
            }

            // Emit 20 distinct info kinds -> must be capped at 5 events/sec by token bucket!
            for idx in 0..20 {
                crate::obs_event!(
                    info,
                    node = "sess-42",
                    domain = "webrtc",
                    kind = %format!("custom.{idx}"),
                );
            }

            let active = hub
                .get_node(Some("dummy_session"), "sess-42", false)
                .expect("active node present");
            assert_eq!(active.lifecycle, NodeLifecycle::Active);
            assert_eq!(active.snapshot["stage"], "dtls_connected");
            // 1 initial info + 1 coalesced warn + 3 remaining tokens in bucket = 5 records
            assert_eq!(active.recent_events.len(), 5);
            assert_eq!(active.recent_events[1].kind, "srtp.auth_failed");
            assert_eq!(active.recent_events[1].occurrences, 10);

            guard.close_with("client_delete");
        });

        // After close_with, active lookup must be None while include_closed returns archived report!
        assert!(
            hub.get_node(Some("dummy_session"), "sess-42", false)
                .is_none()
        );
        let archived = hub
            .get_node(None, "sess-42", true)
            .expect("archived node present");
        assert_eq!(
            archived.lifecycle,
            NodeLifecycle::Closed {
                closed_unix_ms: match archived.lifecycle {
                    NodeLifecycle::Closed { closed_unix_ms, .. } => closed_unix_ms,
                    NodeLifecycle::Active => 0,
                },
                reason: "client_delete".to_owned(),
            }
        );
        assert_eq!(archived.recent_events.len(), 5);

        let warns = hub.query_events(&EventQuery {
            min_level: Some(EventLevel::Warn),
            ..Default::default()
        });
        assert_eq!(warns.len(), 1);
        assert_eq!(warns[0].occurrences, 10);
    }

    #[cfg(feature = "prometheus")]
    #[test]
    fn test_prometheus_exposition() {
        let (hub, _layer) = ObservabilityHub::with_defaults();
        hub.install_prometheus_recorder()
            .expect("recorder installs cleanly");
        crate::counter!("yams_test_prom_counter", "suite" => "unit").increment(3);
        let rendered = hub.render_prometheus().expect("renders prometheus text");
        assert!(rendered.contains("yams_test_prom_counter"));
    }

    #[cfg(feature = "json-schema")]
    #[test]
    fn test_snapshot_json_schema_generation() {
        let schema = crate::snapshot_json_schema::<DummySnapshot>();
        assert!(schema.is_object());
    }
}
