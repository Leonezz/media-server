//! Low-cardinality RIST metrics and per-session `Introspectable` node (`KIND = "rist_session"`).

use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Instant};

use observability::{Introspectable, NodeGuard, ObservabilityHub};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RistSessionSnapshot {
    pub peer_addr: String,
    pub stream_id: String,
    pub profile: &'static str,
    pub role: &'static str,
    pub publication_id: Option<String>,
    pub packets_rx: u64,
    pub packets_tx: u64,
    pub packets_rexmit: u64,
    pub packets_repaired: u64,
}

#[derive(Debug)]
pub struct RistSessionNode {
    pub peer_addr: String,
    pub stream_id: String,
    pub profile: &'static str,
    pub role: &'static str,
    pub publication_id: observability::StateCell<stream_types::PublicationId>,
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
            stream_id: self.stream_id.clone(),
            profile: self.profile,
            role: self.role,
            publication_id: self.publication_id.get_cloned().map(|id| id.to_string()),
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
        stream: &stream_types::StreamIdentifier,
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
                    stream_id: stream.to_string(),
                    profile,
                    role,
                    publication_id: observability::StateCell::new(),
                    packets_rx: std::sync::atomic::AtomicU64::new(0),
                    packets_tx: std::sync::atomic::AtomicU64::new(0),
                    packets_rexmit: std::sync::atomic::AtomicU64::new(0),
                    packets_repaired: std::sync::atomic::AtomicU64::new(0),
                };
                let guard = hub.register(session_id, labels, n);
                let arc = guard.arc();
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

    pub(crate) fn bind_publication(&self, id: stream_types::PublicationId) {
        if let (Some(node), Some(guard)) = (&self.node, &self.guard) {
            node.publication_id.set(id);
            // Registration exposes handshake counters. A successful session
            // starts only when the stream centre has granted a publication.
            guard.activate("rist", self.role, "rist.closed", Some(&node.stream_id));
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

#[test]
fn both_session_roles_report_the_authorized_stream_and_release_the_same_instance() {
    let hub = ObservabilityHub::with_defaults();
    let stream = stream_types::StreamIdentifier::new("live".into(), "camera".into()).unwrap();
    for role in ["play", "publish"] {
        let session = RistSessionObs::register(
            Some(&hub),
            role,
            "127.0.0.1:5050".parse().unwrap(),
            &stream,
            "main",
            role,
        );
        let id = stream_types::PublicationId::from(uuid::Uuid::now_v7());
        session.bind_publication(id);
        session.record_rx();
        session.close("ended");
        let report = hub.get_node(Some("rist_session"), role, true).unwrap();
        assert_eq!(report.snapshot["packets_rx"], 1);
        assert_eq!(report.snapshot["publication_id"], id.to_string());
        assert_eq!(report.snapshot["stream_id"], stream.to_string());
        assert_eq!(report.snapshot["role"], role);
        assert!(hub.get_node(Some("rist_session"), role, false).is_none());
    }
}

#[test]
fn unconfirmed_peer_archives_a_reason_without_a_publication() {
    let hub = ObservabilityHub::with_defaults();
    let stream = stream_types::StreamIdentifier::new("live".into(), "camera".into()).unwrap();
    let session = RistSessionObs::register(
        Some(&hub),
        "pending",
        "127.0.0.1:5050".parse().unwrap(),
        &stream,
        "main",
        "play",
    );
    session.record_rx();
    session.close("unconfirmed");
    let report = hub.get_node(Some("rist_session"), "pending", true).unwrap();
    assert!(
        matches!(report.lifecycle, observability::NodeLifecycle::Closed { reason, .. } if reason == "unconfirmed")
    );
    assert_eq!(report.snapshot["packets_rx"], 1);
    assert!(report.snapshot["publication_id"].is_null());
}
