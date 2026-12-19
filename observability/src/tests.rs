use std::time::{Duration, Instant};

use serde::Serialize;

use crate::{
    Counter, Introspectable, LatencyWindow, ObservabilityHub, RateWindow, StallTracker, StateCell,
    ThrottledCell,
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
        ObservabilityHub::noop().events(),
        Info,
        "webrtc",
        "dtls.connected",
        node = session_id,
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
    assert_eq!(size_of::<crate::VideoProgress>(), 0);
    assert_eq!(size_of::<LatencyWindow>(), 0);
    assert_eq!(size_of::<StateCell<String>>(), 0);
    assert_eq!(size_of::<ThrottledCell<Vec<u8>>>(), 0);
    assert_eq!(size_of::<DummySessionNode>(), 0);
    assert_eq!(size_of::<ObservabilityHub>(), 0);

    let hub = ObservabilityHub::with_defaults();
    let guard = hub.register_simple("sess-zst", DummySessionNode::default());
    guard.rx_bytes.add(1500);
    guard.stall.beat(200);
    let mut progress: crate::VideoProgress = Default::default();
    progress.observe_at(Instant::now(), 0, true, &guard.stall);
    progress.observe_at(Instant::now(), 40_000_000, false, &guard.stall);
    assert!(guard.stall.snapshot_if_started(Instant::now()).is_none());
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
    assert!(hub.render_prometheus().unwrap().is_none());
    guard.close_with("done");
}

#[cfg(feature = "enabled")]
#[test]
fn test_rate_window_accuracy_and_idle_decay() {
    let base = crate::clock::process_epoch();
    let win = RateWindow::new();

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
    tracker.beat_at(base + Duration::from_millis(133), 200);
    tracker.beat_at(base + Duration::from_millis(1133), 200);

    let s1 = tracker.snapshot(base + Duration::from_millis(1200));
    assert_eq!(s1.stall_count, 1);
    assert_eq!(s1.total_stall_ms, 1000);
    assert_eq!(s1.current_freeze_ms, 0);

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
fn close_flushes_pending_summaries_and_cannot_be_suppressed_by_rate_limit() {
    let mut cfg = ObservabilityConfig::default();
    cfg.events.max_events_per_node_per_sec = 1;
    cfg.events.coalesce_window_ms = 60_000;
    let hub = ObservabilityHub::new(cfg);
    let guard = hub.register_simple("one", DummySessionNode::default());
    crate::obs_on_close!(guard, "test", "stopped", stream = "live/camera");
    let late = guard.events();
    for _ in 0..4 {
        crate::obs_event!(late, Warn, "test", "warning");
    }
    drop(guard);
    crate::obs_event!(late, Info, "test", "late");
    let page = hub.read_events(&EventQuery::default());
    assert_eq!(page.events.len(), 3);
    assert_eq!(page.events[1].occurrences, 3);
    assert_eq!(page.events[2].kind, "stopped");
    assert_eq!(page.events[2].fields["reason"], "dropped");
    assert_eq!(page.events[2].stream.as_deref(), Some("live/camera"));
}

#[cfg(feature = "enabled")]
#[test]
fn guards_are_isolated_and_drop_settles_once() {
    let hub = ObservabilityHub::with_defaults();
    let old = hub.register_simple("same", DummySessionNode::default());
    let old_id = hub.get_node(None, "same", false).unwrap().meta.instance_id;
    let late = old.events();
    for _ in 0..2 {
        old.activate("test", "play", "closed", Some("app/stream"));
    }
    let new = hub.register_simple("same", DummySessionNode::default());
    crate::obs_event!(new.events(), Info, "test", "new");
    assert_eq!(hub.list_nodes(None, false).len(), 2);
    drop(old);
    crate::obs_event!(late, Info, "test", "late");
    let archived = hub.get_instance(&old_id).unwrap();
    assert!(matches!(archived.lifecycle,NodeLifecycle::Closed{reason,..} if reason=="dropped"));
    assert_eq!(archived.recent_events.len(), 1);
    assert_eq!(archived.recent_events[0].kind, "closed");
    let current = hub.get_node(Some("dummy_session"), "same", true).unwrap();
    assert_eq!(current.recent_events.len(), 1);
    assert_eq!(current.recent_events[0].kind, "new");
    new.errors.inc();
    new.close_with("done");
    assert_eq!(
        hub.get_instance(&current.meta.instance_id)
            .unwrap()
            .snapshot["errors"],
        1
    );
    assert!(hub.list_nodes(None, false).is_empty());
}

#[cfg(feature = "enabled")]
#[test]
fn transport_filter_preserves_application_events_and_higher_levels() {
    use tracing_subscriber::{filter::filter_fn, layer::SubscriberExt};

    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(logs.writer())
        .finish()
        .with(filter_fn(crate::allow_transport_log));
    tracing::subscriber::with_default(subscriber, || {
        tracing::debug!(target: "quinn_proto", "PRIVATE_ROOT");
        tracing::trace!(target: "quinn_proto::connection", "PRIVATE_FRAME");
        tracing::debug!(target: "quinn_proto::endpoint", "PRIVATE_REASON");
        tracing::info!(target: "quinn_proto::connection", "state change");
        tracing::warn!(target: "quinn_proto", "transport warning");
        tracing::trace!(target: "quinn_proto_metrics", "application count");
    });
    let output = logs.contents();
    assert!(!output.contains("PRIVATE_"), "{output}");
    for expected in ["state change", "transport warning", "application count"] {
        assert!(output.contains(expected), "{output}");
    }
}

#[cfg(feature = "enabled")]
#[test]
fn event_logs_follow_coalescing_rate_and_storage_decisions() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut config = ObservabilityConfig::default();
    config.events.coalesce_window_ms = 60_000;
    let hub = ObservabilityHub::new(config);
    let node = hub.register_simple("one", DummySessionNode::default());
    crate::obs_on_close!(node, "test", "finished");
    for _ in 0..10 {
        crate::obs_event!(node.events(), Warn, "test", "bad_packet", status = 400);
    }
    crate::obs_event!(node.events(), Warn, "test", "bad_packet", status = 403);
    assert_eq!(logs.contents().matches("bad_packet").count(), 2);
    drop(node);
    let page = hub.read_events(&EventQuery::default());
    assert_eq!(page.events.len(), 4);
    assert_eq!(page.events[2].occurrences, 9);
    assert_eq!(page.events[3].kind, "finished");
    assert_eq!(hub.overview().event_stats.suppressed, 9);
    assert_eq!(logs.contents().matches("finished").count(), 1);

    let mut config = ObservabilityConfig::default();
    config.events.max_events_per_node_per_sec = 0;
    let limited = ObservabilityHub::new(config);
    crate::obs_event!(limited.events(), Error, "test", "rate_rejected");
    assert_eq!(limited.overview().event_stats.rejected, 1);

    let mut config = ObservabilityConfig::default();
    config.events.max_event_bytes = 1;
    let tiny = ObservabilityHub::new(config);
    let node = tiny.register_simple("tiny", DummySessionNode::default());
    crate::obs_event!(node.events(), Error, "test", "oversize_rejected");
    crate::obs_on_close!(node, "test", "terminal_rejected");
    drop(node);
    assert_eq!(tiny.overview().event_stats.rejected, 2);
    assert!(tiny.read_events(&EventQuery::default()).events.is_empty());
    let output = logs.contents();
    assert!(!output.contains("_rejected"), "{output}");
    assert_eq!(output.matches("bad_packet").count(), 2);
}

