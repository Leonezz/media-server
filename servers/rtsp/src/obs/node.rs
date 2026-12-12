use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use observability::{Counter, Introspectable, LatencyWindow, StallTracker, StateCell};
use rtp_session::snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot};
use rtsp_formats::header::transport::TransportHeader;

use super::models::{
    RtspMethodCountersSnapshot, RtspSessionSnapshot, RtspStandardState, RtspTrackDirectionSnapshot,
    RtspTrackSnapshot, RtspTrackTransportSnapshot,
};

pub struct RtspTrackObs {
    pub node_key: StateCell<String>,
    pub control_uri: String,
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
}

impl std::fmt::Debug for RtspTrackObs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspTrackObs")
            .field("control_uri", &self.control_uri)
            .field("codec", &self.codec)
            .finish()
    }
}

impl RtspTrackObs {
    pub fn new(
        control_uri: String,
        media_type: String,
        codec: String,
        payload_type: u8,
        is_record: bool,
        transport: &TransportHeader,
    ) -> Self {
        Self {
            node_key: StateCell::new(),
            control_uri,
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
        is_coded_video: bool,
    ) {
        if let Some(t0) = ingested_at {
            self.pipeline_latency
                .record(now.saturating_duration_since(t0));
        }
        if is_coded_video {
            self.delivery_stall.beat(250);
        }
    }

    pub fn on_inband_config_updated(&self) {
        self.inband_config_updates.inc();
        if let Some(node_key) = self.node_key.get_cloned() {
            observability::obs_event!(
                info,
                node = %node_key,
                domain = "rtsp",
                kind = "rtsp.inband_config_updated",
                control_uri = %self.control_uri,
            );
        } else {
            observability::obs_event!(
                info,
                domain = "rtsp",
                kind = "rtsp.inband_config_updated",
                control_uri = %self.control_uri,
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
        let media = if self.is_record {
            RtspTrackDirectionSnapshot::Record {
                rtp: self.inbound_rtp.get_cloned(),
                inband_config_updates: self.inband_config_updates.get(),
            }
        } else {
            RtspTrackDirectionSnapshot::Play {
                rtp: self.outbound_rtp.get_cloned(),
                pipeline_latency: self.pipeline_latency.snapshot(),
                delivery_stall: self.delivery_stall.snapshot(now),
            }
        };

        RtspTrackSnapshot {
            control_uri: self.control_uri.clone(),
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
