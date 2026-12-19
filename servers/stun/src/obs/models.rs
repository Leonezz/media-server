use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StunServerSnapshot {
    pub listen_addr: String,
    pub transport: String,
    pub rx_kbps: f64,
    pub tx_kbps: f64,
    pub rx_total_bytes: u64,
    pub tx_total_bytes: u64,
    pub binding_ok: u64,
    pub err_400: u64,
    pub err_401: u64,
    pub err_403: u64,
    pub err_420: u64,
    pub err_438: u64,
    pub dropped_bad_fingerprint: u64,
    pub dropped_malformed: u64,
    pub dropped_non_request: u64,
    pub lookup_timeout: u64,
    pub lookup_unavailable: u64,
    pub rejection_failed: u64,
}
