use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use observability::{NodeGuard, ObservabilityHub};
use uuid::Uuid;

use crate::{
    channel_binding::ChannelBinding,
    client_engine::{TurnClientEngine, TurnClientEvent},
    five_tuple::FiveTuple,
    permission::Permission,
};

use super::{
    models::TurnChannelBindingSnapshot,
    node::{TurnAllocationNode, TurnClientNode},
};

/// Cloneable runtime probe attached to [`crate::allocation::Allocation`] and its relay tasks.
#[derive(Debug, Clone, Default)]
pub struct TurnAllocationObs {
    obs_id: Option<String>,
    node: Option<Arc<TurnAllocationNode>>,
}

/// Lifecycle RAII guard held by the spawned TURN allocation runner task.
#[derive(Debug)]
pub struct TurnAllocationGuard {
    obs_id: String,
    relay_addr: SocketAddr,
    guard: NodeGuard<TurnAllocationNode>,
}

impl TurnAllocationGuard {
    pub fn close(self, reason: &str) {
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "turn",
            "role" => "allocation"
        )
        .decrement(1.0);
        observability::obs_event!(
            info,
            node = %self.obs_id,
            domain = "turn",
            kind = "turn.closed",
            relayed_addr = %self.relay_addr,
            reason = %reason,
        );
        self.guard.close_with(reason);
    }
}

impl TurnAllocationObs {
    pub const fn noop() -> Self {
        Self {
            obs_id: None,
            node: None,
        }
    }

    pub fn register(
        hub: &ObservabilityHub,
        remote_addr: SocketAddr,
        relay_addr: SocketAddr,
        five_tuple: &FiveTuple,
        username: &str,
        initial_expiry: Instant,
    ) -> (Self, TurnAllocationGuard) {
        let obs_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        labels.insert("peer".to_owned(), remote_addr.to_string());
        labels.insert("relay".to_owned(), relay_addr.to_string());
        let guard = hub.register(
            &obs_id,
            labels,
            TurnAllocationNode::new(
                format!("{:?}", five_tuple),
                relay_addr.to_string(),
                username.to_owned(),
                initial_expiry,
            ),
        );
        let node = guard.arc();

        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "turn",
            "role" => "allocation"
        )
        .increment(1.0);
        observability::obs_event!(
            info,
            node = %obs_id,
            domain = "turn",
            kind = "turn.allocated",
            relayed_addr = %relay_addr,
            peer = %remote_addr,
        );

        let probe = Self {
            obs_id: Some(obs_id.clone()),
            node: Some(node),
        };
        let lifecycle = TurnAllocationGuard {
            obs_id,
            relay_addr,
            guard,
        };
        (probe, lifecycle)
    }

    pub fn on_unauthorized_peer(&self, peer: SocketAddr) {
        if let Some(ref node) = self.node {
            node.dropped_unauthorized_peer.inc();
        }
        if let Some(ref node_key) = self.obs_id {
            observability::obs_event!(
                warn,
                node = %node_key,
                domain = "turn",
                kind = "turn.unauthorized_peer_dropped",
                peer = %peer,
            );
        }
    }

    #[inline]
    pub fn on_peer_to_client_bytes(&self, len: usize) {
        if let Some(ref node) = self.node {
            node.peer_to_client_bytes.add(len as u64);
        }
    }

    #[inline]
    pub fn on_client_send_bytes(&self, len: usize) {
        if let Some(ref node) = self.node {
            node.client_to_peer_send_bytes.add(len as u64);
        }
    }

    #[inline]
    pub fn on_client_channel_bytes(&self, len: usize) {
        if let Some(ref node) = self.node {
            node.client_to_peer_channel_bytes.add(len as u64);
        }
    }

    pub fn on_refreshed(&self, new_expiry: Instant, lifetime: Duration) {
        if let Some(ref node) = self.node {
            node.set_expiry(new_expiry);
        }
        if let Some(ref node_key) = self.obs_id {
            observability::obs_event!(
                info,
                node = %node_key,
                domain = "turn",
                kind = "turn.refreshed",
                lifetime_s = lifetime.as_secs(),
            );
        }
    }

    pub fn on_channel_bound(
        &self,
        channel_number: u16,
        peer_addr: SocketAddr,
        perms: &HashMap<IpAddr, Permission>,
        chans: &HashMap<u16, ChannelBinding>,
    ) {
        if let Some(ref node) = self.node {
            node.sync_sub_tables(perms, chans);
        }
        if let Some(ref node_key) = self.obs_id {
            observability::obs_event!(
                info,
                node = %node_key,
                domain = "turn",
                kind = "turn.channel_bound",
                channel_number = channel_number as u64,
                peer = %peer_addr,
            );
        }
    }

    pub fn on_permission_created(
        &self,
        peer_ips_csv: &str,
        perms: &HashMap<IpAddr, Permission>,
        chans: &HashMap<u16, ChannelBinding>,
    ) {
        if let Some(ref node) = self.node {
            node.sync_sub_tables(perms, chans);
        }
        if let Some(ref node_key) = self.obs_id {
            observability::obs_event!(
                info,
                node = %node_key,
                domain = "turn",
                kind = "turn.permission_created",
                peers = %peer_ips_csv,
            );
        }
    }

    pub fn on_sub_tables_pruned(
        &self,
        perms: &HashMap<IpAddr, Permission>,
        chans: &HashMap<u16, ChannelBinding>,
    ) {
        if let Some(ref node) = self.node {
            node.sync_sub_tables(perms, chans);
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

    pub fn register(hub: &ObservabilityHub, server_addr: SocketAddr, username: &str) -> Self {
        let obs_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        labels.insert("server".to_owned(), server_addr.to_string());
        let guard = hub.register(
            &obs_id,
            labels,
            TurnClientNode::new(server_addr.to_string(), username.to_owned()),
        );
        observability::gauge!("yams.turn.client_allocations_active").increment(1.0);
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
            crate::client_engine::TurnClientState::Idle => "idle",
            crate::client_engine::TurnClientState::Allocating => "allocating",
            crate::client_engine::TurnClientState::Active => "active",
            crate::client_engine::TurnClientState::Refreshing => "refreshing",
            crate::client_engine::TurnClientState::Deallocating => "deallocating",
            crate::client_engine::TurnClientState::Closed => "closed",
            crate::client_engine::TurnClientState::Failed => "failed",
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
                g.relayed_addr.set(relayed_addr.to_string());
                if let Some(m) = mapped_addr {
                    g.mapped_addr.set(m.to_string());
                }
                if let Some(d) = rtt {
                    g.stun_rtt.record(*d);
                }
                if let Some(ref id) = self.obs_id {
                    observability::obs_event!(
                        info,
                        node = %id,
                        domain = "turn",
                        kind = "turn.client_allocated",
                        relayed_addr = %relayed_addr,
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
            TurnClientEvent::Failed { reason } => {
                if let Some(ref id) = self.obs_id {
                    observability::obs_event!(
                        warn,
                        node = %id,
                        domain = "turn",
                        kind = "turn.client_failed",
                        reason = %reason,
                    );
                }
            }
            _ => {}
        }
    }

    pub fn close(&mut self, reason: &str) {
        if let Some(guard) = self.guard.take() {
            observability::gauge!("yams.turn.client_allocations_active").decrement(1.0);
            guard.close_with(reason);
        }
    }
}
