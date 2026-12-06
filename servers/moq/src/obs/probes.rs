use std::{
    collections::BTreeMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

use observability::{NodeGuard, ObservabilityHub};
use quinn_proto::ConnectionStats;

use crate::engine::underlay_engine::MoqUnderlayKind;

use super::{
    models::{MoqControlSnapshot, MoqSessionRole, MoqTrackSnapshot, MoqTransportSnapshot},
    node::MoqSessionNode,
};

const STATS_THROTTLE: Duration = Duration::from_millis(250);
const STALL_THRESHOLD_MS: u64 = 250;

pub struct MoqSessionObs {
    session_id: String,
    guard: NodeGuard<MoqSessionNode>,
    created_at: Instant,
    last_stats_sample: Instant,
    underlay: MoqUnderlayKind,
    alpn: String,
    negotiated_version: String,
    peer_addr: String,
    path: Option<String>,
    peer_impl: Option<String>,
    setup_ms: Option<f64>,
    current_role: MoqSessionRole,
}

impl MoqSessionObs {
    pub fn register(
        hub: &ObservabilityHub,
        session_id: String,
        underlay: MoqUnderlayKind,
        alpn: String,
        negotiated_version: String,
        peer_addr: SocketAddr,
    ) -> Self {
        let now = Instant::now();
        let peer_str = peer_addr.to_string();
        let mut labels = BTreeMap::new();
        labels.insert("underlay".to_owned(), underlay.as_str().to_owned());
        labels.insert("peer".to_owned(), peer_str.clone());

        let guard = hub.register(
            &session_id,
            labels,
            MoqSessionNode::new(
                underlay,
                alpn.clone(),
                negotiated_version.clone(),
                peer_str.clone(),
            ),
        );

        metrics::gauge!("yams_moq_active_sessions").increment(1.0);
        observability::obs_event!(
            info,
            node = %session_id,
            domain = "moq",
            kind = "session.accepted",
            underlay = %underlay.as_str(),
            alpn = %alpn,
            peer = %peer_str,
        );

        Self {
            session_id,
            guard,
            created_at: now,
            last_stats_sample: now - STATS_THROTTLE,
            underlay,
            alpn,
            negotiated_version,
            peer_addr: peer_str,
            path: None,
            peer_impl: None,
            setup_ms: None,
            current_role: MoqSessionRole::Connecting,
        }
    }

    pub fn on_setup_completed(
        &mut self,
        now: Instant,
        version: String,
        path: Option<String>,
        peer_impl: Option<String>,
    ) {
        let elapsed_ms = (now.saturating_duration_since(self.created_at).as_secs_f64() * 10_000.0)
            .round()
            / 10.0;
        self.negotiated_version = version;
        self.path = path;
        self.peer_impl = peer_impl;
        self.setup_ms = Some(elapsed_ms);
        observability::obs_event!(
            info,
            node = %self.session_id,
            domain = "moq",
            kind = "session.setup_ok",
            setup_ms = elapsed_ms,
            version = %self.negotiated_version,
        );
    }

    pub fn on_stream_bound(&mut self, role: MoqSessionRole, stream_key: &str) {
        let merged = match (self.current_role, role) {
            (MoqSessionRole::Connecting, r) => r,
            (MoqSessionRole::Publish, MoqSessionRole::Play)
            | (MoqSessionRole::Play, MoqSessionRole::Publish)
            | (MoqSessionRole::Bidirectional, _) => MoqSessionRole::Bidirectional,
            (_, r) => r,
        };
        self.current_role = merged;
        self.guard.role.set(merged);
        self.guard.stream_id.set(stream_key.to_owned());

        observability::obs_event!(
            info,
            node = %self.session_id,
            stream = %stream_key,
            domain = "moq",
            kind = "session.stream_bound",
            role = %merged.as_str(),
        );
    }

    pub fn on_media_bytes(&self, now: Instant, bytes: usize, ingested_at: Option<Instant>) {
        self.guard.bytes_rate.add_at(bytes as u64, now);
        self.guard.delivery_stall.beat_at(now, STALL_THRESHOLD_MS);
        if let Some(ing) = ingested_at {
            self.guard
                .pipeline_latency
                .record(now.saturating_duration_since(ing));
        }
        metrics::counter!("yams_moq_media_bytes_total").increment(bytes as u64);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sample_quic_and_tracks(
        &mut self,
        now: Instant,
        force: bool,
        rtt: Duration,
        stats: &ConnectionStats,
        requests_rx: u64,
        requests_tx: u64,
        active_subs: usize,
        active_pubs: usize,
        namespaces: &[String],
        groups_reset_dropped: u64,
        tracks: &[MoqTrackSnapshot],
    ) {
        if !force && now.saturating_duration_since(self.last_stats_sample) < STATS_THROTTLE {
            return;
        }
        self.last_stats_sample = now;

        self.guard.transport.set(MoqTransportSnapshot {
            underlay: self.underlay,
            alpn: self.alpn.clone(),
            negotiated_version: self.negotiated_version.clone(),
            peer_addr: self.peer_addr.clone(),
            path: self.path.clone(),
            peer_implementation: self.peer_impl.clone(),
            rtt_ms: (rtt.as_secs_f64() * 10_000.0).round() / 10.0,
            cwnd_bytes: stats.path.cwnd,
            lost_packets: stats.path.lost_packets,
            sent_packets: stats.path.sent_packets,
            congestion_events: stats.path.congestion_events,
            udp_rx_bytes: stats.udp_rx.bytes,
            udp_tx_bytes: stats.udp_tx.bytes,
        });

        self.guard.control.set(MoqControlSnapshot {
            setup_completed: self.setup_ms.is_some(),
            setup_ms: self.setup_ms,
            requests_rx,
            requests_tx,
            active_subscriptions: active_subs,
            active_publications: active_pubs,
            announced_namespaces: namespaces.to_vec(),
            groups_reset_dropped,
        });

        let throttle = if force {
            Duration::ZERO
        } else {
            STATS_THROTTLE
        };
        self.guard
            .tracks
            .sample_at(now, throttle, || tracks.to_vec());
    }

    pub fn close(self, reason: &str) {
        metrics::gauge!("yams_moq_active_sessions").decrement(1.0);
        observability::obs_event!(
            info,
            node = %self.session_id,
            domain = "moq",
            kind = "session.closed",
            reason = %reason,
        );
        self.guard.close_with(reason);
    }
}
