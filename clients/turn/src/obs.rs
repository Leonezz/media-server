//! Observability node and runtime probe for [`TurnClientEngine`] (`KIND = "turn_client"`).

use std::{collections::BTreeMap, net::SocketAddr, time::Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use observability::{
    Introspectable, LatencyStats, LatencyWindow, NodeGuard, ObservabilityHub, RateWindow,
    StateCell, ThrottledCell,
};

use yams_diagnostics::{Diagnostic, DiagnosticReport};

use turn_proto::engine::{TurnClientEngine, TurnClientEvent, TurnClientState};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnChannelBindingSnapshot {
    pub channel_number: u16,
    pub peer_addr: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnClientSnapshot {
    pub server_addr: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relayed_addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mapped_addr: Option<String>,
    pub lifetime_remaining_s: f64,
    pub stun_rtt: LatencyStats,
    pub tx_kbps: f64,
    pub rx_kbps: f64,
    pub tx_total_bytes: u64,
    pub rx_total_bytes: u64,
    pub bound_channels: Vec<TurnChannelBindingSnapshot>,
}

#[derive(Debug)]
pub struct TurnClientNode {
    pub server_addr: String,
    pub state: StateCell<String>,
    pub relayed_addr: StateCell<String>,
    pub mapped_addr: StateCell<String>,
    pub expiry_instant: StateCell<Instant>,
    pub stun_rtt: LatencyWindow,
    pub tx_bytes: RateWindow,
    pub rx_bytes: RateWindow,
    pub bound_channels: ThrottledCell<Vec<TurnChannelBindingSnapshot>>,
}

impl TurnClientNode {
    pub fn new(server_addr: String) -> Self {
        Self {
            server_addr,
            state: StateCell::with_initial("idle".to_owned()),
            relayed_addr: StateCell::new(),
            mapped_addr: StateCell::new(),
            expiry_instant: StateCell::new(),
            stun_rtt: LatencyWindow::new(),
            tx_bytes: RateWindow::new(),
            rx_bytes: RateWindow::new(),
            bound_channels: ThrottledCell::new(),
        }
    }
}

impl Introspectable for TurnClientNode {
    const KIND: &'static str = "turn_client";
    type Snapshot = TurnClientSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let lifetime_remaining_s = self
            .expiry_instant
            .get_cloned()
            .map(|exp| exp.saturating_duration_since(now).as_secs_f64())
            .unwrap_or(0.0);
        let tx = self.tx_bytes.snapshot(now);
        let rx = self.rx_bytes.snapshot(now);

        TurnClientSnapshot {
            server_addr: self.server_addr.clone(),
            state: self.state.get_cloned().unwrap_or_else(|| "idle".to_owned()),
            relayed_addr: self.relayed_addr.get_cloned(),
            mapped_addr: self.mapped_addr.get_cloned(),
            lifetime_remaining_s,
            stun_rtt: self.stun_rtt.snapshot(),
            tx_kbps: tx.kbps(),
            rx_kbps: rx.kbps(),
            tx_total_bytes: tx.total,
            rx_total_bytes: rx.total,
            bound_channels: self.bound_channels.get_cloned().unwrap_or_default(),
        }
    }
}

/// Observability probe for [`TurnClientEngine`] (`KIND = "turn_client"`).
#[derive(Debug, Default)]
pub struct TurnClientObs {
    obs_id: Option<String>,
    guard: Option<NodeGuard<TurnClientNode>>,
}

impl TurnClientObs {
    pub const fn noop() -> Self {
        Self {
            obs_id: None,
            guard: None,
        }
    }

    pub fn register(hub: &ObservabilityHub, server_addr: SocketAddr) -> Self {
        let obs_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        labels.insert("server".to_owned(), server_addr.to_string());
        let guard = hub.register(
            &obs_id,
            labels,
            TurnClientNode::new(server_addr.to_string()),
        );
        Self {
            obs_id: Some(obs_id),
            guard: Some(guard),
        }
    }

    #[inline]
    pub fn on_tx_bytes(&self, len: usize) {
        if let Some(ref g) = self.guard {
            g.tx_bytes.add(len as u64);
        }
    }

    #[inline]
    pub fn on_rx_bytes(&self, len: usize) {
        if let Some(ref g) = self.guard {
            g.rx_bytes.add(len as u64);
        }
    }

    pub fn on_event(&self, _now: Instant, engine: &TurnClientEngine, event: &TurnClientEvent) {
        let Some(ref g) = self.guard else {
            return;
        };
        let state_label = match engine.state() {
            TurnClientState::Idle => "idle",
            TurnClientState::Allocating => "allocating",
            TurnClientState::Active => "active",
            TurnClientState::Refreshing => "refreshing",
            TurnClientState::Deallocating => "deallocating",
            TurnClientState::Closed => "closed",
            TurnClientState::Failed => "failed",
        };
        g.state.set(state_label.to_owned());
        if let Some(exp) = engine.expiry_at() {
            g.expiry_instant.set(exp);
        }

        match event {
            TurnClientEvent::Allocated {
                relayed_addr,
                mapped_addr,
                rtt,
                ..
            } => {
                g.activate("turn", "client", "turn.client_closed", None);
                g.relayed_addr.set(relayed_addr.to_string());
                if let Some(m) = mapped_addr {
                    g.mapped_addr.set(m.to_string());
                }
                if let Some(d) = rtt {
                    g.stun_rtt.record(*d);
                }
                if let Some(ref id) = self.obs_id {
                    observability::obs_event!(
                        g.events(),
                        Info,
                        "turn",
                        "turn.client_allocated",
                        node = (id).to_string(),
                        relayed_addr = (relayed_addr).to_string(),
                    );
                }
            }
            TurnClientEvent::Refreshed { rtt: Some(d), .. } => {
                g.stun_rtt.record(*d);
            }
            TurnClientEvent::Refreshed { rtt: None, .. } => {}
            TurnClientEvent::ChannelBound { .. } => {
                let mut list: Vec<TurnChannelBindingSnapshot> = engine
                    .bound_channels()
                    .map(|(ch, peer)| TurnChannelBindingSnapshot {
                        channel_number: ch,
                        peer_addr: peer.to_string(),
                    })
                    .collect();
                list.sort_by_key(|b| b.channel_number);
                g.bound_channels.set(list);
            }
            TurnClientEvent::Failed { error }
            | TurnClientEvent::ConnectFailed { error, .. }
            | TurnClientEvent::PermissionFailed { error, .. } => {
                if let Some(ref id) = self.obs_id {
                    observability::obs_event!(
                        g.events(),
                        Warn,
                        "turn",
                        "turn.client_failed",
                        node = (id).to_string(),
                        reason = DiagnosticReport::capture(error)
                            .with_fallback(error.diagnostic_or("turn.failure"))
                            .to_string(),
                    );
                }
            }
            _ => {}
        }
    }

    pub fn close(&mut self, reason: &str) {
        if let Some(guard) = self.guard.take() {
            guard.close_with(reason);
        }
    }
}
