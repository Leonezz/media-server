use std::time::Instant;

use observability::{Counter, Introspectable, RateWindow};

use super::models::StunServerSnapshot;

#[derive(Debug)]
pub struct StunServerNode {
    pub listen_addr: String,
    pub transport: String,
    pub rx_bytes: RateWindow,
    pub tx_bytes: RateWindow,
    pub binding_ok: Counter,
    pub err_400: Counter,
    pub err_401: Counter,
    pub err_403: Counter,
    pub err_420: Counter,
    pub err_438: Counter,
    pub dropped_bad_fingerprint: Counter,
    pub dropped_malformed: Counter,
    pub dropped_non_request: Counter,
    pub lookup_timeout: Counter,
    pub lookup_unavailable: Counter,
    pub rejection_failed: Counter,
}

impl StunServerNode {
    pub fn new(listen_addr: String, transport: String) -> Self {
        Self {
            listen_addr,
            transport,
            rx_bytes: RateWindow::new(),
            tx_bytes: RateWindow::new(),
            binding_ok: Counter::new(),
            err_400: Counter::new(),
            err_401: Counter::new(),
            err_403: Counter::new(),
            err_420: Counter::new(),
            err_438: Counter::new(),
            dropped_bad_fingerprint: Counter::new(),
            dropped_malformed: Counter::new(),
            dropped_non_request: Counter::new(),
            lookup_timeout: Counter::new(),
            lookup_unavailable: Counter::new(),
            rejection_failed: Counter::new(),
        }
    }
}

impl Introspectable for StunServerNode {
    const KIND: &'static str = "stun_server";
    type Snapshot = StunServerSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let rx = self.rx_bytes.snapshot(now);
        let tx = self.tx_bytes.snapshot(now);
        StunServerSnapshot {
            listen_addr: self.listen_addr.clone(),
            transport: self.transport.clone(),
            rx_kbps: rx.kbps(),
            tx_kbps: tx.kbps(),
            rx_total_bytes: rx.total,
            tx_total_bytes: tx.total,
            binding_ok: self.binding_ok.get(),
            err_400: self.err_400.get(),
            err_401: self.err_401.get(),
            err_403: self.err_403.get(),
            err_420: self.err_420.get(),
            err_438: self.err_438.get(),
            dropped_bad_fingerprint: self.dropped_bad_fingerprint.get(),
            dropped_malformed: self.dropped_malformed.get(),
            dropped_non_request: self.dropped_non_request.get(),
            lookup_timeout: self.lookup_timeout.get(),
            lookup_unavailable: self.lookup_unavailable.get(),
            rejection_failed: self.rejection_failed.get(),
        }
    }
}
