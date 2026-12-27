use std::{
    collections::BTreeMap,
    net::SocketAddr,
    time::{Duration, Instant},
};

use moq_quinn_proto::ConnectionStats;
use observability::{NodeGuard, ObservabilityHub, VideoProgress};
use stream_center::gop::CodedVideoTiming;

use crate::engine::underlay_engine::MoqUnderlayKind;

use super::{
    models::{MoqControlSnapshot, MoqSessionRole, MoqTrackSnapshot, MoqTransportSnapshot},
    node::MoqSessionNode,
};

const STATS_THROTTLE: Duration = Duration::from_millis(250);

pub struct MoqSessionObs {
    session_id: String,
    guard: NodeGuard<MoqSessionNode>,
    created_at: Instant,
    last_stats_sample: Instant,
    underlay: MoqUnderlayKind,
    alpn: String,
    negotiated_version: String,
    peer_addr: String,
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

        observability::obs_event!(
            guard.events(),
            Info,
            "moq",
            "session.accepted",
            node = (session_id).to_string(),
            underlay = (underlay.as_str()).to_string(),
            alpn = (alpn).to_string(),
            peer = (peer_str).to_string(),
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
            setup_ms: None,
            current_role: MoqSessionRole::Connecting,
        }
    }

    pub fn on_setup_completed(&mut self, now: Instant, version: String) {
        let elapsed_ms = (now.saturating_duration_since(self.created_at).as_secs_f64() * 10_000.0)
            .round()
            / 10.0;
        self.negotiated_version = version;
        self.guard
            .activate("moq", "session", "session.closed", None);
        self.setup_ms = Some(elapsed_ms);
        observability::obs_event!(
            self.guard.events(),
            Info,
            "moq",
            "session.setup_ok",
            node = (self.session_id).to_string(),
            setup_ms = elapsed_ms,
            version = (self.negotiated_version).to_string(),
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
            self.guard.events(),
            Info,
            "moq",
            "session.stream_bound",
            node = (self.session_id).to_string(),
            stream = (stream_key).to_string(),
            role = (merged.as_str()).to_string(),
        );
    }

    pub fn on_media_received(&self, now: Instant, bytes: usize) {
        self.guard.rx_rate.add_at(bytes as u64, now);
        observability::counter!("yams_moq_media_bytes_total","direction"=>"rx")
            .increment(bytes as u64);
    }
    pub fn on_media_sent(
        &self,
        now: Instant,
        bytes: usize,
        ingested_at: Option<Instant>,
        video: Option<CodedVideoTiming>,
        progress: &mut VideoProgress,
    ) {
        self.guard.tx_rate.add_at(bytes as u64, now);
        if let Some(video) = video {
            progress.observe_at(
                now,
                video.dts_ns,
                video.keyframe,
                &self.guard.delivery_stall,
            );
        }
        if let Some(ing) = ingested_at {
            self.guard
                .pipeline_latency
                .record(now.saturating_duration_since(ing));
        }
        observability::counter!("yams_moq_media_bytes_total","direction"=>"tx")
            .increment(bytes as u64);
    }

    pub fn should_sample(&self, now: Instant, force: bool) -> bool {
        self.guard.events().enabled()
            && (force || now.saturating_duration_since(self.last_stats_sample) >= STATS_THROTTLE)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sample_quic_and_tracks(
        &mut self,
        now: Instant,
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
        self.last_stats_sample = now;

        self.guard.transport.set(MoqTransportSnapshot {
            underlay: self.underlay,
            alpn: self.alpn.clone(),
            negotiated_version: self.negotiated_version.clone(),
            peer_addr: self.peer_addr.clone(),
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

        self.guard.tracks.set(tracks.to_vec());
    }

    pub fn close(self, reason: &str) {
        self.guard.close_with(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_audio_object_is_not_video_progress() {
        let hub = ObservabilityHub::with_defaults();
        let obs = MoqSessionObs::register(
            &hub,
            "audio".into(),
            MoqUnderlayKind::WebTransport,
            "h3".into(),
            "test".into(),
            "127.0.0.1:9000".parse().unwrap(),
        );
        let mut progress = VideoProgress::default();
        let now = Instant::now();
        obs.on_media_sent(now, 80, None, None, &mut progress);
        let report = hub.get_node(Some("moq_session"), "audio", false).unwrap();
        assert!(report.snapshot.get("delivery_stall").is_none());
        for i in 0..2 {
            let sample = CodedVideoTiming {
                dts_ns: i * 40_000_000,
                keyframe: i == 0,
            };
            obs.on_media_sent(now, 50, None, Some(sample), &mut progress);
        }
        let report = hub.get_node(Some("moq_session"), "audio", false).unwrap();
        assert_eq!(report.snapshot["delivery_stall"]["stall_count"], 0);
    }
}
