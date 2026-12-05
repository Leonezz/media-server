//! `StreamCenter` runtime introspection model (`StreamNode`, `KIND = "stream"`),
//! derived from ISO/IEC 14496-10 (H.264 SPS/PPS/VUI), ISO/IEC 14496-3 (AAC), and RFC 6716 (Opus).

use std::{collections::HashMap, time::Instant};

use codec_common::{
    audio::AudioConfig,
    video::{H264VideoConfig, VideoConfig},
};
use observability::{
    Introspectable, RateWindow, StallStats, StallTracker, StateCell, ThrottledCell,
};
use serde::{Deserialize, Serialize};
use utils::traits::dynamic_sized_packet::DynamicSizedBitsPacket;
use uuid::Uuid;

use crate::{
    events::EndpointInfo,
    metadata::StreamMetadata,
    stream_source::{PlayProtocol, PublishProtocol, SubscribeHandler},
};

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
            .map(|h| SubscriberEndpointSnapshot {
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
            ingest_stall: self.ingest_stall.snapshot(now),
            topology: self.topology.get_cloned().unwrap_or_default(),
            video_config: self.video_config.get_cloned(),
            audio_config: self.audio_config.get_cloned(),
            metadata: self.metadata.get_cloned(),
            gop_and_sync: self.gop_and_sync.get_cloned().unwrap_or_default(),
        }
    }
}