#[cfg(feature = "enabled")]
#[test]
fn immutable_summaries_and_separate_hubs() {
    let mut cfg = ObservabilityConfig::default();
    cfg.events.coalesce_window_ms = 50;
    let hub = ObservabilityHub::new(cfg);
    let other = ObservabilityHub::with_defaults();
    let guard = hub.register_simple("one", DummySessionNode::default());
    for _ in 0..10 {
        crate::obs_event!(guard.events(), Warn, "test", "error", status = 400);
    }
    crate::obs_event!(guard.events(), Warn, "test", "error", status = 403);
    let query = EventQuery {
        min_level: Some(EventLevel::Warn),
        ..Default::default()
    };
    let page = hub.read_events(&query);
    assert_eq!(page.events.len(), 2);
    assert_eq!(page.events[0].occurrences, 1);
    assert!(other.read_events(&query).events.is_empty());
    std::thread::sleep(Duration::from_millis(60));
    let summaries = hub.read_events(&EventQuery {
        cursor: Some(page.cursor),
        ..query
    });
    assert_eq!(summaries.events.len(), 1);
    assert_eq!(summaries.events[0].occurrences, 9);
    assert_eq!(hub.overview().event_stats.suppressed, 9);
}

#[cfg(feature = "enabled")]
#[test]
fn cursor_recovery_gap_and_reset() {
    use crate::PageStatus;
    let mut cfg = ObservabilityConfig::default();
    cfg.events.global_capacity = 250;
    cfg.events.max_events_per_node_per_sec = 1000;
    let hub = ObservabilityHub::new(cfg);
    let mut q = EventQuery::default();
    let first = hub.read_events(&q);
    q.cursor = Some(first.cursor);
    for n in 1..=250 {
        crate::obs_event!(hub.events(), Info, "test", "append", n = n);
    }
    let page = hub.read_events(&q);
    assert!(page.has_more);
    assert_eq!(page.events[0].seq, 1);
    assert_eq!(page.events.last().unwrap().seq, 200);
    assert_eq!(
        serde_json::to_value(&page).unwrap()["events"][0]["seq"],
        "1"
    );
    let rest = hub.read_events(&EventQuery {
        cursor: Some(page.cursor),
        ..q.clone()
    });
    assert_eq!(rest.events.len(), 50);
    assert_eq!(rest.events[0].seq, 201);
    crate::obs_event!(hub.events(), Info, "test", "evict");
    assert_eq!(hub.read_events(&q).status, PageStatus::Gap);
    assert_eq!(
        ObservabilityHub::with_defaults().read_events(&q).status,
        PageStatus::Reset
    );
    q.access_scope = 1;
    assert_eq!(hub.read_events(&q).status, PageStatus::Reset);
}

