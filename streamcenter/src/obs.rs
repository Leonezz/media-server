//! `StreamCenter` runtime introspection model (`StreamNode`, `KIND = "stream"`),
//! derived from ISO/IEC 14496-10 (H.264 SPS/PPS/VUI), ISO/IEC 14496-3 (AAC), and RFC 6716 (Opus).

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::{Duration, Instant},
};

use codec_common::{
    audio::AudioConfig,
    video::{H264VideoConfig, VideoConfig},
};
use observability::{
    Introspectable, NodeGuard, ObservabilityHub, RateWindow, StallStats, StallTracker, StateCell,
    ThrottledCell,
};
use serde::{Deserialize, Serialize};
use utils::traits::dynamic_sized_packet::DynamicSizedBitsPacket;
use uuid::Uuid;

use crate::{
    events::EndpointInfo,
    gop::{GopQueue, MediaFrame},
    metadata::StreamMetadata,
    mix_queue::MixQueue,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier, SubscribeHandler},
};

const OBS_SAMPLE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PublisherEndpointSnapshot {
    pub protocol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriberEndpointSnapshot {
    pub subscribe_id: String,
    pub protocol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
    pub video_frames_sent: u64,
    pub audio_frames_sent: u64,
    pub script_frames_sent: u64,
    pub send_failures: u64,
    pub queue_backlog: usize,
    pub queue_capacity: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_video_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_audio_ms: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamTopologySnapshot {
    pub publisher: PublisherEndpointSnapshot,
    pub subscribers: Vec<SubscriberEndpointSnapshot>,
}

impl StreamTopologySnapshot {
    pub fn build(
        pub_proto: &PublishProtocol,
        pub_ep: &EndpointInfo,
        subs: &HashMap<Uuid, SubscribeHandler>,
    ) -> Self {
        let mut subscribers: Vec<SubscriberEndpointSnapshot> = subs
            .values()
            .map(|h| {
                let cap = h.data_sender.max_capacity();
                let backlog = cap.saturating_sub(h.data_sender.capacity());
                SubscriberEndpointSnapshot {
                    subscribe_id: h.id.to_string(),
                    protocol: play_protocol_label(&h.play_protocol).to_owned(),
                    session_id: h.endpoint.session_id.clone(),
                    peer_addr: h.endpoint.peer_addr.map(|a| a.to_string()),
                    video_frames_sent: h.stat.video_frames_sent,
                    audio_frames_sent: h.stat.audio_frames_sent,
                    script_frames_sent: h.stat.script_frames_sent,
                    send_failures: h.stat.video_frame_send_fail_cnt
                        + h.stat.audio_frame_send_fail_cnt
                        + h.stat.script_frame_send_fail_cnt,
                    queue_backlog: backlog,
                    queue_capacity: cap,
                    first_video_ms: h.stat.first_video_ms,
                    first_audio_ms: h.stat.first_audio_ms,
                }
            })
            .collect();
        subscribers.sort_by(|a, b| a.subscribe_id.cmp(&b.subscribe_id));

        Self {
            publisher: PublisherEndpointSnapshot {
                protocol: publish_protocol_label(pub_proto).to_owned(),
                session_id: pub_ep.session_id.clone(),
                peer_addr: pub_ep.peer_addr.map(|a| a.to_string()),
            },
            subscribers,
        }
    }
}

pub fn publish_protocol_label(p: &PublishProtocol) -> &str {
    match p {
        PublishProtocol::RTMP => "rtmp",
        PublishProtocol::RTSP => "rtsp",
        PublishProtocol::WebRTC => "webrtc",
        PublishProtocol::Custom(s) => s.as_str(),
    }
}

pub fn play_protocol_label(p: &PlayProtocol) -> &str {
    match p {
        PlayProtocol::RTMP => "rtmp",
        PlayProtocol::HTTPFLV => "httpflv",
        PlayProtocol::RTSP => "rtsp",
        PlayProtocol::WebRTC => "webrtc",
        PlayProtocol::Custom(s) => s.as_str(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoConfigSnapshot {
    pub codec: String,
    pub profile_idc: u8,
    pub profile_name: String,
    pub level_idc: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chroma_format: Option<String>,
    pub bit_depth_luma: u8,
    pub width: u64,
    pub height: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps_from_sps: Option<f64>,
    pub sps_bits: usize,
    pub pps_present: bool,
    pub update_count: u64,
}

impl VideoConfigSnapshot {
    pub fn from_video_config(cfg: &VideoConfig, update_count: u64) -> Self {
        match cfg {
            VideoConfig::H264(H264VideoConfig { sps, pps, .. }) => {
                if let Some(sps) = sps {
                    let profile_name = h264_profile_name(sps.profile_idc, sps.constraint_set1_flag);
                    let fps_from_sps = sps
                        .vui_parameters
                        .as_ref()
                        .and_then(|vui| vui.timing_info.as_ref())
                        .and_then(|ti| {
                            if ti.num_units_in_tick > 0 && ti.time_scale > 0 {
                                Some((ti.time_scale as f64) / (2.0 * (ti.num_units_in_tick as f64)))
                            } else {
                                None
                            }
                        });
                    Self {
                        codec: "H264".to_owned(),
                        profile_idc: sps.profile_idc,
                        profile_name: profile_name.to_owned(),
                        level_idc: sps.level_idc,
                        chroma_format: sps.get_chroma_format_idc().map(|c| format!("{c:?}")),
                        bit_depth_luma: (sps.get_bit_depth_luma_minus8().unwrap_or(0) as u8)
                            .saturating_add(8),
                        width: sps.get_video_width(),
                        height: sps.get_video_height(),
                        fps_from_sps,
                        sps_bits: sps.get_packet_bits_count(),
                        pps_present: pps.is_some(),
                        update_count,
                    }
                } else {
                    Self {
                        codec: "H264".to_owned(),
                        profile_idc: 0,
                        profile_name: "Unknown".to_owned(),
                        level_idc: 0,
                        chroma_format: None,
                        bit_depth_luma: 8,
                        width: 0,
                        height: 0,
                        fps_from_sps: None,
                        sps_bits: 0,
                        pps_present: pps.is_some(),
                        update_count,
                    }
                }
            }
        }
    }
}

fn h264_profile_name(profile_idc: u8, constraint_set1: bool) -> &'static str {
    match profile_idc {
        66 if constraint_set1 => "Constrained Baseline",
        66 => "Baseline",
        77 => "Main",
        88 => "Extended",
        100 => "High",
        110 => "High 10",
        122 => "High 4:2:2",
        244 => "High 4:4:4 Predictive",
        _ => "Other",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioConfigSnapshot {
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_depth: u8,
    pub profile: String,
    pub update_count: u64,
}

impl AudioConfigSnapshot {
    pub fn from_audio_config(cfg: &AudioConfig, update_count: u64) -> Self {
        let (sample_rate, channels, bit_depth) = cfg
            .audio_format()
            .map(|f| {
                (
                    f.sample_rate.as_hz(),
                    f.channels.count(),
                    f.sample_format.bit_depth(),
                )
            })
            .unwrap_or((0, 0, 16));
        match cfg {
            AudioConfig::AAC(asc) => Self {
                codec: "AAC".to_owned(),
                sample_rate,
                channels,
                bit_depth,
                profile: format!("{:?}", asc.audio_object_type),
                update_count,
            },
            AudioConfig::Opus(opus) => Self {
                codec: "OPUS".to_owned(),
                sample_rate,
                channels,
                bit_depth,
                profile: format!("Opus(fec={},dtx={})", opus.inband_fec, opus.dtx),
                update_count,
            },
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetadataSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_data_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_data_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_sample_rate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_channels: Option<u8>,
}

impl From<&StreamMetadata> for MetadataSnapshot {
    fn from(m: &StreamMetadata) -> Self {
        Self {
            video_codec: m.video_codec.map(|c| c.get_codec_name().to_owned()),
            audio_codec: m.audio_codec.map(|c| c.get_codec_name().to_owned()),
            width: m.width,
            height: m.height,
            frame_rate: m.frame_rate,
            video_data_rate: m.video_data_rate,
            audio_data_rate: m.audio_data_rate,
            audio_sample_rate: m.audio_sample_rate,
            audio_channels: m.audio_channels,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GopSyncSnapshot {
    pub cached_gops: usize,
    pub buffered_video_frames: usize,
    pub buffered_audio_frames: usize,
    pub current_gop_duration_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_keyframe_ms_ago: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub av_skew_ms: Option<f64>,
    pub mix_queue_len: usize,
    pub mix_queue_peak: usize,
    pub ingest_queue_len: usize,
    pub ingest_queue_capacity: usize,
    pub ingest_queue_peak: usize,
    pub subscriber_queue_max_backlog: usize,
    pub av_sync_adjustments_video: u64,
    pub av_sync_adjustments_audio: u64,
    pub non_keyframe_drops: u64,
    pub keyframe_requests_forwarded: u64,
    pub keyframe_requests_throttled: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamSnapshot {
    pub app: String,
    pub stream_name: String,
    pub video_fps: f64,
    pub video_bitrate_kbps: f64,
    pub video_frames_total: u64,
    pub audio_fps: f64,
    pub audio_bitrate_kbps: f64,
    pub audio_frames_total: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_video_frame_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_keyframe_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_audio_frame_ms: Option<f64>,
    pub ingest_stall: StallStats,
    pub topology: StreamTopologySnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_config: Option<VideoConfigSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_config: Option<AudioConfigSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<MetadataSnapshot>,
    pub gop_and_sync: GopSyncSnapshot,
}

#[derive(Debug)]
pub struct StreamNode {
    pub app: String,
    pub stream_name: String,
    pub video_fps: RateWindow,
    pub video_bytes: RateWindow,
    pub audio_fps: RateWindow,
    pub audio_bytes: RateWindow,
    pub first_video_frame_ms: StateCell<f64>,
    pub first_keyframe_ms: StateCell<f64>,
    pub first_audio_frame_ms: StateCell<f64>,
    pub ingest_stall: StallTracker,
    pub topology: StateCell<StreamTopologySnapshot>,
    pub video_config: StateCell<VideoConfigSnapshot>,
    pub audio_config: StateCell<AudioConfigSnapshot>,
    pub metadata: StateCell<MetadataSnapshot>,
    pub gop_and_sync: ThrottledCell<GopSyncSnapshot>,
}

impl StreamNode {
    pub fn new(app: String, stream_name: String, initial_topology: StreamTopologySnapshot) -> Self {
        Self {
            app,
            stream_name,
            video_fps: RateWindow::new(),
            video_bytes: RateWindow::new(),
            audio_fps: RateWindow::new(),
            audio_bytes: RateWindow::new(),
            first_video_frame_ms: StateCell::new(),
            first_keyframe_ms: StateCell::new(),
            first_audio_frame_ms: StateCell::new(),
            ingest_stall: StallTracker::new(),
            topology: StateCell::with_initial(initial_topology),
            video_config: StateCell::new(),
            audio_config: StateCell::new(),
            metadata: StateCell::new(),
            gop_and_sync: ThrottledCell::new(),
        }
    }
}

impl Introspectable for StreamNode {
    const KIND: &'static str = "stream";
    type Snapshot = StreamSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let v_fps = self.video_fps.snapshot(now);
        let v_bytes = self.video_bytes.snapshot(now);
        let a_fps = self.audio_fps.snapshot(now);
        let a_bytes = self.audio_bytes.snapshot(now);

        StreamSnapshot {
            app: self.app.clone(),
            stream_name: self.stream_name.clone(),
            video_fps: v_fps.per_sec,
            video_bitrate_kbps: v_bytes.kbps(),
            video_frames_total: v_fps.total,
            audio_fps: a_fps.per_sec,
            audio_bitrate_kbps: a_bytes.kbps(),
            audio_frames_total: a_fps.total,
            first_video_frame_ms: self.first_video_frame_ms.get_cloned(),
            first_keyframe_ms: self.first_keyframe_ms.get_cloned(),
            first_audio_frame_ms: self.first_audio_frame_ms.get_cloned(),
            ingest_stall: self.ingest_stall.snapshot(now),
            topology: self.topology.get_cloned().unwrap_or_default(),
            video_config: self.video_config.get_cloned(),
            audio_config: self.audio_config.get_cloned(),
            metadata: self.metadata.get_cloned(),
            gop_and_sync: self.gop_and_sync.get_cloned().unwrap_or_default(),
        }
    }
}

/// Domain probe owned by `StreamCenter` for a published stream's lifecycle and subscriber topology.
#[derive(Debug)]
pub struct StreamCenterObs {
    stream_key: String,
    publish_protocol: PublishProtocol,
    publisher_endpoint: EndpointInfo,
    node: Arc<StreamNode>,
    guard: NodeGuard<StreamNode>,
}

impl StreamCenterObs {
    pub fn register(
        hub: &ObservabilityHub,
        stream_id: &StreamIdentifier,
        protocol: &PublishProtocol,
        endpoint: &EndpointInfo,
    ) -> (Self, StreamSourceObs) {
        let stream_key = stream_id.to_string();
        let proto_label = publish_protocol_label(protocol).to_owned();
        let initial_topology = StreamTopologySnapshot::build(protocol, endpoint, &HashMap::new());
        let mut labels = BTreeMap::new();
        labels.insert("app".to_owned(), stream_id.app.clone());
        labels.insert("stream".to_owned(), stream_id.stream_name.clone());
        labels.insert("protocol".to_owned(), proto_label.clone());

        let guard = hub.register(
            &stream_key,
            labels,
            StreamNode::new(
                stream_id.app.clone(),
                stream_id.stream_name.clone(),
                initial_topology,
            ),
        );
        let node = guard.arc();

        observability::gauge!("yams.streams.active", "protocol" => proto_label.clone())
            .increment(1.0);
        observability::obs_event!(
            info,
            node = %stream_key,
            stream = %stream_key,
            domain = "streamcenter",
            kind = "stream.published",
            protocol = %proto_label,
            session_id = ?endpoint.session_id,
        );

        let source_obs = StreamSourceObs::new(
            Arc::clone(&node),
            stream_key.clone(),
            protocol.clone(),
            endpoint.clone(),
        );
        let center_obs = Self {
            stream_key,
            publish_protocol: protocol.clone(),
            publisher_endpoint: endpoint.clone(),
            node,
            guard,
        };
        (center_obs, source_obs)
    }

    pub fn on_subscriber_joined(
        &self,
        uuid: Uuid,
        protocol: &PlayProtocol,
        endpoint: &EndpointInfo,
        subs: &HashMap<Uuid, SubscribeHandler>,
    ) {
        self.node.topology.set(StreamTopologySnapshot::build(
            &self.publish_protocol,
            &self.publisher_endpoint,
            subs,
        ));
        let sub_proto_label = play_protocol_label(protocol);
        observability::obs_event!(
            info,
            node = %self.stream_key,
            stream = %self.stream_key,
            domain = "streamcenter",
            kind = "stream.subscriber_joined",
            subscribe_id = %uuid,
            protocol = %sub_proto_label,
            session_id = ?endpoint.session_id,
        );
    }

    pub fn on_subscriber_left(&self, uuid: Uuid, subs: &HashMap<Uuid, SubscribeHandler>) {
        self.node.topology.set(StreamTopologySnapshot::build(
            &self.publish_protocol,
            &self.publisher_endpoint,
            subs,
        ));
        observability::obs_event!(
            info,
            node = %self.stream_key,
            stream = %self.stream_key,
            domain = "streamcenter",
            kind = "stream.subscriber_left",
            subscribe_id = %uuid,
        );
    }

    pub fn close(self, reason: &str) {
        let proto_label = publish_protocol_label(&self.publish_protocol).to_owned();
        observability::gauge!("yams.streams.active", "protocol" => proto_label.clone())
            .decrement(1.0);
        observability::obs_event!(
            info,
            node = %self.stream_key,
            stream = %self.stream_key,
            domain = "streamcenter",
            kind = "stream.unpublished",
            protocol = %proto_label,
        );
        self.guard.close_with(reason);
    }
}

/// Domain probe owned by `StreamSource` for frame ingestion, codec config updates,
/// GOP/A-V sync sampling, and fan-out telemetry.
#[derive(Debug)]
pub struct StreamSourceObs {
    node: Arc<StreamNode>,
    stream_key: String,
    publish_protocol: PublishProtocol,
    publisher_endpoint: EndpointInfo,
    started_at: Instant,
    first_video_seen: bool,
    first_keyframe_seen: bool,
    first_audio_seen: bool,
    video_config_updates: u64,
    audio_config_updates: u64,
    last_keyframe_at: Option<Instant>,
    stall_threshold_ms: u64,
    prev_non_kf_drops: u64,
    prev_sync_adj_total: u64,
    kf_requests_forwarded: u64,
    kf_requests_throttled: u64,
    ingest_queue_peak: usize,
    mix_queue_peak: usize,
    last_topology_sample: Instant,
}

impl StreamSourceObs {
    pub fn new(
        node: Arc<StreamNode>,
        stream_key: String,
        publish_protocol: PublishProtocol,
        publisher_endpoint: EndpointInfo,
    ) -> Self {
        let now = Instant::now();
        Self {
            node,
            stream_key,
            publish_protocol,
            publisher_endpoint,
            started_at: now,
            first_video_seen: false,
            first_keyframe_seen: false,
            first_audio_seen: false,
            video_config_updates: 0,
            audio_config_updates: 0,
            last_keyframe_at: None,
            stall_threshold_ms: 200,
            prev_non_kf_drops: 0,
            prev_sync_adj_total: 0,
            kf_requests_forwarded: 0,
            kf_requests_throttled: 0,
            ingest_queue_peak: 0,
            mix_queue_peak: 0,
            last_topology_sample: now,
        }
    }

    pub fn on_mix_queue_dump(&mut self, mix_queue: &MixQueue) {
        let (adj_v, adj_a) = mix_queue.sync_adjustments();
        let total = adj_v + adj_a;
        if total > self.prev_sync_adj_total {
            let delta = total - self.prev_sync_adj_total;
            self.prev_sync_adj_total = total;
            observability::counter!(
                "yams.streamcenter.frames_dropped_total",
                "reason" => "av_sync"
            )
            .increment(delta);
            observability::obs_event!(
                warn,
                node = %self.stream_key,
                stream = %self.stream_key,
                domain = "streamcenter",
                kind = "stream.av_sync_adjusted",
                video_adjustments = adj_v,
                audio_adjustments = adj_a,
            );
        }
    }

    pub fn on_keyframe_request(&mut self, throttled: bool) {
        if throttled {
            self.kf_requests_throttled += 1;
        } else {
            self.kf_requests_forwarded += 1;
        }
        observability::obs_event!(
            info,
            node = %self.stream_key,
            stream = %self.stream_key,
            domain = "streamcenter",
            kind = "stream.keyframe_requested",
            throttled = throttled,
        );
    }

    pub fn on_frame_arrived(&mut self, frame: &MediaFrame, now: Instant) {
        match frame {
            MediaFrame::AudioConfig { config, .. } => {
                self.audio_config_updates += 1;
                let snap =
                    AudioConfigSnapshot::from_audio_config(config, self.audio_config_updates);
                observability::obs_event!(
                    info,
                    node = %self.stream_key,
                    stream = %self.stream_key,
                    domain = "streamcenter",
                    kind = "stream.audio_config_updated",
                    codec = %snap.codec,
                    sample_rate = snap.sample_rate as u64,
                    channels = snap.channels as u64,
                    updates = self.audio_config_updates,
                );
                self.node.audio_config.set(snap);
            }
            MediaFrame::VideoConfig { config, .. } => {
                self.video_config_updates += 1;
                let snap =
                    VideoConfigSnapshot::from_video_config(config, self.video_config_updates);
                if let Some(fps) = snap.fps_from_sps
                    && fps > 1.0
                {
                    self.stall_threshold_ms = ((3000.0 / fps).round() as u64).clamp(150, 1000);
                }
                observability::obs_event!(
                    info,
                    node = %self.stream_key,
                    stream = %self.stream_key,
                    domain = "streamcenter",
                    kind = "stream.video_config_updated",
                    codec = %snap.codec,
                    profile = %snap.profile_name,
                    width = snap.width,
                    height = snap.height,
                    updates = self.video_config_updates,
                );
                self.node.video_config.set(snap);
            }
            MediaFrame::Metadata { metadata, .. } => {
                self.node
                    .metadata
                    .set(MetadataSnapshot::from(metadata.as_ref()));
            }
            MediaFrame::Video { .. } => {
                self.node.video_fps.add_at(1, now);
                self.node
                    .video_bytes
                    .add_at(frame.payload_bytes_len() as u64, now);
                self.node.ingest_stall.beat_at(now, self.stall_threshold_ms);
                let is_kf = frame.is_video_key_frame();
                let elapsed_ms =
                    (now.saturating_duration_since(self.started_at).as_secs_f64() * 1000.0 * 10.0)
                        .round()
                        / 10.0;
                if !self.first_video_seen {
                    self.first_video_seen = true;
                    self.node.first_video_frame_ms.set(elapsed_ms);
                    observability::obs_event!(
                        info,
                        node = %self.stream_key,
                        stream = %self.stream_key,
                        domain = "streamcenter",
                        kind = "stream.first_video_frame",
                        elapsed_ms = elapsed_ms,
                        keyframe = is_kf,
                    );
                    if let Some(ref sid) = self.publisher_endpoint.session_id {
                        observability::obs_event!(
                            info,
                            node = %sid,
                            stream = %self.stream_key,
                            domain = "media",
                            kind = "session.first_video_frame",
                            role = "publish",
                            elapsed_ms = elapsed_ms,
                            keyframe = is_kf,
                        );
                    }
                }
                if is_kf {
                    if !self.first_keyframe_seen {
                        self.first_keyframe_seen = true;
                        self.node.first_keyframe_ms.set(elapsed_ms);
                    }
                    self.last_keyframe_at = Some(now);
                }
            }
            MediaFrame::Audio { .. } => {
                self.node.audio_fps.add_at(1, now);
                self.node
                    .audio_bytes
                    .add_at(frame.payload_bytes_len() as u64, now);
                if !self.first_audio_seen {
                    self.first_audio_seen = true;
                    let elapsed_ms = (now.saturating_duration_since(self.started_at).as_secs_f64()
                        * 1000.0
                        * 10.0)
                        .round()
                        / 10.0;
                    self.node.first_audio_frame_ms.set(elapsed_ms);
                    observability::obs_event!(
                        info,
                        node = %self.stream_key,
                        stream = %self.stream_key,
                        domain = "streamcenter",
                        kind = "stream.first_audio_frame",
                        elapsed_ms = elapsed_ms,
                    );
                    if let Some(ref sid) = self.publisher_endpoint.session_id {
                        observability::obs_event!(
                            info,
                            node = %sid,
                            stream = %self.stream_key,
                            domain = "media",
                            kind = "session.first_audio_frame",
                            role = "publish",
                            elapsed_ms = elapsed_ms,
                        );
                    }
                }
            }
        }
    }

    pub fn on_gop_cache_updated(
        &mut self,
        gop_cache: &GopQueue,
        mix_queue: &MixQueue,
        ingest_queue_len: usize,
        ingest_queue_capacity: usize,
        sub_max_backlog: usize,
        now: Instant,
    ) {
        if ingest_queue_len > self.ingest_queue_peak {
            self.ingest_queue_peak = ingest_queue_len;
        }
        let cur_mix_len = mix_queue.len();
        if cur_mix_len > self.mix_queue_peak {
            self.mix_queue_peak = cur_mix_len;
        }
        let cur_non_kf_drops = gop_cache.get_non_keyframe_drops_cnt();
        if cur_non_kf_drops > self.prev_non_kf_drops {
            let delta = cur_non_kf_drops - self.prev_non_kf_drops;
            self.prev_non_kf_drops = cur_non_kf_drops;
            observability::counter!(
                "yams.streamcenter.frames_dropped_total",
                "reason" => "not_keyframe"
            )
            .increment(delta);
            observability::obs_event!(
                warn,
                node = %self.stream_key,
                stream = %self.stream_key,
                domain = "streamcenter",
                kind = "stream.non_keyframe_dropped",
                dropped_total = cur_non_kf_drops,
            );
        }

        let last_kf = self.last_keyframe_at;
        let kf_fwd = self.kf_requests_forwarded;
        let kf_thr = self.kf_requests_throttled;
        let in_peak = self.ingest_queue_peak;
        let mix_peak = self.mix_queue_peak;
        self.node
            .gop_and_sync
            .sample_at(now, OBS_SAMPLE_INTERVAL, || {
                let (adj_v, adj_a) = mix_queue.sync_adjustments();
                GopSyncSnapshot {
                    cached_gops: gop_cache.get_gops_cnt(),
                    buffered_video_frames: gop_cache.get_video_frame_cnt(),
                    buffered_audio_frames: gop_cache.get_audio_frame_cut(),
                    current_gop_duration_ms: gop_cache.current_gop_duration_ms(),
                    last_keyframe_ms_ago: last_kf
                        .map(|t| now.saturating_duration_since(t).as_millis() as u64),
                    av_skew_ms: mix_queue.current_av_skew_ms(),
                    mix_queue_len: cur_mix_len,
                    mix_queue_peak: mix_peak,
                    ingest_queue_len,
                    ingest_queue_capacity,
                    ingest_queue_peak: in_peak,
                    subscriber_queue_max_backlog: sub_max_backlog,
                    av_sync_adjustments_video: adj_v,
                    av_sync_adjustments_audio: adj_a,
                    non_keyframe_drops: gop_cache.get_non_keyframe_drops_cnt(),
                    keyframe_requests_forwarded: kf_fwd,
                    keyframe_requests_throttled: kf_thr,
                }
            });
    }

    pub fn on_synthesized_metadata(&self, metadata: &StreamMetadata) {
        self.node.metadata.set(MetadataSnapshot::from(metadata));
    }

    #[inline]
    pub fn on_subscriber_send_fail() {
        observability::counter!(
            "yams.streamcenter.frames_dropped_total",
            "reason" => "send_fail"
        )
        .increment(1);
    }

    #[inline]
    pub fn should_refresh_topology(&mut self, now: Instant, force: bool) -> bool {
        if force || now.duration_since(self.last_topology_sample) >= OBS_SAMPLE_INTERVAL {
            self.last_topology_sample = now;
            true
        } else {
            false
        }
    }

    pub fn refresh_topology(&self, subs: &HashMap<Uuid, SubscribeHandler>) {
        self.node.topology.set(StreamTopologySnapshot::build(
            &self.publish_protocol,
            &self.publisher_endpoint,
            subs,
        ));
    }
}
