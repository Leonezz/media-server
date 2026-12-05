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

    struct ActiveEntry {
        meta: NodeMeta,
        created_at: Instant,
        node: Arc<dyn DynIntrospectable>,
    }

    pub struct IntrospectRegistry {
        closed_capacity: usize,
        next_id: AtomicU64,
        active: RwLock<BTreeMap<(String, String), ActiveEntry>>,
        closed_ring: Mutex<VecDeque<NodeReport>>,
        event_store: Arc<EventStore>,
    }

    impl fmt::Debug for IntrospectRegistry {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("IntrospectRegistry")
                .field("closed_capacity", &self.closed_capacity)
                .finish()
        }
    }

    impl IntrospectRegistry {
        pub(crate) fn new(closed_capacity: usize, event_store: Arc<EventStore>) -> Self {
            Self {
                closed_capacity: closed_capacity.max(1),
                next_id: AtomicU64::new(1),
                active: RwLock::new(BTreeMap::new()),
                closed_ring: Mutex::new(VecDeque::with_capacity(closed_capacity.min(256))),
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
            let created_at = Instant::now();
            let created_unix_ms = unix_now_ms();
            let meta = NodeMeta {
                id,
                kind: N::KIND.to_owned(),
                key: key.clone(),
                labels,
                created_unix_ms,
            };
            let node_arc = Arc::new(node);
            let dyn_arc: Arc<dyn DynIntrospectable> = node_arc.clone();

            if let Ok(mut active) = self.active.write() {
                active.insert(
                    (N::KIND.to_owned(), key.clone()),
                    ActiveEntry {
                        meta: meta.clone(),
                        created_at,
                        node: dyn_arc,
                    },
                );
            }

            NodeGuard {
                node: node_arc,
                key,
                registration: Some(GuardRegistration {
                    meta,
                    created_at,
                    registry: Arc::downgrade(self),
                    close_reason: None,
                }),
            }
        }

        pub(crate) fn active_counts_by_kind(&self) -> BTreeMap<String, usize> {
            let Ok(active) = self.active.read() else {
                return BTreeMap::new();
            };
            let mut counts = BTreeMap::new();
            for (kind, _) in active.keys() {
                *counts.entry(kind.clone()).or_insert(0) += 1;
            }
            counts
        }

        pub(crate) fn closed_count(&self) -> usize {
            self.closed_ring.lock().map_or(0, |r| r.len())
        }

        pub(crate) fn list_nodes(
            &self,
            kind_filter: Option<&str>,
            include_closed: bool,
        ) -> Vec<NodeReport> {
            let now = Instant::now();
            let mut out = Vec::new();

            if let Ok(active) = self.active.read() {
                for ((kind, _), entry) in active.iter() {
                    if let Some(filter) = kind_filter
                        && kind != filter
                    {
                        continue;
                    }
                    out.push(NodeReport {
                        meta: entry.meta.clone(),
                        uptime_ms: now.saturating_duration_since(entry.created_at).as_millis()
                            as u64,
                        lifecycle: NodeLifecycle::Active,
                        snapshot: entry.node.inspect_json(now),
                        recent_events: self.event_store.node_events(&entry.meta.key),
                    });
                }
            }

            if include_closed && let Ok(closed) = self.closed_ring.lock() {
                for rep in closed.iter().rev() {
                    if let Some(filter) = kind_filter
                        && rep.meta.kind != filter
                    {
                        continue;
                    }
                    out.push(rep.clone());
                }
            }

            out
        }

        pub(crate) fn get_node(
            &self,
            kind_filter: Option<&str>,
            key: &str,
            include_closed: bool,
        ) -> Option<NodeReport> {
            let now = Instant::now();
            if let Ok(active) = self.active.read() {
                if let Some(kind) = kind_filter {
                    if let Some(entry) = active.get(&(kind.to_owned(), key.to_owned())) {
                        return Some(NodeReport {
                            meta: entry.meta.clone(),
                            uptime_ms: now.saturating_duration_since(entry.created_at).as_millis()
                                as u64,
                            lifecycle: NodeLifecycle::Active,
                            snapshot: entry.node.inspect_json(now),
                            recent_events: self.event_store.node_events(&entry.meta.key),
                        });
                    }
                } else {
                    for ((_, entry_key), entry) in active.iter() {
                        if entry_key == key {
                            return Some(NodeReport {
                                meta: entry.meta.clone(),
                                uptime_ms: now
                                    .saturating_duration_since(entry.created_at)
                                    .as_millis() as u64,
                                lifecycle: NodeLifecycle::Active,
                                snapshot: entry.node.inspect_json(now),
                                recent_events: self.event_store.node_events(&entry.meta.key),
                            });
                        }
                    }
                }
            }

            if include_closed && let Ok(closed) = self.closed_ring.lock() {
                for rep in closed.iter().rev() {
                    if rep.meta.key == key
                        && kind_filter.is_none_or(|filter| rep.meta.kind == filter)
                    {
                        return Some(rep.clone());
                    }
                }
            }

            None
        }

        fn unregister_and_archive(
            &self,
            meta: NodeMeta,
            created_at: Instant,
            final_snapshot: serde_json::Value,
            reason: String,
        ) {
            let now = Instant::now();
            let closed_unix_ms = unix_now_ms();
            let map_key = (meta.kind.clone(), meta.key.clone());

            if let Ok(mut active) = self.active.write()
                && active.get(&map_key).is_some_and(|e| e.meta.id == meta.id)
            {
                active.remove(&map_key);
            }

            let recent_events = self.event_store.take_node_events(&meta.key);
            let report = NodeReport {
                meta,
                uptime_ms: now.saturating_duration_since(created_at).as_millis() as u64,
                lifecycle: NodeLifecycle::Closed {
                    closed_unix_ms,
                    reason,
                },
                snapshot: final_snapshot,
                recent_events,
            };

            if let Ok(mut closed) = self.closed_ring.lock() {
                if closed.len() >= self.closed_capacity {
                    closed.pop_front();
                }
                closed.push_back(report);
            }
        }
    }

    struct GuardRegistration {
        meta: NodeMeta,
        created_at: Instant,
        registry: Weak<IntrospectRegistry>,
        close_reason: Option<String>,
    }

    /// RAII lifecycle handle (`!Clone`) for a registered [`Introspectable`] node.
    ///
    /// Dropping `NodeGuard<N>` automatically captures a final post-mortem snapshot and
    /// moves the node from the active table into `RecentClosedRing`.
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

        /// Explicitly close the node with a semantic reason (e.g. `"client_delete"`, `"idle_timeout"`).
        pub fn close_with(mut self, reason: impl Into<String>) {
            if let Some(ref mut reg) = self.registration {
                reg.close_reason = Some(reason.into());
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
            if let Some(reg) = self.registration.take()
                && let Some(registry) = reg.registry.upgrade()
            {
                let final_snapshot =
                    serde_json::to_value(self.node.inspect(Instant::now())).unwrap_or_default();
                let reason = reg.close_reason.unwrap_or_else(|| "dropped".to_owned());
                registry.unregister_and_archive(reg.meta, reg.created_at, final_snapshot, reason);
            }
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
        pub(crate) fn noop(_key: String, node: N) -> Self {
            Self {
                node: Arc::new(node),
            }
        }

        #[inline(always)]
        pub fn key(&self) -> &str {
            ""
        }

        #[inline(always)]
        pub fn arc(&self) -> Arc<N> {
            Arc::clone(&self.node)
        }

        #[inline(always)]
        pub fn close_with(self, _reason: impl Into<String>) {}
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
