//! High-cardinality runtime introspection registry and RAII lifecycle guard ([`NodeGuard`]).

use std::{collections::BTreeMap, time::Instant};

use serde::{Deserialize, Serialize};

use crate::event_layer::EventRecord;

/// Implemented by domain observability state nodes (e.g. `StreamNode`, `WebRtcSessionNode`).
pub trait Introspectable: Send + Sync + 'static {
    const KIND: &'static str;
    type Snapshot: Serialize + Send + 'static;

    fn inspect(&self, now: Instant) -> Self::Snapshot;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct NodeMeta {
    pub id: u64,
    pub instance_id: String,
    pub kind: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    pub created_unix_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NodeLifecycle {
    Active,
    Closed { closed_unix_ms: u64, reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct NodeReport {
    pub meta: NodeMeta,
    pub uptime_ms: u64,
    pub lifecycle: NodeLifecycle,
    pub sampled_at_unix_ms: Option<u64>,
    pub version: u64,
    pub snapshot: serde_json::Value,
    pub recent_events: Vec<EventRecord>,
}

// ============================================================================
// Enabled implementation
// ============================================================================
#[cfg(feature = "enabled")]
mod imp {
    use std::{
        collections::{BTreeMap, VecDeque},
        fmt,
        ops::Deref,
        sync::{
            Arc, Mutex, RwLock, Weak,
            atomic::{AtomicU64, Ordering},
        },
        time::Instant,
    };

    use crate::{clock::unix_now_ms, event_layer::EventStore};

    use super::{Introspectable, NodeLifecycle, NodeMeta, NodeReport};

    trait DynIntrospectable: Send + Sync {
        fn inspect_json(&self, now: Instant) -> serde_json::Value;
    }

    impl<N: Introspectable> DynIntrospectable for N {
        fn inspect_json(&self, now: Instant) -> serde_json::Value {
            serde_json::to_value(self.inspect(now)).unwrap_or(serde_json::Value::Null)
        }
    }

    use crate::event_layer::EventSink;
    use std::collections::BTreeSet;
    use std::sync::OnceLock;

    struct ActiveEntry {
        meta: NodeMeta,
        created_at: Instant,
        node: Arc<dyn DynIntrospectable>,
        sampled: Mutex<Option<Arc<NodeReport>>>,
        version: AtomicU64,
    }

    impl ActiveEntry {
        fn report(&self) -> Arc<NodeReport> {
            let now = Instant::now();
            let version = self.version.fetch_add(1, Ordering::Relaxed) + 1;
            let snapshot = self.node.inspect_json(now);
            let report = Arc::new(NodeReport {
                meta: self.meta.clone(),
                uptime_ms: now.saturating_duration_since(self.created_at).as_millis() as u64,
                lifecycle: NodeLifecycle::Active,
                sampled_at_unix_ms: Some(unix_now_ms()),
                version,
                snapshot,
                recent_events: Vec::new(),
            });
            if !report.snapshot.is_null()
                && let Ok(mut cache) = self.sampled.lock()
                && cache.as_ref().is_none_or(|old| old.version < version)
            {
                *cache = Some(report.clone());
            }
            report
        }
    }

    #[derive(Default)]
    struct Registry {
        active: BTreeMap<u64, Arc<ActiveEntry>>,
        by_key: BTreeMap<(String, String), BTreeSet<u64>>,
        closed: VecDeque<(Arc<NodeReport>, usize)>,
        closed_bytes: usize,
    }

    enum Selection {
        Active(Arc<ActiveEntry>),
        Closed(Arc<NodeReport>),
    }

    pub struct IntrospectRegistry {
        closed_capacity: usize,
        next_id: AtomicU64,
        entries: RwLock<Registry>,
        event_store: Arc<EventStore>,
    }

    impl fmt::Debug for IntrospectRegistry {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("IntrospectRegistry")
                .field("closed_capacity", &self.closed_capacity)
                .finish_non_exhaustive()
        }
    }
    impl IntrospectRegistry {
        pub(crate) fn new(closed_capacity: usize, event_store: Arc<EventStore>) -> Self {
            Self {
                closed_capacity,
                next_id: AtomicU64::new(1),
                entries: RwLock::default(),
                event_store,
            }
        }
        pub(crate) fn register<N: Introspectable>(
            self: &Arc<Self>,
            key: String,
            labels: BTreeMap<String, String>,
            node: N,
        ) -> NodeGuard<N> {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let instance_id = format!("{}.{}", self.event_store.runtime_id, id);
            let sink = self
                .event_store
                .sink(Some((instance_id.clone(), key.clone())));
            let meta = NodeMeta {
                id,
                instance_id,
                kind: N::KIND.to_owned(),
                key: key.clone(),
                labels,
                created_unix_ms: unix_now_ms(),
            };
            let node = Arc::new(node);
            let entry = Arc::new(ActiveEntry {
                meta,
                created_at: Instant::now(),
                node: node.clone(),
                sampled: Mutex::default(),
                version: AtomicU64::default(),
            });
            let mut state = self.entries.write().expect("introspection registry");
            state.active.insert(id, entry.clone());
            state
                .by_key
                .entry((N::KIND.to_owned(), key.clone()))
                .or_default()
                .insert(id);
            NodeGuard {
                node,
                key,
                registration: Some(GuardRegistration {
                    entry,
                    sink,
                    registry: Arc::downgrade(self),
                    session: OnceLock::new(),
                    terminal: OnceLock::new(),
                }),
            }
        }
        pub(crate) fn active_counts_by_kind(&self) -> BTreeMap<String, usize> {
            let mut counts = BTreeMap::new();
            if let Ok(state) = self.entries.read() {
                for ((kind, _), ids) in &state.by_key {
                    *counts.entry(kind.clone()).or_insert(0) += ids.len();
                }
            }
            counts
        }
        pub(crate) fn closed_count(&self) -> usize {
            self.entries.read().map_or(0, |state| state.closed.len())
        }
        fn inspect(&self, selection: Selection, with_events: bool) -> NodeReport {
            let mut report = Arc::unwrap_or_clone(match selection {
                Selection::Active(entry) => entry.report(),
                Selection::Closed(report) => report,
            });
            if with_events {
                report.recent_events = self.event_store.node_events(&report.meta.instance_id);
            }
            report
        }
        pub(crate) fn list_page(
            &self,
            kind: Option<&str>,
            include_closed: bool,
            offset: usize,
            limit: usize,
            exclude: Option<&str>,
        ) -> Vec<NodeReport> {
            let accept = |meta: &NodeMeta| {
                kind.is_none_or(|k| k == meta.kind) && exclude != Some(meta.kind.as_str())
            };
            let selected = {
                let Ok(state) = self.entries.read() else {
                    return Vec::new();
                };
                let active = state
                    .active
                    .values()
                    .filter(|e| accept(&e.meta))
                    .cloned()
                    .map(Selection::Active);
                let closed = state
                    .closed
                    .iter()
                    .rev()
                    .filter(|(e, _)| include_closed && accept(&e.meta))
                    .map(|(e, _)| Selection::Closed(e.clone()));
                active
                    .chain(closed)
                    .skip(offset)
                    .take(limit.min(200))
                    .collect::<Vec<_>>()
            };
            selected
                .into_iter()
                .map(|e| self.inspect(e, false))
                .collect()
        }
        pub(crate) fn get_node(
            &self,
            kind: Option<&str>,
            key: &str,
            include_closed: bool,
        ) -> Option<NodeReport> {
            let selected = {
                let state = self.entries.read().ok()?;
                let active = match kind {
                    Some(k) => state
                        .by_key
                        .get(&(k.to_owned(), key.to_owned()))
                        .and_then(|ids| ids.last())
                        .and_then(|id| state.active.get(id)),
                    None => state.active.values().rev().find(|e| e.meta.key == key),
                };
                active.cloned().map(Selection::Active).or_else(|| {
                    state
                        .closed
                        .iter()
                        .rev()
                        .find(|(r, _)| {
                            include_closed
                                && r.meta.key == key
                                && kind.is_none_or(|k| k == r.meta.kind)
                        })
                        .map(|(r, _)| Selection::Closed(r.clone()))
                })?
            };
            Some(self.inspect(selected, true))
        }
        pub(crate) fn get_instance(&self, instance: &str) -> Option<NodeReport> {
            let (runtime, id) = instance.rsplit_once('.')?;
            if runtime != self.event_store.runtime_id {
                return None;
            }
            let id = id.parse::<u64>().ok()?;
            let selected = {
                let state = self.entries.read().ok()?;
                state
                    .active
                    .get(&id)
                    .cloned()
                    .map(Selection::Active)
                    .or_else(|| {
                        state
                            .closed
                            .iter()
                            .find(|(r, _)| r.meta.id == id)
                            .map(|(r, _)| Selection::Closed(r.clone()))
                    })?
            };
            let mut report = self.inspect(selected, true);
            // Match the event IDs returned by an instance-scoped journal.
            for event in &mut report.recent_events {
                event.seq = event.instance_seq;
            }
            Some(report)
        }
        fn archive(&self, entry: &ActiveEntry, reason: String, report: Option<Arc<NodeReport>>) {
            let mut report = report
                .map(Arc::unwrap_or_clone)
                .unwrap_or_else(|| NodeReport {
                    meta: entry.meta.clone(),
                    uptime_ms: 0,
                    lifecycle: NodeLifecycle::Active,
                    version: 0,
                    sampled_at_unix_ms: None,
                    snapshot: serde_json::Value::Null,
                    recent_events: Vec::new(),
                });
            report.lifecycle = NodeLifecycle::Closed {
                closed_unix_ms: unix_now_ms(),
                reason,
            };
            report.uptime_ms = entry.created_at.elapsed().as_millis() as u64;
            let size = serde_json::to_vec(&report).map_or(0, |v| v.len());
            let key = (entry.meta.kind.clone(), entry.meta.key.clone());
            let Ok(mut state) = self.entries.write() else {
                return;
            };
            if state.active.remove(&entry.meta.id).is_none() {
                return;
            }
            if let Some(ids) = state.by_key.get_mut(&key) {
                ids.remove(&entry.meta.id);
                if ids.is_empty() {
                    state.by_key.remove(&key);
                }
            }
            state.closed.push_back((Arc::new(report), size));
            state.closed_bytes += size;
            while state.closed.len() > self.closed_capacity || state.closed_bytes > 8 * 1024 * 1024
            {
                if let Some((_, bytes)) = state.closed.pop_front() {
                    state.closed_bytes -= bytes;
                }
            }
        }
    }
    struct Session {
        protocol: &'static str,
        role: &'static str,
        terminal_kind: &'static str,
        stream: Option<String>,
        started: Instant,
    }
    struct GuardRegistration {
        entry: Arc<ActiveEntry>,
        sink: EventSink,
        registry: Weak<IntrospectRegistry>,
        session: OnceLock<Session>,
        terminal: OnceLock<(&'static str, &'static str, serde_json::Value)>,
    }
    #[must_use = "dropping NodeGuard immediately unregisters and archives the node"]
    pub struct NodeGuard<N: Introspectable> {
        node: Arc<N>,
        key: String,
        registration: Option<GuardRegistration>,
    }

    impl<N: Introspectable + fmt::Debug> fmt::Debug for NodeGuard<N> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("NodeGuard")
                .field("key", &self.key)
                .field("node", &self.node)
                .finish()
        }
    }

    impl<N: Introspectable> NodeGuard<N> {
        pub(crate) fn noop(key: String, node: N) -> Self {
            Self {
                node: Arc::new(node),
                key,
                registration: None,
            }
        }

        #[inline]
        pub fn key(&self) -> &str {
            &self.key
        }

        #[inline]
        pub fn arc(&self) -> Arc<N> {
            Arc::clone(&self.node)
        }

        pub fn events(&self) -> EventSink {
            self.registration
                .as_ref()
                .map(|r| r.sink.clone())
                .unwrap_or_default()
        }

        /// Arm one resource-specific terminal event for explicit close or Drop.
        pub fn on_close(
            &self,
            domain: &'static str,
            kind: &'static str,
            fields: serde_json::Value,
        ) {
            if let Some(reg) = &self.registration {
                let _ = reg.terminal.set((domain, kind, fields));
            }
        }
        /// Record successful activation exactly once, after the protocol commits.
        pub fn activate(
            &self,
            protocol: &'static str,
            role: &'static str,
            terminal_kind: &'static str,
            stream: Option<&str>,
        ) {
            if let Some(reg) = &self.registration {
                reg.session.get_or_init(|| {
                    crate::gauge!("yams_sessions_active","protocol"=>protocol,"role"=>role)
                        .increment(1.0);
                    crate::counter!("yams_sessions_opened_total","protocol"=>protocol,"role"=>role)
                        .increment(1);
                    Session {
                        protocol,
                        role,
                        terminal_kind,
                        stream: stream.map(str::to_owned),
                        started: Instant::now(),
                    }
                });
            }
        }
        pub fn close_with(mut self, reason: impl Into<String>) {
            if self.registration.is_some() {
                self.finish(Some(reason.into()));
            }
        }
        fn finish(&mut self, reason: Option<String>) {
            let Some(reg) = self.registration.take() else {
                return;
            };
            let sample = if reason.is_some() {
                Some(reg.entry.report())
            } else {
                reg.entry.sampled.lock().ok().and_then(|mut v| v.take())
            };
            let reason = reason.unwrap_or_else(|| "dropped".into());
            let terminal = if let Some(session) = reg.session.get() {
                let Session { protocol, role, .. } = *session;
                crate::gauge!("yams_sessions_active","protocol"=>protocol,"role"=>role)
                    .decrement(1.0);
                crate::counter!("yams_sessions_closed_total","protocol"=>protocol,"role"=>role)
                    .increment(1);
                crate::histogram!("yams_session_duration_seconds","protocol"=>protocol,"role"=>role).record(session.started.elapsed().as_secs_f64());
                Some((
                    protocol,
                    session.terminal_kind,
                    serde_json::json!({"reason":reason,"stream":session.stream,"role":role}),
                ))
            } else {
                reg.terminal.into_inner().map(|(domain, kind, mut fields)| {
                    if let Some(obj) = fields.as_object_mut() {
                        obj.insert("reason".into(), serde_json::Value::String(reason.clone()));
                    }
                    (domain, kind, fields)
                })
            };
            reg.sink.seal(terminal);
            if let Some(registry) = reg.registry.upgrade() {
                registry.archive(&reg.entry, reason, sample);
            }
        }
    }

    impl<N: Introspectable> Deref for NodeGuard<N> {
        type Target = N;

        #[inline]
        fn deref(&self) -> &Self::Target {
            &self.node
        }
    }

    impl<N: Introspectable> Drop for NodeGuard<N> {
        fn drop(&mut self) {
            self.finish(None);
        }
    }
}