#[cfg(feature = "enabled")]
#[test]
fn subscriber_catches_up_and_advances_over_filtered_records() {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            let hub = ObservabilityHub::with_defaults();
            let mut rx = hub
                .subscribe_events(EventQuery {
                    kind: Some("included".into()),
                    ..Default::default()
                })
                .unwrap();
            let first = rx.recv().await.unwrap();
            crate::obs_event!(hub.events(), Info, "test", "excluded");
            assert!(!first.cursor.ends_with(".0"));
            assert!(
                tokio::time::timeout(Duration::from_millis(10), rx.recv())
                    .await
                    .is_err()
            );
            crate::obs_event!(hub.events(), Info, "test", "included");
            let second = rx.recv().await.unwrap();
            assert_ne!(first.cursor, second.cursor);
            assert!(!second.cursor.ends_with(".2"));
            assert_eq!(second.events[0].seq, 2);
        });
}

#[cfg(feature = "enabled")]
#[test]
fn latency_percentile_uses_only_last_64_samples() {
    let lat = LatencyWindow::new();
    for _ in 0..100 {
        lat.record(Duration::from_secs(1));
    }
    for _ in 0..64 {
        lat.record(Duration::from_millis(1));
    }
    assert!((lat.snapshot().p95_ms - 1.0).abs() < 0.01);
}

#[cfg(feature = "prometheus")]
#[test]
fn test_prometheus_exposition() {
    let hub = ObservabilityHub::with_defaults();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    assert!(matches!(
        hub.render_prometheus().unwrap_err().as_ref(),
        crate::ObservabilityError::RecorderNotStarted
    ));
    let _telemetry = crate::TelemetryRuntime::start(&hub);
    let unstarted = ObservabilityHub::with_defaults();
    assert!(matches!(
        unstarted.render_prometheus().unwrap_err().as_ref(),
        crate::ObservabilityError::RecorderNotStarted
    ));
    assert!(
        ObservabilityHub::noop()
            .render_prometheus()
            .unwrap()
            .is_none()
    );
    crate::counter!("yams_test_prom_counter", "suite" => "unit").increment(3);
    let rendered = hub
        .render_prometheus()
        .unwrap()
        .expect("renders prometheus text");
    assert!(rendered.contains("yams_test_prom_counter"));
}

#[cfg(feature = "json-schema")]
#[test]
fn test_snapshot_json_schema_generation() {
    let schema = crate::snapshot_json_schema::<DummySnapshot>();
    assert!(schema.is_object());
}

#[cfg(feature = "enabled")]
#[test]
fn instance_history_and_snapshots_share_local_sequence_numbers() {
    let hub = ObservabilityHub::with_defaults();
    let guard = hub.register_simple("one", DummySessionNode::default());
    let instance = hub.get_node(None, "one", false).unwrap().meta.instance_id;
    for _ in 0..2 {
        crate::obs_event!(hub.events(), Info, "test", "unrelated");
        crate::obs_event!(guard.events(), Info, "test", "visible");
    }
    let page = hub.read_events(&EventQuery {
        instance_id: Some(instance.clone()),
        ..Default::default()
    });
    let report = hub.get_instance(&instance).unwrap();
    for events in [page.events, report.recent_events] {
        assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2]);
    }
}
