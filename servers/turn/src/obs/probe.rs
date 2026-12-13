use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use observability::{NodeGuard, ObservabilityHub};
use uuid::Uuid;

use crate::{channel_binding::ChannelBinding, five_tuple::FiveTuple, permission::Permission};

use super::node::TurnAllocationNode;

/// Cloneable runtime probe attached to [`crate::allocation::Allocation`] and its relay tasks.
#[derive(Debug, Clone, Default)]
pub struct TurnAllocationObs {
    events: observability::EventSink,
    obs_id: Option<String>,
    node: Option<Arc<TurnAllocationNode>>,
}

/// Lifecycle RAII guard held by the spawned TURN allocation runner task.
#[derive(Debug)]
pub struct TurnAllocationGuard {
    guard: NodeGuard<TurnAllocationNode>,
}

impl TurnAllocationGuard {
    pub fn close(self, reason: &str) {
        self.guard.close_with(reason);
    }
}

impl TurnAllocationObs {
    pub fn noop() -> Self {
        Self {
            obs_id: None,
            events: Default::default(),
            node: None,
        }
    }

    pub fn register(
        hub: &ObservabilityHub,
        remote_addr: SocketAddr,
        relay_addr: SocketAddr,
        five_tuple: &FiveTuple,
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
                initial_expiry,
            ),
        );
        let node = guard.arc();

        guard.activate("turn", "allocation", "turn.closed", None);
        observability::obs_event!(
            guard.events(),
            Info,
            "turn",
            "turn.allocated",
            node = (obs_id).to_string(),
            relayed_addr = (relay_addr).to_string(),
            peer = (remote_addr).to_string(),
        );

        let probe = Self {
            events: guard.events(),
            obs_id: Some(obs_id),
            node: Some(node),
        };
        let lifecycle = TurnAllocationGuard { guard };
        (probe, lifecycle)
    }

    pub fn on_unauthorized_peer(&self, peer: SocketAddr) {
        if let Some(ref node) = self.node {
            node.dropped_unauthorized_peer.inc();
        }
        if let Some(ref node_key) = self.obs_id {
            observability::obs_event!(
                self.events,
                Warn,
                "turn",
                "turn.unauthorized_peer_dropped",
                node = (node_key).to_string(),
                peer = (peer).to_string(),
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
                self.events,
                Info,
                "turn",
                "turn.refreshed",
                node = (node_key).to_string(),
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
                self.events,
                Info,
                "turn",
                "turn.channel_bound",
                node = (node_key).to_string(),
                channel_number = channel_number as u64,
                peer = (peer_addr).to_string(),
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
                self.events,
                Info,
                "turn",
                "turn.permission_created",
                node = (node_key).to_string(),
                peers = (peer_ips_csv).to_string(),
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
