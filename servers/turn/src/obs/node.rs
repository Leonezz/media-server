use std::{
    collections::HashMap,
    net::IpAddr,
    sync::atomic::{AtomicU64, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use observability::{Counter, Introspectable, RateWindow, StateCell, ThrottledCell};

use crate::{channel_binding::ChannelBinding, permission::Permission};

use super::models::{TurnAllocationSnapshot, TurnChannelBindingSnapshot, TurnSubTablesSnapshot};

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
