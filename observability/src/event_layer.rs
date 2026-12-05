//! Structured key-event capture via a `tracing_subscriber::Layer` filtering `target == "yams.event"`.
//!
//! Features when `enabled` is active:
//! - Dual-path emission: a single `obs_event!` writes to normal log outputs AND into bounded in-memory rings.
//! - Automatic 1-second burst coalescing (`occurrences` counter) on `Warn` / `Error` events matching `(node, domain, kind)`.
//! - Per-node 1-second token-bucket safety fuse preventing memory/CPU storms under fault loops.

use serde::{Deserialize, Serialize};

/// Reserved `tracing` target intercepted by [`EventRingLayer`].
pub const EVENT_TARGET: &str = "yams.event";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum EventLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct EventRecord {
    pub seq: u64,
    pub timestamp_unix_ms: u64,
    pub last_seen_unix_ms: u64,
    pub level: EventLevel,
    pub domain: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    pub occurrences: u64,
    pub fields: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct EventQuery {
    pub domain: Option<String>,
    pub kind: Option<String>,
    pub node: Option<String>,
    pub stream: Option<String>,
    pub min_level: Option<EventLevel>,
    pub since_seq: Option<u64>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
pub struct EventStoreConfig {
    pub global_capacity: usize,
    pub per_node_capacity: usize,
    pub coalesce_window_ms: u64,
    pub max_events_per_node_per_sec: u32,
}

impl Default for EventStoreConfig {
    fn default() -> Self {
        Self {
            global_capacity: 512,
            per_node_capacity: 64,
            coalesce_window_ms: 1_000,
            max_events_per_node_per_sec: 50,
        }
    }
}

// ============================================================================
// Enabled implementation
// ============================================================================
#[cfg(feature = "enabled")]
mod imp {
    use std::{
        collections::{HashMap, VecDeque},
        fmt,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
    };

    use tokio::sync::broadcast;
    use tracing::{
        Event, Level, Subscriber,
        field::{Field, Visit},
    };
    use tracing_subscriber::{Layer, layer::Context};

    use crate::clock::{now_ms, unix_now_ms};

    use super::{EVENT_TARGET, EventLevel, EventQuery, EventRecord, EventStoreConfig};

    const MAX_TRACKED_NODE_RINGS: usize = 4096;
    const GLOBAL_BUCKET_KEY: &str = "__global__";

    #[derive(Debug, Default)]
    struct NodeBucket {
        ring: VecDeque<EventRecord>,
        window_sec: u64,
        emitted_in_sec: u32,
        last_touch_ms: u64,
    }

    #[derive(Debug)]
    struct EventStoreInner {
        global_ring: VecDeque<EventRecord>,
        node_buckets: HashMap<String, NodeBucket>,
    }

    #[derive(Debug)]
    pub struct EventStore {
        config: EventStoreConfig,
        next_seq: AtomicU64,
        inner: Mutex<EventStoreInner>,
        broadcast_tx: broadcast::Sender<EventRecord>,
    }

    impl EventStore {
        pub fn new(config: EventStoreConfig) -> Self {
            let (broadcast_tx, _) = broadcast::channel(256);
            Self {
                config: EventStoreConfig {
                    global_capacity: config.global_capacity.max(1),
                    per_node_capacity: config.per_node_capacity.max(1),
                    coalesce_window_ms: config.coalesce_window_ms,
                    max_events_per_node_per_sec: config.max_events_per_node_per_sec.max(1),
                },
                next_seq: AtomicU64::new(1),
                inner: Mutex::new(EventStoreInner {
                    global_ring: VecDeque::with_capacity(config.global_capacity.min(512)),
                    node_buckets: HashMap::new(),
                }),
                broadcast_tx,
            }
        }

        pub fn total_emitted(&self) -> u64 {
            self.next_seq.load(Ordering::Relaxed).saturating_sub(1)
        }

        pub fn recent_severity_counts(&self) -> (usize, usize) {
            let Ok(guard) = self.inner.lock() else {
                return (0, 0);
            };
            let mut warns = 0usize;
            let mut errors = 0usize;
            for rec in &guard.global_ring {
                match rec.level {
                    EventLevel::Warn => warns += 1,
                    EventLevel::Error => errors += 1,
                    EventLevel::Info => {}
                }
            }
            (warns, errors)
        }

        pub fn node_events(&self, node_key: &str) -> Vec<EventRecord> {
            let Ok(guard) = self.inner.lock() else {
                return Vec::new();
            };
            guard
                .node_buckets
                .get(node_key)
                .map(|b| b.ring.iter().cloned().collect())
                .unwrap_or_default()
        }

        /// Drain and remove a node's private ring when its `NodeGuard` closes and archives.
        pub fn take_node_events(&self, node_key: &str) -> Vec<EventRecord> {
            let Ok(mut guard) = self.inner.lock() else {
                return Vec::new();
            };
            guard
                .node_buckets
                .remove(node_key)
                .map(|b| b.ring.into_iter().collect())
                .unwrap_or_default()
        }

        pub fn query(&self, q: &EventQuery) -> Vec<EventRecord> {
            let Ok(guard) = self.inner.lock() else {
                return Vec::new();
            };
            let limit = q.limit.unwrap_or(200).max(1);

            let iter_matches = |rec: &&EventRecord| -> bool {
                if let Some(since) = q.since_seq
                    && rec.seq <= since
                {
                    return false;
                }
                if let Some(min_lvl) = q.min_level
                    && rec.level < min_lvl
                {
                    return false;
                }
                if let Some(ref domain) = q.domain
                    && &rec.domain != domain
                {
                    return false;
                }
                if let Some(ref kind) = q.kind
                    && &rec.kind != kind
                {
                    return false;
                }
                if let Some(ref node) = q.node
                    && rec.node.as_deref() != Some(node.as_str())
                {
                    return false;
                }
                if let Some(ref stream) = q.stream
                    && rec.stream.as_deref() != Some(stream.as_str())
                {
                    return false;
                }
                true
            };

            if let Some(ref node_key) = q.node
                && let Some(bucket) = guard.node_buckets.get(node_key)
            {
                let matched: Vec<EventRecord> =
                    bucket.ring.iter().filter(iter_matches).cloned().collect();
                let skip = matched.len().saturating_sub(limit);
                return matched.into_iter().skip(skip).collect();
            }

            let matched: Vec<EventRecord> = guard
                .global_ring
                .iter()
                .filter(iter_matches)
                .cloned()
                .collect();
            let skip = matched.len().saturating_sub(limit);
            matched.into_iter().skip(skip).collect()
        }

        pub fn subscribe(&self) -> EventReceiver {
            EventReceiver {
                rx: self.broadcast_tx.subscribe(),
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub fn ingest(
            &self,
            level: EventLevel,
            domain: String,
            kind: String,
            node: Option<String>,
            stream: Option<String>,
            fields: serde_json::Map<String, serde_json::Value>,
            mono_ms: u64,
            unix_ms: u64,
        ) {
            let Ok(mut guard) = self.inner.lock() else {
                return;
            };

            // 1. Automatic burst coalescing for Warn/Error events within `coalesce_window_ms`
            if level >= EventLevel::Warn
                && self.config.coalesce_window_ms > 0
                && Self::try_coalesce(
                    &mut guard,
                    level,
                    &domain,
                    &kind,
                    node.as_deref(),
                    &fields,
                    unix_ms,
                    self.config.coalesce_window_ms,
                )
                .is_some()
            {
                return;
            }

            // 2. Per-node 1-second token-bucket rate limiter
            let bucket_key = node.as_deref().unwrap_or(GLOBAL_BUCKET_KEY);
            if guard.node_buckets.len() >= MAX_TRACKED_NODE_RINGS
                && !guard.node_buckets.contains_key(bucket_key)
            {
                // Evict least-recently-touched non-global bucket as safety valve
                if let Some(evict_key) = guard
                    .node_buckets
                    .iter()
                    .filter(|(k, _)| k.as_str() != GLOBAL_BUCKET_KEY)
                    .min_by_key(|(_, b)| b.last_touch_ms)
                    .map(|(k, _)| k.clone())
                {
                    guard.node_buckets.remove(&evict_key);
                }
            }

            let now_sec = mono_ms / 1000;
            {
                let bucket = guard.node_buckets.entry(bucket_key.to_owned()).or_default();
                bucket.last_touch_ms = mono_ms;
                if bucket.window_sec != now_sec {
                    bucket.window_sec = now_sec;
                    bucket.emitted_in_sec = 0;
                }
                if bucket.emitted_in_sec >= self.config.max_events_per_node_per_sec {
                    return;
                }
                bucket.emitted_in_sec += 1;
            }

            // 3. Commit new EventRecord to global ring, node ring, and live subscribers
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
            let record = EventRecord {
                seq,
                timestamp_unix_ms: unix_ms,
                last_seen_unix_ms: unix_ms,
                level,
                domain,
                kind,
                node: node.clone(),
                stream,
                occurrences: 1,
                fields,
            };

            if guard.global_ring.len() >= self.config.global_capacity {
                guard.global_ring.pop_front();
            }
            guard.global_ring.push_back(record.clone());

            if let Some(ref node_key) = node
                && let Some(bucket) = guard.node_buckets.get_mut(node_key)
            {
                if bucket.ring.len() >= self.config.per_node_capacity {
                    bucket.ring.pop_front();
                }
                bucket.ring.push_back(record.clone());
            }

            let _ = self.broadcast_tx.send(record);
        }

        #[allow(clippy::too_many_arguments)]
        fn try_coalesce(
            guard: &mut EventStoreInner,
            level: EventLevel,
            domain: &str,
            kind: &str,
            node: Option<&str>,
            fields: &serde_json::Map<String, serde_json::Value>,
            unix_ms: u64,
            coalesce_window_ms: u64,
        ) -> Option<u64> {
            let target_seq = guard.global_ring.iter_mut().rev().find_map(|rec| {
                if unix_ms.saturating_sub(rec.last_seen_unix_ms) > coalesce_window_ms {
                    return None;
                }
                if rec.level == level
                    && rec.domain == domain
                    && rec.kind == kind
                    && rec.node.as_deref() == node
                {
                    rec.occurrences = rec.occurrences.saturating_add(1);
                    rec.last_seen_unix_ms = unix_ms;
                    rec.fields.clone_from(fields);
                    Some(rec.seq)
                } else {
                    None
                }
            })?;

            if let Some(node_key) = node
                && let Some(bucket) = guard.node_buckets.get_mut(node_key)
                && let Some(node_rec) = bucket.ring.iter_mut().rev().find(|r| r.seq == target_seq)
            {
                node_rec.occurrences = node_rec.occurrences.saturating_add(1);
                node_rec.last_seen_unix_ms = unix_ms;
                node_rec.fields.clone_from(fields);
            }

            Some(target_seq)
        }
    }

    #[derive(Default)]
    struct EventFieldVisitor {
        domain: Option<String>,
        kind: Option<String>,
        node: Option<String>,
        stream: Option<String>,
        fields: serde_json::Map<String, serde_json::Value>,
    }

    impl EventFieldVisitor {
        fn insert_reserved_or_field(&mut self, name: &str, val: String) {
            match name {
                "domain" => self.domain = Some(val),
                "kind" => self.kind = Some(val),
                "node" => self.node = Some(val),
                "stream" => self.stream = Some(val),
                other => {
                    self.fields
                        .insert(other.to_owned(), serde_json::Value::String(val));
                }
            }
        }
    }

    impl Visit for EventFieldVisitor {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.insert_reserved_or_field(field.name(), value.to_owned());
        }

        fn record_bool(&mut self, field: &Field, value: bool) {
            self.fields
                .insert(field.name().to_owned(), serde_json::Value::Bool(value));
        }

        fn record_i64(&mut self, field: &Field, value: i64) {
            self.fields.insert(
                field.name().to_owned(),
                serde_json::Value::Number(value.into()),
            );
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            self.fields.insert(
                field.name().to_owned(),
                serde_json::Value::Number(value.into()),
            );
        }

        fn record_f64(&mut self, field: &Field, value: f64) {
            if let Some(num) = serde_json::Number::from_f64(value) {
                self.fields
                    .insert(field.name().to_owned(), serde_json::Value::Number(num));
            }
        }

        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.insert_reserved_or_field(field.name(), format!("{value:?}"));
        }
    }

    /// `tracing_subscriber::Layer` capturing structured `obs_event!` records.
    #[derive(Debug, Clone)]
    pub struct EventRingLayer {
        store: Arc<EventStore>,
    }

    impl EventRingLayer {
        pub(crate) fn new(store: Arc<EventStore>) -> Self {
            Self { store }
        }
    }

    impl<S: Subscriber> Layer<S> for EventRingLayer {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let meta = event.metadata();
            if meta.target() != EVENT_TARGET {
                return;
            }
            let level = match *meta.level() {
                Level::ERROR => EventLevel::Error,
                Level::WARN => EventLevel::Warn,
                _ => EventLevel::Info,
            };

            let mut visitor = EventFieldVisitor::default();
            event.record(&mut visitor);

            let domain = visitor.domain.unwrap_or_else(|| "general".to_owned());
            let kind = visitor.kind.unwrap_or_else(|| meta.name().to_owned());

            self.store.ingest(
                level,
                domain,
                kind,
                visitor.node,
                visitor.stream,
                visitor.fields,
                now_ms(),
                unix_now_ms(),
            );
        }
    }

    /// Async subscription handle for streaming real-time [`EventRecord`]s (e.g., over SSE).
    pub struct EventReceiver {
        rx: broadcast::Receiver<EventRecord>,
    }

    impl EventReceiver {
        pub async fn recv(&mut self) -> Option<EventRecord> {
            loop {
                match self.rx.recv().await {
                    Ok(rec) => return Some(rec),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }
    }
}

// ============================================================================
// Disabled ZST implementation
// ============================================================================
#[cfg(not(feature = "enabled"))]
mod imp {
    use super::EventRecord;

    #[derive(Debug, Default, Clone, Copy)]
    pub struct EventRingLayer;

    #[derive(Debug, Default)]
    pub struct EventReceiver;

    impl EventReceiver {
        pub async fn recv(&mut self) -> Option<EventRecord> {
            None
        }
    }
}

#[cfg(feature = "enabled")]
pub(crate) use imp::EventStore;
pub use imp::{EventReceiver, EventRingLayer};
