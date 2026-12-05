//! RTSP 1.0/2.0 runtime introspection (`RtspSessionNode`, `KIND = "rtsp_session"`),
//! derived from RFC 2326 / RFC 7826, RFC 4566 (SDP), RFC 6184 (H.264), and RFC 3640 (AAC).

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Instant,
};

use observability::{
    Counter, Introspectable, LatencyStats, LatencyWindow, NodeGuard, ObservabilityHub, StallStats,
    StallTracker, StateCell,
};
use rtp_session::{
    session::RtpSessionInspectHandle,
    snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot},
};
use rtsp_formats::{
    consts::methods::RtspMethod,
    header::{RtspHeader, transport::TransportHeader},
    request::RtspRequest,
    response::RtspResponse,
};
use serde::{Deserialize, Serialize};
use stream_center::stream_source::StreamIdentifier;
use uuid::Uuid;

use crate::{errors::RtspServerResult, middleware::RtspMiddleware};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtspStandardState {
    Init,
    Ready,
    Playing,
    Recording,
    Closed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RtspMethodCountersSnapshot {
    pub options: u64,
    pub describe: u64,
    pub announce: u64,
    pub setup: u64,
    pub play: u64,
    pub record: u64,
    pub teardown: u64,
    pub errors: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum RtspTrackTransportSnapshot {
    Udp {
        #[serde(skip_serializing_if = "Option::is_none")]
        client_rtp_port: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        client_rtcp_port: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_rtp_port: Option<u16>,
        #[serde(skip_serializing_if = "Option::is_none")]
        server_rtcp_port: Option<u16>,
    },
    TcpInterleaved {
        rtp_channel: u8,
        rtcp_channel: u8,
    },
}

impl RtspTrackTransportSnapshot {
    pub fn from_transport_header(th: &TransportHeader) -> Self {
        if th.profile.is_some_and(|p| p.is_tcp()) || th.interleaved.is_some() {
            let (rtp_channel, rtcp_channel) = th.interleaved.unwrap_or((0, 1));
            Self::TcpInterleaved {
                rtp_channel,
                rtcp_channel,
            }
        } else {
            Self::Udp {
                client_rtp_port: th.client_port.map(|(r, _)| r),
                client_rtcp_port: th.client_port.map(|(_, c)| c),
                server_rtp_port: th.server_port.map(|(r, _)| r),
                server_rtcp_port: th.server_port.map(|(_, c)| c),
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "direction", rename_all = "snake_case")]
pub enum RtspTrackDirectionSnapshot {
    Record {
        #[serde(skip_serializing_if = "Option::is_none")]
        rtp: Option<RtpInboundTrackSnapshot>,
        inband_config_updates: u64,
    },
    Play {
        #[serde(skip_serializing_if = "Option::is_none")]
        rtp: Option<RtpOutboundTrackSnapshot>,
        pipeline_latency: LatencyStats,
        delivery_stall: StallStats,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtspTrackSnapshot {
    pub control_uri: String,
    pub media_type: String,
    pub codec: String,
    pub payload_type: u8,
    pub transport: RtspTrackTransportSnapshot,
    pub media: RtspTrackDirectionSnapshot,
}

pub struct RtspTrackObs {
    pub node_key: StateCell<String>,
    pub control_uri: String,
    pub media_type: String,
    pub codec: String,
    pub payload_type: u8,
    pub is_record: bool,
    pub transport: StateCell<RtspTrackTransportSnapshot>,
    pub rtp_handle: RtpSessionInspectHandle,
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
        rtp_handle: RtpSessionInspectHandle,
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
            rtp_handle,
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
    pub fn on_egress_frame_sent(&self, ingested_at: Option<Instant>, is_coded_video: bool) {
        if let Some(t0) = ingested_at {
            self.pipeline_latency
                .record(Instant::now().saturating_duration_since(t0));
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
                rtp: self.rtp_handle.inspect_inbound(now),
                inband_config_updates: self.inband_config_updates.get(),
            }
        } else {
            RtspTrackDirectionSnapshot::Play {
                rtp: self.rtp_handle.inspect_outbound(now),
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtspSessionSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtsp_session_id: Option<String>,
    pub peer_addr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    pub state: RtspStandardState,
    pub methods: RtspMethodCountersSnapshot,
    pub tracks: Vec<RtspTrackSnapshot>,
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

/// Zero-intrusion RTSP signaling middleware updating [`RtspSessionNode`] state machine,
/// method counters, Prometheus metrics, and `obs_event!` timeline.
pub struct RtspObservabilityMiddleware {
    node_key: String,
    obs: Arc<RtspSessionNode>,
}

impl RtspObservabilityMiddleware {
    pub fn new(node_key: String, obs: Arc<RtspSessionNode>) -> Self {
        Self { node_key, obs }
    }
}

impl RtspMiddleware for RtspObservabilityMiddleware {
    fn pre_response(
        &mut self,
        request: &RtspRequest,
        response: RtspResponse,
    ) -> RtspServerResult<RtspResponse> {
        let method = request.method();
        match method {
            RtspMethod::Options => self.obs.options_cnt.inc(),
            RtspMethod::Describe => self.obs.describe_cnt.inc(),
            RtspMethod::Announce => self.obs.announce_cnt.inc(),
            RtspMethod::Setup => self.obs.setup_cnt.inc(),
            RtspMethod::Play => self.obs.play_cnt.inc(),
            RtspMethod::Record => self.obs.record_cnt.inc(),
            RtspMethod::TearDown => self.obs.teardown_cnt.inc(),
            _ => {}
        }

        let status_code: u16 = response.status().into();
        let method_str = method.to_string();
        observability::counter!(
            "yams.rtsp.requests_total",
            "method" => method_str.clone(),
            "status" => status_code.to_string()
        )
        .increment(1);

        if status_code >= 400 {
            self.obs.error_cnt.inc();
            observability::obs_event!(
                warn,
                node = %self.node_key,
                domain = "rtsp",
                kind = "rtsp.error",
                method = %method_str,
                status = status_code as u64,
                uri = %request.uri(),
            );
        } else {
            if let Some(sess_hdr) = response.headers().get_unique(RtspHeader::Session) {
                let clean_id = sess_hdr.split(';').next().unwrap_or(sess_hdr).to_owned();
                self.obs.rtsp_session_id.set(clean_id);
            }
            match method {
                RtspMethod::Setup => self.obs.state.set(RtspStandardState::Ready),
                RtspMethod::Play => self.obs.state.set(RtspStandardState::Playing),
                RtspMethod::Record => self.obs.state.set(RtspStandardState::Recording),
                RtspMethod::TearDown => self.obs.state.set(RtspStandardState::Closed),
                _ => {}
            }
            observability::obs_event!(
                info,
                node = %self.node_key,
                domain = "rtsp",
                kind = "rtsp.method",
                method = %method_str,
                status = status_code as u64,
                uri = %request.uri(),
            );
        }

        Ok(response)
    }
}

/// Per-session domain probe for RTSP sessions, encapsulating [`RtspSessionNode`],
/// [`RtspObservabilityMiddleware`], track registration, and RAII teardown.
#[derive(Debug)]
pub struct RtspSessionObs {
    obs_id: String,
    node: Option<Arc<RtspSessionNode>>,
    guard: Option<NodeGuard<RtspSessionNode>>,
}

impl RtspSessionObs {
    pub fn noop() -> Self {
        Self {
            obs_id: Uuid::now_v7().to_string(),
            node: None,
            guard: None,
        }
    }

    pub fn register(hub: &ObservabilityHub, peer_addr: SocketAddr) -> Self {
        Self::register_with_id(hub, Uuid::now_v7().to_string(), peer_addr)
    }

    pub fn register_with_id(hub: &ObservabilityHub, obs_id: String, peer_addr: SocketAddr) -> Self {
        let mut labels = BTreeMap::new();
        labels.insert("peer".to_owned(), peer_addr.to_string());
        let guard = hub.register(&obs_id, labels, RtspSessionNode::new(peer_addr.to_string()));
        let node = guard.arc();
        observability::gauge!(
            "yams.sessions.active",
            "protocol" => "rtsp",
            "role" => "session"
        )
        .increment(1.0);
        Self {
            obs_id,
            node: Some(node),
            guard: Some(guard),
        }
    }

    #[inline]
    pub fn session_id(&self) -> &str {
        &self.obs_id
    }

    pub fn make_middleware(&self) -> Option<Box<dyn RtspMiddleware + Send>> {
        self.node.as_ref().map(|node| {
            Box::new(RtspObservabilityMiddleware::new(
                self.obs_id.clone(),
                Arc::clone(node),
            )) as Box<dyn RtspMiddleware + Send>
        })
    }

    pub fn on_stream_bound(&self, stream_id: &StreamIdentifier) {
        if let Some(ref node) = self.node {
            node.stream_id.set(format!("{}", stream_id));
        }
    }

    pub fn attach_track(&self, track_obs: Arc<RtspTrackObs>, server_transport: &TransportHeader) {
        track_obs.update_transport(server_transport);
        if let Some(ref node) = self.node {
            track_obs.node_key.set(self.obs_id.clone());
            node.add_track(track_obs);
        }
    }

    pub fn close(&mut self, reason: &str) {
        if let Some(guard) = self.guard.take() {
            if let Some(ref node) = self.node {
                node.state.set(RtspStandardState::Closed);
            }
            observability::gauge!(
                "yams.sessions.active",
                "protocol" => "rtsp",
                "role" => "session"
            )
            .decrement(1.0);
            observability::obs_event!(
                info,
                node = %self.obs_id,
                domain = "rtsp",
                kind = "rtsp.closed",
                reason = %reason,
            );
            guard.close_with(reason);
        }
    }
}
