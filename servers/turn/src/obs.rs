//! TURN Allocation runtime introspection (`TurnAllocationNode`, `KIND = "turn_allocation"`),
//! derived from RFC 8656 (Allocations, Permissions, ChannelBindings, Send/Data Indications, ChannelData).

use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use observability::{
    Counter, Introspectable, NodeGuard, ObservabilityHub, RateWindow, StateCell, ThrottledCell,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{channel_binding::ChannelBinding, five_tuple::FiveTuple, permission::Permission};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnChannelBindingSnapshot {
    pub channel_number: u16,
    pub peer_addr: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnSubTablesSnapshot {
    pub permitted_peer_ips: Vec<String>,
    pub channel_bindings: Vec<TurnChannelBindingSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnAllocationSnapshot {
    pub five_tuple: String,
    pub relayed_addr: String,
    pub username: String,
    pub expiry_epoch_ms: u64,
    pub lifetime_remaining_s: f64,
    pub sub_tables: TurnSubTablesSnapshot,
    pub client_to_peer_send_kbps: f64,
    pub client_to_peer_channel_kbps: f64,
    pub client_to_peer_total_bytes: u64,
    pub peer_to_client_kbps: f64,
    pub peer_to_client_total_bytes: u64,
    pub dropped_unauthorized_peer: u64,
}

#[derive(Debug)]
pub struct TurnAllocationNode {
    pub five_tuple: String,
    pub relayed_addr: String,
    pub username: String,
    pub expiry_epoch_ms: AtomicU64,
    pub expiry_instant: StateCell<Instant>,
    pub sub_tables: ThrottledCell<TurnSubTablesSnapshot>,
    pub client_to_peer_send_bytes: RateWindow,
    pub client_to_peer_channel_bytes: RateWindow,
    pub peer_to_client_bytes: RateWindow,
    pub dropped_unauthorized_peer: Counter,
}

fn compute_expiry_epoch_ms(expiry: Instant) -> u64 {
    let now_inst = Instant::now();
    let remaining = expiry.saturating_duration_since(now_inst);
    let target = SystemTime::now()
        .checked_add(remaining)
        .unwrap_or(SystemTime::now());
    target
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl TurnAllocationNode {
    pub fn new(
        five_tuple: String,
        relayed_addr: String,
        username: String,
        initial_expiry: Instant,
    ) -> Self {
        Self {
            five_tuple,
            relayed_addr,
            username,
            expiry_epoch_ms: AtomicU64::new(compute_expiry_epoch_ms(initial_expiry)),
            expiry_instant: StateCell::with_initial(initial_expiry),
            sub_tables: ThrottledCell::new(),
            client_to_peer_send_bytes: RateWindow::new(),
            client_to_peer_channel_bytes: RateWindow::new(),
            peer_to_client_bytes: RateWindow::new(),
            dropped_unauthorized_peer: Counter::new(),
        }
    }

    pub fn set_expiry(&self, new_expiry: Instant) {
        self.expiry_instant.set(new_expiry);
        self.expiry_epoch_ms
            .store(compute_expiry_epoch_ms(new_expiry), Ordering::Relaxed);
    }

    pub fn sync_sub_tables(
        &self,
        permissions: &HashMap<IpAddr, Permission>,
        channel_bindings: &HashMap<u16, ChannelBinding>,
    ) {
        let mut permitted_peer_ips: Vec<String> = permissions
            .values()
            .filter(|p| !p.expired())
            .map(|p| p.peer_ip().to_string())
            .collect();
        permitted_peer_ips.sort();

        let mut bindings: Vec<TurnChannelBindingSnapshot> = channel_bindings
            .values()
            .filter(|b| !b.expired())
            .map(|b| TurnChannelBindingSnapshot {
                channel_number: b.channel_number(),
                peer_addr: b.peer().to_string(),
            })
            .collect();
        bindings.sort_by_key(|b| b.channel_number);

        self.sub_tables.set(TurnSubTablesSnapshot {
            permitted_peer_ips,
            channel_bindings: bindings,
        });
    }
}

impl Introspectable for TurnAllocationNode {
    const KIND: &'static str = "turn_allocation";
    type Snapshot = TurnAllocationSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let lifetime_remaining_s = self
            .expiry_instant
            .get_cloned()
            .map(|exp| exp.saturating_duration_since(now).as_secs_f64())
            .unwrap_or(0.0);

        let send_stats = self.client_to_peer_send_bytes.snapshot(now);
        let ch_stats = self.client_to_peer_channel_bytes.snapshot(now);
        let p2c_stats = self.peer_to_client_bytes.snapshot(now);

        TurnAllocationSnapshot {
            five_tuple: self.five_tuple.clone(),
            relayed_addr: self.relayed_addr.clone(),
            username: self.username.clone(),
            expiry_epoch_ms: self.expiry_epoch_ms.load(Ordering::Relaxed),
            lifetime_remaining_s,
            sub_tables: self.sub_tables.get_cloned().unwrap_or_default(),
            client_to_peer_send_kbps: send_stats.kbps(),
            client_to_peer_channel_kbps: ch_stats.kbps(),
            client_to_peer_total_bytes: send_stats.total.saturating_add(ch_stats.total),
            peer_to_client_kbps: p2c_stats.kbps(),
            peer_to_client_total_bytes: p2c_stats.total,
            dropped_unauthorized_peer: self.dropped_unauthorized_peer.get(),
        }
    }
}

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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn turn_allocation_node_snapshot_projects_lifetime_and_sub_tables() {
        let now = Instant::now();
        let expiry = now + Duration::from_secs(600);
        let node = TurnAllocationNode::new(
            "local(127.0.0.1:3478) <--UDP--> remote(127.0.0.1:50000)".to_owned(),
            "127.0.0.1:49152".to_owned(),
            "alice".to_owned(),
            expiry,
        );
        node.client_to_peer_send_bytes.add_at(1500, now);
        node.client_to_peer_channel_bytes.add_at(2500, now);
        node.peer_to_client_bytes.add_at(3000, now);
        node.dropped_unauthorized_peer.inc();

        let mut perms = HashMap::new();
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        perms.insert(ip, Permission::new(ip, now + Duration::from_secs(300)));
        let mut chans = HashMap::new();
        chans.insert(
            0x4000,
            ChannelBinding::new(
                0x4000,
                "192.0.2.10:9000".parse().unwrap(),
                now + Duration::from_secs(600),
            ),
        );
        node.sync_sub_tables(&perms, &chans);

        let snap = node.inspect(now + Duration::from_secs(1));
        assert_eq!(snap.username, "alice");
        assert!(snap.lifetime_remaining_s > 590.0 && snap.lifetime_remaining_s <= 600.0);
        assert_eq!(snap.client_to_peer_total_bytes, 4000);
        assert_eq!(snap.peer_to_client_total_bytes, 3000);
        assert_eq!(snap.dropped_unauthorized_peer, 1);
        assert_eq!(snap.sub_tables.permitted_peer_ips, vec!["192.0.2.10"]);
        assert_eq!(snap.sub_tables.channel_bindings.len(), 1);
        assert_eq!(snap.sub_tables.channel_bindings[0].channel_number, 0x4000);
    }
}
