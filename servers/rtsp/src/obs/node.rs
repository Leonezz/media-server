use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use observability::{
    Counter, Introspectable, LatencyWindow, StallTracker, StateCell, VideoProgress,
};
use rtp_session::snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot};
use rtsp_formats::header::transport::TransportHeader;
use stream_center::gop::CodedVideoTiming;

use super::models::{
    RtspMethodCountersSnapshot, RtspSessionSnapshot, RtspStandardState, RtspTrackDirectionSnapshot,
    RtspTrackSnapshot, RtspTrackTransportSnapshot, RtspUdpDropReason, RtspUdpDropSample,
    RtspUdpDropStats,
};

pub struct RtspTrackObs {
    pub events: StateCell<observability::EventSink>,
    pub media_type: String,
    pub codec: String,
    pub payload_type: u8,
    pub is_record: bool,
    pub transport: StateCell<RtspTrackTransportSnapshot>,
    pub inbound_rtp: StateCell<RtpInboundTrackSnapshot>,
    pub outbound_rtp: StateCell<RtpOutboundTrackSnapshot>,
    pub inband_config_updates: Counter,
    pub pipeline_latency: LatencyWindow,
    pub delivery_stall: StallTracker,
    pub udp_queue_expired: Counter,
    pub udp_send_timeout: Counter,
    pub udp_short_drops: Counter,
    pub udp_io_drops: Counter,
    pub last_udp_drop: StateCell<RtspUdpDropSample>,
}

impl std::fmt::Debug for RtspTrackObs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspTrackObs")
            .field("media_type", &self.media_type)
            .field("codec", &self.codec)
            .finish()
    }
}

impl RtspTrackObs {
    pub fn new(
        media_type: String,
        codec: String,
        payload_type: u8,
        is_record: bool,
        transport: &TransportHeader,
    ) -> Self {
        Self {
            events: StateCell::new(),
            media_type,
            codec,
            payload_type,
            is_record,
            transport: StateCell::with_initial(RtspTrackTransportSnapshot::from_transport_header(
                transport,
            )),
            inbound_rtp: StateCell::new(),
            outbound_rtp: StateCell::new(),
            inband_config_updates: Counter::new(),
            pipeline_latency: LatencyWindow::new(),
            delivery_stall: StallTracker::new(),
            udp_queue_expired: Counter::new(),
            udp_send_timeout: Counter::new(),
            udp_short_drops: Counter::new(),
            udp_io_drops: Counter::new(),
            last_udp_drop: StateCell::new(),
        }
    }

    pub fn on_udp_drop(
        &self,
        session_id: Option<&str>,
        rtsp_session_id: Option<&str>,
        media_label: &'static str,
        sample: RtspUdpDropSample,
        sampled_count: Option<u64>,
    ) {
        match sample.reason {
            RtspUdpDropReason::QueueExpired => self.udp_queue_expired.inc(),
            RtspUdpDropReason::SendTimeout => self.udp_send_timeout.inc(),
            RtspUdpDropReason::Short => self.udp_short_drops.inc(),
            RtspUdpDropReason::Failed => self.udp_io_drops.inc(),
        }
        self.last_udp_drop.set(sample.clone());
        if let Some(count) = sampled_count
            && let Some(events) = self.events.get_cloned()
        {
            observability::obs_event!(
                events,
                Warn,
                "rtsp",
                "rtsp.udp_dropped",
                session_id = session_id.unwrap_or("-"),
                rtsp_session_id = rtsp_session_id.unwrap_or("-"),
                track_index = sample.track_index,
                media_type = media_label,
                reason = sample.reason.as_str(),
                is_rtcp = sample.is_rtcp,
                ssrc = sample.ssrc,
                seq = sample.sequence_number,
                rtp_ts = sample.rtp_timestamp,
                queue_age_ms = sample.queue_age_ms,
                queue_depth = sample.queue_depth,
                enqueued_depth = sample.enqueued_depth,
                count = count,
            );
        }
    }

    pub fn update_transport(&self, transport: &TransportHeader) {
        self.transport
            .set(RtspTrackTransportSnapshot::from_transport_header(transport));
    }

    #[inline]
    pub fn set_inbound_snapshot(&self, snapshot: RtpInboundTrackSnapshot) {
        self.inbound_rtp.set(snapshot);
    }

    #[inline]
    pub fn set_outbound_snapshot(&self, snapshot: RtpOutboundTrackSnapshot) {
        self.outbound_rtp.set(snapshot);
    }

    #[inline]
    pub fn on_egress_frame_sent(
        &self,
        now: Instant,
        ingested_at: Option<Instant>,
        video: Option<CodedVideoTiming>,
        progress: &mut VideoProgress,
    ) {
        if let Some(t0) = ingested_at {
            self.pipeline_latency
                .record(now.saturating_duration_since(t0));
        }
        if let Some(video) = video {
            progress.observe_at(now, video.dts_ns, video.keyframe, &self.delivery_stall);
        }
    }

    pub fn on_inband_config_updated(&self) {
        self.inband_config_updates.inc();
        if let Some(events) = self.events.get_cloned() {
            observability::obs_event!(
                events,
                Info,
                "rtsp",
                "rtsp.inband_config_updated",
                media_type = self.media_type.to_string()
            );
        }
    }

