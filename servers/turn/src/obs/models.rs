use serde::{Deserialize, Serialize};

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
