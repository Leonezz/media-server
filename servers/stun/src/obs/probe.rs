use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};

use observability::{NodeGuard, ObservabilityHub};
use uuid::Uuid;

use crate::engine::{StunDiscardReason, StunErrorKind};

use super::node::StunServerNode;

#[derive(Debug, Clone, Default)]
pub struct StunServerObs {
    transport_label: &'static str,
    node: Option<Arc<StunServerNode>>,
}

#[derive(Debug)]
pub struct StunServerGuard {
    obs_id: String,
    listen_addr: SocketAddr,
    guard: NodeGuard<StunServerNode>,
}

impl StunServerGuard {
    pub fn close(self, reason: &str) {
        observability::obs_event!(
            info,
            node = %self.obs_id,
            domain = "stun",
            kind = "stun.server_stopped",
            listen = %self.listen_addr,
            reason = %reason,
        );
        self.guard.close_with(reason);
    }
}

impl StunServerObs {
    pub const fn noop(transport_label: &'static str) -> Self {
        Self {
            transport_label,
            node: None,
        }
    }

    pub fn register(
        hub: &ObservabilityHub,
        listen_addr: SocketAddr,
        transport_label: &'static str,
    ) -> (Self, StunServerGuard) {
        let obs_id = Uuid::now_v7().to_string();
        let mut labels = BTreeMap::new();
        labels.insert("listen".to_owned(), listen_addr.to_string());
        labels.insert("transport".to_owned(), transport_label.to_owned());

        let guard = hub.register(
            &obs_id,
            labels,
            StunServerNode::new(listen_addr.to_string(), transport_label.to_owned()),
        );
        let node = guard.arc();

        observability::obs_event!(
            info,
            node = %obs_id,
            domain = "stun",
            kind = "stun.server_started",
            listen = %listen_addr,
            transport = %transport_label,
        );

        (
            Self {
                transport_label,
                node: Some(node),
            },
            StunServerGuard {
                obs_id,
                listen_addr,
                guard,
            },
        )
    }

    #[inline]
    pub fn on_rx_bytes(&self, len: usize) {
        if let Some(ref n) = self.node {
            n.rx_bytes.add(len as u64);
        }
    }

    #[inline]
    pub fn on_reply(&self, tx_len: usize, error: Option<StunErrorKind>) {
        if let Some(ref n) = self.node {
            n.tx_bytes.add(tx_len as u64);
            match error {
                None => n.binding_ok.inc(),
                Some(StunErrorKind::BadRequest400) => n.err_400.inc(),
                Some(StunErrorKind::Unauthenticated401) => n.err_401.inc(),
                Some(StunErrorKind::Forbidden403) => n.err_403.inc(),
                Some(StunErrorKind::UnknownAttribute420) => n.err_420.inc(),
                Some(StunErrorKind::StaleNonce438) => n.err_438.inc(),
            }
        }
        let outcome = match error {
            None => "ok",
            Some(StunErrorKind::BadRequest400) => "400",
            Some(StunErrorKind::Unauthenticated401) => "401",
            Some(StunErrorKind::Forbidden403) => "403",
            Some(StunErrorKind::UnknownAttribute420) => "420",
            Some(StunErrorKind::StaleNonce438) => "438",
        };
        observability::counter!(
            "yams.stun.requests_total",
            "transport" => self.transport_label,
            "outcome" => outcome
        )
        .increment(1);
    }

    #[inline]
    pub fn on_discard(&self, reason: StunDiscardReason) {
        if let Some(ref n) = self.node {
            match reason {
                StunDiscardReason::BadFingerprint => n.dropped_bad_fingerprint.inc(),
                StunDiscardReason::Malformed => n.dropped_malformed.inc(),
                StunDiscardReason::NonRequest => n.dropped_non_request.inc(),
            }
        }
        let outcome = match reason {
            StunDiscardReason::BadFingerprint => "drop_fingerprint",
            StunDiscardReason::Malformed => "drop_malformed",
            StunDiscardReason::NonRequest => "drop_non_request",
        };
        observability::counter!(
            "yams.stun.requests_total",
            "transport" => self.transport_label,
            "outcome" => outcome
        )
        .increment(1);
    }
}
