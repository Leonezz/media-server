use std::{borrow::Cow, collections::HashMap};

use serde::{Deserialize, Serialize};

use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, ChannelLayout, MpegVersion},
    video::VideoConfig,
};
use observability::StallStats;
use stream_types::{EndpointInfo, SubscriptionId};

use crate::{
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
    pub(crate) fn build(
        pub_proto: &PublishProtocol,
        pub_ep: &EndpointInfo,
        subs: &HashMap<SubscriptionId, SubscribeHandler>,
    ) -> Self {
        let mut subscribers: Vec<SubscriberEndpointSnapshot> = subs
            .values()
            .map(|h| {
                let cap = h.data_sender.max_capacity();
                let backlog = cap.saturating_sub(h.data_sender.capacity());
                SubscriberEndpointSnapshot {
                    subscribe_id: h.id.to_string(),
                    protocol: play_protocol_label(&h.play_protocol).into_owned(),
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
                protocol: publish_protocol_label(pub_proto).into_owned(),
                session_id: pub_ep.session_id.clone(),
                peer_addr: pub_ep.peer_addr.map(|a| a.to_string()),
            },
            subscribers,
        }
    }
}

pub fn publish_protocol_label(p: &PublishProtocol) -> Cow<'_, str> {
    Cow::Borrowed(match p {
        PublishProtocol::RTMP => "rtmp",
        PublishProtocol::RTSP => "rtsp",
        PublishProtocol::WebRTC => "webrtc",
        PublishProtocol::MoQ => "moq",
        PublishProtocol::CmafIngest => "cmaf",
        PublishProtocol::SRT => "srt",
        PublishProtocol::RIST => "rist",
        PublishProtocol::Gb28181 => "gb28181",
        PublishProtocol::Relay(session) => {
            return Cow::Owned(format!("relay-{}", session.protocol.as_str()));
        }
        PublishProtocol::Custom(s) => s.as_str(),
    })
}