// ============================================================================
// Disabled implementation
// ============================================================================
#[cfg(not(feature = "enabled"))]
mod imp {
    use std::{fmt, ops::Deref, sync::Arc};

    use super::Introspectable;

    #[must_use = "dropping NodeGuard immediately unregisters and archives the node"]
    pub struct NodeGuard<N: Introspectable> {
        key: String,
        node: Arc<N>,
    }

    impl<N: Introspectable + fmt::Debug> fmt::Debug for NodeGuard<N> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("NodeGuard")
                .field("node", &self.node)
                .finish()
        }
    }

    impl<N: Introspectable> NodeGuard<N> {
        pub(crate) fn noop(key: String, node: N) -> Self {
            Self {
                key,
                node: Arc::new(node),
            }
        }

        #[inline(always)]
        pub fn key(&self) -> &str {
            &self.key
        }

        #[inline(always)]
        pub fn arc(&self) -> Arc<N> {
            Arc::clone(&self.node)
        }

        #[inline(always)]
        pub fn close_with(self, _reason: impl Into<String>) {}
        pub fn events(&self) -> crate::EventSink {
            crate::EventSink
        }
        pub fn on_close(&self, _: &'static str, _: &'static str, _: serde_json::Value) {}
        pub fn activate(&self, _: &'static str, _: &'static str, _: &'static str, _: Option<&str>) {
        }
    }

    impl<N: Introspectable> Deref for NodeGuard<N> {
        type Target = N;

        #[inline(always)]
        fn deref(&self) -> &Self::Target {
            &self.node
        }
    }
}

#[cfg(feature = "enabled")]
pub(crate) use imp::IntrospectRegistry;
pub use imp::NodeGuard;

#[test]
fn disabled_registry_preserves_the_resource_key() {
    struct TestNode;
    impl Introspectable for TestNode {
        const KIND: &'static str = "test_session";
        type Snapshot = ();
        fn inspect(&self, _now: Instant) {}
    }
    let hub = crate::ObservabilityHub::noop();
    let guard = hub.register_simple("session-123", TestNode);
    assert_eq!(guard.key(), "session-123");
    assert!(hub.get_node(None, guard.key(), true).is_none());
}
