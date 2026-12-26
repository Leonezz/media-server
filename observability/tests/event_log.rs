//! Keep tracing capture in its own test executable. Other hub tests emit
//! from the same callsites on threads without this test's local subscriber.
#![cfg(feature = "enabled")]

use std::time::Instant;

use observability::{EventQuery, Introspectable, ObservabilityConfig, ObservabilityHub};

struct TestNode;

impl Introspectable for TestNode {
    const KIND: &'static str = "test";
    type Snapshot = ();

    fn inspect(&self, _: Instant) {}
}

#[test]
fn event_logs_follow_coalescing_rate_and_storage_decisions() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let mut config = ObservabilityConfig::default();
    config.events.coalesce_window_ms = 60_000;
    let hub = ObservabilityHub::new(config);
    let node = hub.register_simple("one", TestNode);
    observability::obs_on_close!(node, "test", "finished");
    for _ in 0..10 {
        observability::obs_event!(node.events(), Warn, "test", "bad_packet", status = 400);
    }
    observability::obs_event!(node.events(), Warn, "test", "bad_packet", status = 403);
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
    observability::obs_event!(limited.events(), Error, "test", "rate_rejected");
    assert_eq!(limited.overview().event_stats.rejected, 1);

    let mut config = ObservabilityConfig::default();
    config.events.max_event_bytes = 1;
    let tiny = ObservabilityHub::new(config);
    let node = tiny.register_simple("tiny", TestNode);
    observability::obs_event!(node.events(), Error, "test", "oversize_rejected");
    observability::obs_on_close!(node, "test", "terminal_rejected");
    drop(node);
    assert_eq!(tiny.overview().event_stats.rejected, 2);
    assert!(tiny.read_events(&EventQuery::default()).events.is_empty());
    let output = logs.contents();
    assert!(!output.contains("_rejected"), "{output}");
    assert_eq!(output.matches("bad_packet").count(), 2);
}