pub fn play_protocol_label(p: &PlayProtocol) -> Cow<'_, str> {
    Cow::Borrowed(match p {
        PlayProtocol::RTMP => "rtmp",
        PlayProtocol::HTTPFLV => "httpflv",
        PlayProtocol::HTTPFMP4 => "httpfmp4",
        PlayProtocol::CmafPackager => "cmaf_packager",
        PlayProtocol::RTSP => "rtsp",
        PlayProtocol::WebRTC => "webrtc",
        PlayProtocol::MoQ => "moq",
        PlayProtocol::SRT => "srt",
        PlayProtocol::RIST => "rist",
        PlayProtocol::Relay(session) => {
            return Cow::Owned(format!("relay-{}", session.protocol.as_str()));
        }
        PlayProtocol::Custom(s) => s.as_str(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoConfigSnapshot {
    pub codec: String,
    pub profile_idc: u8,
    pub profile_name: String,
    pub level_idc: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chroma_format: Option<String>,
    pub bit_depth_luma: u8,
    pub width: u64,
    pub height: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps_from_sps: Option<f64>,
    pub sps_bits: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vps_present: Option<bool>,
    pub pps_present: bool,
    pub update_count: u64,
}

impl VideoConfigSnapshot {
    pub fn from_video_config(cfg: &VideoConfig, update_count: u64) -> Self {
        match cfg {
            VideoConfig::H264(h264_cfg) => {
                let sps = &h264_cfg.sps;
                let pps = &h264_cfg.pps;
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
                    let level_label = (sps.level_idc > 0)
                        .then(|| format!("{}.{}", sps.level_idc / 10, sps.level_idc % 10));
                    Self {
                        codec: "H264".to_owned(),
                        profile_idc: sps.profile_idc,
                        profile_name: profile_name.to_owned(),
                        level_idc: sps.level_idc,
                        level_label,
                        tier: None,
                        chroma_format: sps.get_chroma_format_idc().map(|c| format!("{c:?}")),
                        bit_depth_luma: (sps.get_bit_depth_luma_minus8().unwrap_or(0) as u8)
                            .saturating_add(8),
                        width: sps.get_video_width(),
                        height: sps.get_video_height(),
                        fps_from_sps,
                        sps_bits: sps.rbsp_bits_len(),
                        vps_present: None,
                        pps_present: pps.is_some(),
                        update_count,
                    }
                } else {
                    let (profile_idc, profile_name, level_idc) = h264_cfg
                        .avc_decoder_configuration_record
                        .as_ref()
                        .map_or((0, "Unknown", 0), |rec| {
                            (
                                rec.avc_profile_indication,
                                h264_profile_name(
                                    rec.avc_profile_indication,
                                    (rec.profile_compatibility & 0x40) != 0,
                                ),
                                rec.avc_level_indication,
                            )
                        });
                    let level_label =
                        (level_idc > 0).then(|| format!("{}.{}", level_idc / 10, level_idc % 10));
                    Self {
                        codec: "H264".to_owned(),
                        profile_idc,
                        profile_name: profile_name.to_owned(),
                        level_idc,
                        level_label,
                        tier: None,
                        chroma_format: None,
                        bit_depth_luma: 8,
                        width: 0,
                        height: 0,
                        fps_from_sps: None,
                        sps_bits: 0,
                        vps_present: None,
                        pps_present: pps.is_some()
                            || h264_cfg
                                .avc_decoder_configuration_record
                                .as_ref()
                                .is_some_and(|r| !r.picture_parameter_sets.is_empty()),
                        update_count,
                    }
                }
            }
            VideoConfig::Hevc(hevc_cfg) => {
                let vps_present = Some(hevc_cfg.has_vps());
                let pps_present = hevc_cfg.has_pps();
                if let Some(sps) = &hevc_cfg.sps {
                    let ptl = &sps.profile_tier_level.general;
                    Self {
                        codec: "HEVC".to_owned(),
                        profile_idc: ptl.general_profile_idc.as_u8(),
                        profile_name: ptl.profile_name().to_owned(),
                        level_idc: ptl.general_level_idc.get(),
                        level_label: ptl.general_level_idc.label(),
                        tier: Some(
                            if ptl.general_tier_flag.is_high() {
                                "High"
                            } else {
                                "Main"
                            }
                            .to_owned(),
                        ),
                        chroma_format: Some(format!("{:?}", sps.chroma_format_idc)),
                        bit_depth_luma: sps.bit_depth_luma.get(),
                        width: u64::from(sps.cropped_width()),
                        height: u64::from(sps.cropped_height()),
                        fps_from_sps: None,
                        sps_bits: 0,
                        vps_present,
                        pps_present,
                        update_count,
                    }
                } else if let Some(hvcc) = &hevc_cfg.hvcc {
                    let ptl = &hvcc.profile_tier_level;
                    Self {
                        codec: "HEVC".to_owned(),
                        profile_idc: ptl.general_profile_idc.as_u8(),
                        profile_name: ptl.profile_name().to_owned(),
                        level_idc: ptl.general_level_idc.get(),
                        level_label: ptl.general_level_idc.label(),
                        tier: Some(
                            if ptl.general_tier_flag.is_high() {
                                "High"
                            } else {
                                "Main"
                            }
                            .to_owned(),
                        ),
                        chroma_format: Some(format!("{:?}", hvcc.chroma_format)),
                        bit_depth_luma: hvcc.bit_depth_luma.get(),
                        width: 0,
                        height: 0,
                        fps_from_sps: None,
                        sps_bits: 0,
                        vps_present,
                        pps_present,
                        update_count,
                    }
                } else {
                    Self {
                        codec: "HEVC".to_owned(),
                        profile_idc: 0,
                        profile_name: "Unknown".to_owned(),
                        level_idc: 0,
                        level_label: None,
                        tier: None,
                        chroma_format: None,
                        bit_depth_luma: 8,
                        width: 0,
                        height: 0,
                        fps_from_sps: None,
                        sps_bits: 0,
                        vps_present,
                        pps_present,
                        update_count,
                    }
                }
            }
            VideoConfig::Vvc(vvc) => {
                let sps = &vvc.sequence().prefix;
                let ptl = sps.profile_tier_level.as_deref();
                Self {
                    codec: "VVC".to_owned(),
                    profile_idc: ptl.map_or(0, |p| p.general_profile_idc),
                    profile_name: ptl.map_or_else(String::new, |p| {
                        format!("Profile {}", p.general_profile_idc)
                    }),
                    level_idc: ptl.map_or(0, |p| p.general_level_idc),
                    level_label: None,
                    tier: ptl.map(|p| if p.general_tier_flag { "High" } else { "Main" }.to_owned()),
                    chroma_format: Some(format!("{:?}", sps.sps_chroma_format_idc)),
                    bit_depth_luma: sps
                        .sample_format
                        .as_ref()
                        .map_or(0, |f| 8 + f.sps_bitdepth_minus8),
                    width: u64::from(vvc.width()),
                    height: u64::from(vvc.height()),
                    fps_from_sps: None,
                    sps_bits: 0,
                    vps_present: Some(vvc.vps().is_some()),
                    pps_present: true,
                    update_count,
                }
            }
            VideoConfig::Av2(av2) => {
                let seq = &av2.syntax().prefix;
                Self {
                    codec: "AV2".to_owned(),
                    profile_idc: seq.seq_profile_idc.as_u8(),
                    profile_name: format!("{:?}", seq.seq_profile_idc),
                    level_idc: seq.seq_level_idx.as_u8(),
                    level_label: None,
                    tier: Some(if seq.seq_tier { "High" } else { "Main" }.to_owned()),
                    chroma_format: Some(format!("{:?}", seq.chroma_format_idc)),
                    bit_depth_luma: seq.bit_depth(),
                    // The sequence declares maxima. Output size is frame-dependent.
                    width: 0,
                    height: 0,
                    fps_from_sps: None,
                    sps_bits: 0,
                    vps_present: None,
                    pps_present: false,
                    update_count,
                }
            }
            VideoConfig::Av1(av1) => {
                let (w, h) = cfg.dimensions().unwrap_or((0, 0));
                Self {
                    codec: "AV1".to_owned(),
                    profile_idc: av1.av1c.seq_profile.as_u8(),
                    profile_name: av1.profile_name().to_owned(),
                    level_idc: av1.av1c.seq_level_idx_0.get(),
                    level_label: av1.av1c.seq_level_idx_0.label(),
                    tier: Some(
                        if av1.av1c.seq_tier_0.is_high() {
                            "High"
                        } else {
                            "Main"
                        }
                        .to_owned(),
                    ),
                    chroma_format: Some(av1.chroma_format_name().to_owned()),
                    bit_depth_luma: av1.av1c.bit_depth.as_u8(),
                    width: u64::from(w),
                    height: u64::from(h),
                    fps_from_sps: None,
                    sps_bits: 0,
                    vps_present: None,
                    pps_present: false,
                    update_count,
                }
            }
            VideoConfig::Vp8(vp8) => Self {
                codec: "VP8".to_owned(),
                profile_idc: vp8.vpcc.profile.as_u8(),
                profile_name: format!("Profile {}", vp8.vpcc.profile.as_u8()),
                level_idc: vp8.vpcc.level.as_u8(),
                level_label: Some(vp8.vpcc.level.label().to_owned()),
                tier: None,
                chroma_format: Some(format!("{:?}", vp8.vpcc.chroma_subsampling)),
                bit_depth_luma: vp8.vpcc.bit_depth.as_u8(),
                width: u64::from(vp8.width.unwrap_or(0)),
                height: u64::from(vp8.height.unwrap_or(0)),
                fps_from_sps: None,
                sps_bits: 0,
                vps_present: None,
                pps_present: false,
                update_count,
            },
            VideoConfig::Vp9(vp9) => Self {
                codec: "VP9".to_owned(),
                profile_idc: vp9.vpcc.profile.as_u8(),
                profile_name: format!("Profile {}", vp9.vpcc.profile.as_u8()),
                level_idc: vp9.vpcc.level.as_u8(),
                level_label: Some(vp9.vpcc.level.label().to_owned()),
                tier: None,
                chroma_format: Some(format!("{:?}", vp9.vpcc.chroma_subsampling)),
                bit_depth_luma: vp9.vpcc.bit_depth.as_u8(),
                width: u64::from(vp9.width.unwrap_or(0)),
                height: u64::from(vp9.height.unwrap_or(0)),
                fps_from_sps: None,
                sps_bits: 0,
                vps_present: None,
                pps_present: false,
                update_count,
            },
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_layout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples_per_frame: Option<u32>,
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
        let (profile, channel_layout) = match cfg {
            AudioConfig::AAC(asc) => (format!("{:?}", asc.audio_object_type), None),
            AudioConfig::Opus(opus) => (
                format!(
                    "Opus(pre_skip={},fec={},dtx={})",
                    opus.pre_skip, opus.inband_fec, opus.dtx
                ),
                None,
            ),
            AudioConfig::Mp3(mp3) => {
                let version = match mp3.version() {
                    MpegVersion::Mpeg1 => "1",
                    MpegVersion::Mpeg2 => "2",
                    MpegVersion::Mpeg25 => "2.5",
                };
                (format!("MPEG-{version} Layer III"), None)
            }
            AudioConfig::Ac3(ac3) => {
                let lfe = u8::from(ac3.lfeon());
                let layout = ChannelLayout::from(ac3).to_string();
                (
                    format!(
                        "AC-3 (acmod={}, lfeon={lfe}, bsid={}, bsmod={}, {} kb/s)",
                        ac3.acmod(),
                        ac3.bsid(),
                        ac3.bsmod(),
                        ac3.bit_rate() / 1000
                    ),
                    Some(layout),
                )
            }
            AudioConfig::Eac3(cfg) => (
                format!(
                    "E-AC-3 (bsid={}, services={}, {} kb/s)",
                    cfg.primary().bsid,
                    cfg.streams().len(),
                    cfg.data_rate_kbps()
                ),
                Some(ChannelLayout::from(cfg).to_string()),
            ),
            AudioConfig::G711(g711) => (
                format!(
                    "G.711 {} ({} Hz, {} ch)",
                    g711.law().sdp_name(),
                    g711.sample_rate(),
                    g711.channels()
                ),
                None,
            ),
            AudioConfig::G722(g722) => (format!("G.722 ({} bps)", g722.mode().bitrate_bps()), None),
        };
        Self {
            codec: AudioCodecCommon::from(cfg).get_codec_name().to_owned(),
            sample_rate,
            channels,
            bit_depth,
            profile,
            channel_layout,
            samples_per_frame: cfg.fixed_frame_samples(),
            update_count,
        }
    }
}

#[cfg(test)]
#[test]
fn audio_snapshot_distinguishes_layout_and_frame_size() {
    use codec_common::audio::{Ac3Config, Mp3Config};
    let mp3 = AudioConfig::Mp3(Mp3Config::try_new(MpegVersion::Mpeg2, 24000, 2).unwrap());
    let snapshot = AudioConfigSnapshot::from_audio_config(&mp3, 1);
    assert_eq!(snapshot.samples_per_frame, Some(576));
    assert_eq!(snapshot.profile, "MPEG-2 Layer III");
    let ac3 = AudioConfig::Ac3(Ac3Config::try_new(0, 8, 0, 7, true, 10).unwrap());
    let snapshot = AudioConfigSnapshot::from_audio_config(&ac3, 2);
    assert_eq!(snapshot.samples_per_frame, Some(1536));
    assert_eq!(snapshot.channel_layout.as_deref(), Some("5.1 (side)"));
    assert_eq!((snapshot.sample_rate, snapshot.channels), (48000, 6));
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
    pub publication_id: Option<String>,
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
    /// Present only after measuring progress between two coded video samples.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ingest_stall: Option<StallStats>,
    pub topology: StreamTopologySnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_config: Option<VideoConfigSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_config: Option<AudioConfigSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<MetadataSnapshot>,
    pub gop_and_sync: GopSyncSnapshot,
}
