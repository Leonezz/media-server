//! Low-cardinality SRT metrics and per-session `Introspectable` node (`KIND = "srt_session"`).

use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Instant};

use observability::{Introspectable, NodeGuard, ObservabilityHub, StateCell};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SrtSessionSnapshot {
    pub peer_addr: String,
    pub role: String,
    pub stream_id: Option<String>,
    pub encrypted: bool,
    pub latency_ms: u16,
    pub packets_rx: u64,
    pub packets_tx: u64,
    pub dropped_too_late: u64,
}

#[derive(Debug)]
pub struct SrtSessionNode {
    pub peer_addr: String,
    pub role: &'static str,
    pub stream_id: StateCell<String>,
    pub encrypted: bool,
    pub latency_ms: u16,
    pub packets_rx: std::sync::atomic::AtomicU64,
    pub packets_tx: std::sync::atomic::AtomicU64,
    pub dropped_too_late: std::sync::atomic::AtomicU64,
}

impl Introspectable for SrtSessionNode {
    const KIND: &'static str = "srt_session";
    type Snapshot = SrtSessionSnapshot;

    fn inspect(&self, _now: Instant) -> Self::Snapshot {
        use std::sync::atomic::Ordering::Relaxed;
        SrtSessionSnapshot {
            peer_addr: self.peer_addr.clone(),
            role: self.role.to_owned(),
            stream_id: self.stream_id.get_cloned(),
            encrypted: self.encrypted,
            latency_ms: self.latency_ms,
            packets_rx: self.packets_rx.load(Relaxed),
            packets_tx: self.packets_tx.load(Relaxed),
            dropped_too_late: self.dropped_too_late.load(Relaxed),
        }
    }
}

pub struct SrtSessionObs {
    node: Option<Arc<SrtSessionNode>>,
    _guard: Option<NodeGuard<SrtSessionNode>>,
    dropped_too_late: std::sync::atomic::AtomicU64,
    role: &'static str,
    encrypted: &'static str,
}

impl SrtSessionObs {
    pub fn register(
        hub: Option<&ObservabilityHub>,
        session_id: &str,
        peer_addr: SocketAddr,
        role: &'static str,
        stream_key: &str,
        encrypted: bool,
        latency_ms: u16,
    ) -> Self {
        let enc_label = if encrypted { "true" } else { "false" };
        observability::gauge!(
            "yams_srt_sessions_active",
            "role" => role,
            "encrypted" => enc_label
        )
        .increment(1.0);
        let (node, _guard) = match hub {
            Some(hub) => {
                let mut labels = BTreeMap::new();
                labels.insert("role".to_owned(), role.to_owned());
                let n = SrtSessionNode {
                    peer_addr: peer_addr.to_string(),
                    role,
                    stream_id: StateCell::with_initial(stream_key.to_owned()),
                    encrypted,
                    latency_ms,
                    packets_rx: std::sync::atomic::AtomicU64::new(0),
                    packets_tx: std::sync::atomic::AtomicU64::new(0),
                    dropped_too_late: std::sync::atomic::AtomicU64::new(0),
                };
                let guard = hub.register(session_id, labels, n);
                let arc = guard.arc();
                guard.activate("srt", "session", "srt.closed", None);
                (Some(arc), Some(guard))
            }
            None => (None, None),
        };
        Self {
            node,
            _guard,
            dropped_too_late: std::sync::atomic::AtomicU64::new(0),
            role,
            encrypted: enc_label,
        }
    }

    pub fn record_rx(&self) {
        if let Some(node) = &self.node {
            node.packets_rx
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        observability::counter!("yams_srt_packets_rx_total", "role" => self.role).increment(1);
    }

    pub fn record_tx(&self, retransmitted: bool) {
        if let Some(node) = &self.node {
            node.packets_tx
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if retransmitted {
            observability::counter!("yams_srt_packets_rexmit_total", "role" => self.role)
                .increment(1);
        } else {
            observability::counter!("yams_srt_packets_tx_total", "role" => self.role).increment(1);
        }
    }

    pub fn record_dropped_too_late(&self, total: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let prev = self.dropped_too_late.swap(total, Relaxed);
        if total > prev {
            observability::counter!("yams_srt_packets_dropped_total", "reason" => "tlpktdrop")
                .increment(total - prev);
        }
        if let Some(node) = &self.node {
            node.dropped_too_late.store(total, Relaxed);
        }
    }
}

impl Drop for SrtSessionObs {
    fn drop(&mut self) {
        observability::gauge!(
            "yams_srt_sessions_active",
            "role" => self.role,
            "encrypted" => self.encrypted
        )
        .decrement(1.0);
    }
}

pub fn record_handshake(outcome: &'static str) {
    observability::counter!("yams_srt_handshakes_total", "outcome" => outcome).increment(1);
}

pub fn record_queue_drop() {
    observability::counter!("yams_srt_packets_dropped_total", "reason" => "queue_full")
        .increment(1);
}
