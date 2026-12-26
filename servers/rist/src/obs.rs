//! Low-cardinality RIST metrics and per-session `Introspectable` node (`KIND = "rist_session"`).

use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Instant};

use observability::{Introspectable, NodeGuard, ObservabilityHub};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RistSessionSnapshot {
    pub peer_addr: String,
    pub profile: &'static str,
    pub role: &'static str,
    pub packets_rx: u64,
    pub packets_tx: u64,
    pub packets_rexmit: u64,
    pub packets_repaired: u64,
}

#[derive(Debug)]
pub struct RistSessionNode {
    pub peer_addr: String,
    pub profile: &'static str,
    pub role: &'static str,
    pub packets_rx: std::sync::atomic::AtomicU64,
    pub packets_tx: std::sync::atomic::AtomicU64,
    pub packets_rexmit: std::sync::atomic::AtomicU64,
    pub packets_repaired: std::sync::atomic::AtomicU64,
}

impl Introspectable for RistSessionNode {
    const KIND: &'static str = "rist_session";
    type Snapshot = RistSessionSnapshot;

    fn inspect(&self, _now: Instant) -> Self::Snapshot {
        use std::sync::atomic::Ordering::Relaxed;
        RistSessionSnapshot {
            peer_addr: self.peer_addr.clone(),
            profile: self.profile,
            role: self.role,
            packets_rx: self.packets_rx.load(Relaxed),
            packets_tx: self.packets_tx.load(Relaxed),
            packets_rexmit: self.packets_rexmit.load(Relaxed),
            packets_repaired: self.packets_repaired.load(Relaxed),
        }
    }
}

pub struct RistSessionObs {
    node: Option<Arc<RistSessionNode>>,
    guard: Option<NodeGuard<RistSessionNode>>,
    packets_rexmit: std::sync::atomic::AtomicU64,
    packets_repaired: std::sync::atomic::AtomicU64,
    profile: &'static str,
    role: &'static str,
}

impl RistSessionObs {
    pub fn register(
        hub: Option<&ObservabilityHub>,
        session_id: &str,
        peer_addr: SocketAddr,
        profile: &'static str,
        role: &'static str,
    ) -> Self {
        observability::gauge!(
            "yams_rist_sessions_active",
            "profile" => profile,
            "role" => role
        )
        .increment(1.0);
        let (node, guard) = match hub.filter(|hub| hub.is_active()) {
            Some(hub) => {
                let mut labels = BTreeMap::new();
                labels.insert("profile".to_owned(), profile.to_owned());
                labels.insert("role".to_owned(), role.to_owned());
                let n = RistSessionNode {
                    peer_addr: peer_addr.to_string(),
                    profile,
                    role,
                    packets_rx: std::sync::atomic::AtomicU64::new(0),
                    packets_tx: std::sync::atomic::AtomicU64::new(0),
                    packets_rexmit: std::sync::atomic::AtomicU64::new(0),
                    packets_repaired: std::sync::atomic::AtomicU64::new(0),
                };
                let guard = hub.register(session_id, labels, n);
                let arc = guard.arc();
                guard.activate("rist", "session", "rist.closed", None);
                (Some(arc), Some(guard))
            }
            None => (None, None),
        };
        Self {
            node,
            guard,
            packets_rexmit: std::sync::atomic::AtomicU64::new(0),
            packets_repaired: std::sync::atomic::AtomicU64::new(0),
            profile,
            role,
        }
    }

    pub fn record_rx(&self) {
        if let Some(n) = &self.node {
            n.packets_rx
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        observability::counter!("yams_rist_packets_rx_total", "profile" => self.profile)
            .increment(1);
    }

    pub fn record_tx(&self) {
        if let Some(n) = &self.node {
            n.packets_tx
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        observability::counter!("yams_rist_packets_tx_total", "profile" => self.profile)
            .increment(1);
    }

    pub(crate) fn close(mut self, reason: &'static str) {
        if let Some(guard) = self.guard.take() {
            guard.close_with(reason);
        }
    }

    pub fn sync_engine_counters(&self, rexmit: u64, repaired: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let prev_r = self.packets_rexmit.swap(rexmit, Relaxed);
        if rexmit > prev_r {
            observability::counter!("yams_rist_packets_rexmit_total", "profile" => self.profile)
                .increment(rexmit - prev_r);
        }
        let prev_p = self.packets_repaired.swap(repaired, Relaxed);
        if repaired > prev_p {
            observability::counter!("yams_rist_packets_repaired_total", "profile" => self.profile)
                .increment(repaired - prev_p);
        }
        if let Some(n) = &self.node {
            n.packets_rexmit.store(rexmit, Relaxed);
            n.packets_repaired.store(repaired, Relaxed);
        }
    }
}

impl Drop for RistSessionObs {
    fn drop(&mut self) {
        observability::gauge!(
            "yams_rist_sessions_active",
            "profile" => self.profile,
            "role" => self.role
        )
        .decrement(1.0);
    }
}