    pub fn inspect(&self, now: Instant) -> RtspTrackSnapshot {
        let transport = self
            .transport
            .get_cloned()
            .unwrap_or(RtspTrackTransportSnapshot::Udp {
                client_rtp_port: None,
                client_rtcp_port: None,
                server_rtp_port: None,
                server_rtcp_port: None,
            });
        let queue_expired = self.udp_queue_expired.get();
        let send_timeout = self.udp_send_timeout.get();
        let short = self.udp_short_drops.get();
        let failed = self.udp_io_drops.get();
        let udp_drops =
            (queue_expired > 0 || send_timeout > 0 || short > 0 || failed > 0).then(|| {
                RtspUdpDropStats {
                    queue_expired,
                    send_timeout,
                    short,
                    failed,
                    last_drop: self.last_udp_drop.get_cloned(),
                }
            });
        let media = if self.is_record {
            RtspTrackDirectionSnapshot::Record {
                rtp: self.inbound_rtp.get_cloned(),
                inband_config_updates: self.inband_config_updates.get(),
                udp_drops,
            }
        } else {
            RtspTrackDirectionSnapshot::Play {
                rtp: self.outbound_rtp.get_cloned(),
                pipeline_latency: self.pipeline_latency.snapshot(),
                delivery_stall: self.delivery_stall.snapshot_if_started(now),
                udp_drops,
            }
        };

        RtspTrackSnapshot {
            media_type: self.media_type.clone(),
            codec: self.codec.clone(),
            payload_type: self.payload_type,
            transport,
            media,
        }
    }
}

#[derive(Debug)]
pub struct RtspSessionNode {
    pub peer_addr: String,
    pub rtsp_session_id: StateCell<String>,
    pub stream_id: StateCell<String>,
    pub state: StateCell<RtspStandardState>,

    pub options_cnt: Counter,
    pub describe_cnt: Counter,
    pub announce_cnt: Counter,
    pub setup_cnt: Counter,
    pub play_cnt: Counter,
    pub record_cnt: Counter,
    pub teardown_cnt: Counter,
    pub error_cnt: Counter,

    tracks: Mutex<Vec<Arc<RtspTrackObs>>>,
}

impl RtspSessionNode {
    pub fn new(peer_addr: String) -> Self {
        Self {
            peer_addr,
            rtsp_session_id: StateCell::new(),
            stream_id: StateCell::new(),
            state: StateCell::with_initial(RtspStandardState::Init),
            options_cnt: Counter::new(),
            describe_cnt: Counter::new(),
            announce_cnt: Counter::new(),
            setup_cnt: Counter::new(),
            play_cnt: Counter::new(),
            record_cnt: Counter::new(),
            teardown_cnt: Counter::new(),
            error_cnt: Counter::new(),
            tracks: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn reset_presentation(&self) {
        self.rtsp_session_id.clear();
        self.stream_id.clear();
        self.state.set(RtspStandardState::Init);
        if let Ok(mut tracks) = self.tracks.lock() {
            tracks.clear();
        }
    }

    pub fn add_track(&self, track: Arc<RtspTrackObs>) {
        if let Ok(mut guard) = self.tracks.lock() {
            guard.push(track);
        }
    }
}

impl Introspectable for RtspSessionNode {
    const KIND: &'static str = "rtsp_session";
    type Snapshot = RtspSessionSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let tracks = self
            .tracks
            .lock()
            .map(|list| list.iter().map(|t| t.inspect(now)).collect())
            .unwrap_or_default();

        RtspSessionSnapshot {
            rtsp_session_id: self.rtsp_session_id.get_cloned(),
            peer_addr: self.peer_addr.clone(),
            stream_id: self.stream_id.get_cloned(),
            state: self.state.get_cloned().unwrap_or(RtspStandardState::Init),
            methods: RtspMethodCountersSnapshot {
                options: self.options_cnt.get(),
                describe: self.describe_cnt.get(),
                announce: self.announce_cnt.get(),
                setup: self.setup_cnt.get(),
                play: self.play_cnt.get(),
                record: self.record_cnt.get(),
                teardown: self.teardown_cnt.get(),
                errors: self.error_cnt.get(),
            },
            tracks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use observability::ObservabilityHub;

    #[test]
    fn audio_and_unstarted_video_do_not_claim_zero_video_stalls() {
        let hub = ObservabilityHub::with_defaults();
        let session = hub.register_simple("sample", RtspSessionNode::new("peer".into()));
        for (kind, codec) in [("audio", "opus"), ("video", "H264")] {
            session.add_track(Arc::new(RtspTrackObs::new(
                kind.into(),
                codec.into(),
                96,
                false,
                &TransportHeader::default(),
            )));
        }
        let report = hub.get_node(Some("rtsp_session"), "sample", false).unwrap();
        let tracks = report.snapshot["tracks"].as_array().unwrap();
        assert_eq!(tracks.len(), 2);
        for track in tracks {
            assert!(track["media"].get("delivery_stall").is_none());
        }
        let mut progress = VideoProgress::default();
        let now = Instant::now();
        let tracks = session.tracks.lock().unwrap();
        for i in 0..25 {
            let sample = CodedVideoTiming {
                dts_ns: i * 40_000_000,
                keyframe: i == 0,
            };
            tracks[1].on_egress_frame_sent(now, None, Some(sample), &mut progress);
        }
        let media = tracks[1]
            .inspect(now + std::time::Duration::from_millis(900))
            .media;
        let RtspTrackDirectionSnapshot::Play { delivery_stall, .. } = media else {
            unreachable!()
        };
        assert_eq!(delivery_stall.unwrap().current_freeze_ms, 0);
    }
}
