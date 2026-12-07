use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU64,
};

use codec_av1::{obu::encode_av1_obus, seq::inspect_av1_sample};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioFormat, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
    video::{
        Av1VideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit,
        Vp8VideoConfig, Vp9VideoConfig,
    },
};
use codec_vp8::frame::Vp8FrameHeader;
use codec_vp9::config::inspect_vp9_sample;
use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::{LOC_MICROSECOND_TIMESCALE, LocHeaderView, LocProperty},
    msf::{MsfCatalog, MsfCatalogDocument, MsfTrack, MsfTrackRole},
    primitives::{FullTrackName, GroupId, ObjectId},
};
use stream_center::{gop::MediaFrame, metadata::StreamMetadata};
use tokio_util::bytes::Bytes;

use crate::{
    codec_bridge::{
        decode_audio_config_from_track, decode_inline_loc_video_config,
        decode_video_config_from_track, parse_h264_payload_auto, parse_hevc_payload_auto,
    },
    errors::{MoqAdapterError, MoqAdapterResult},
};

const MAX_PRE_CATALOG_OBJECTS: usize = 32;

#[derive(Debug, Clone)]
struct PendingPreCatalogObject {
    track_name: String,
    group_id: GroupId,
    object_id: ObjectId,
    properties: Vec<LocProperty>,
    payload: Bytes,
}

#[derive(Debug, Clone)]
struct IngestTrackBinding {
    role: MsfTrackRole,
    codec: WebCodecsCodec,
    timescale: Option<NonZeroU64>,
    audio_format: AudioFormat,
}

/// Pure synchronous Sans-I/O ingest depackager converting incoming MSF Catalogs and LOC Objects
/// into `StreamCenter` [`MediaFrame`]s.
#[derive(Debug, Default)]
pub struct MoqIngestEngine {
    catalog: Option<MsfCatalog>,
    tracks: HashMap<String, IngestTrackBinding>,
    pre_catalog_queue: VecDeque<PendingPreCatalogObject>,
    last_video_init_bytes: Option<Vec<u8>>,
    last_audio_init_bytes: Option<Vec<u8>>,
    last_inband_sps_pps: Option<(Vec<u8>, Vec<u8>)>,
    last_inband_hevc_sig: Option<Vec<u8>>,
    last_inband_vp8_dims: Option<(u32, u32)>,
    fallback_pts_us: u64,
}

impl MoqIngestEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn catalog(&self) -> Option<&MsfCatalog> {
        self.catalog.as_ref()
    }

    pub fn declared_media_track_names(&self) -> Vec<String> {
        self.tracks.keys().cloned().collect()
    }

    /// Parse an incoming `"catalog"` track object (either `Snapshot` or `DeltaUpdate`),
    /// update track bindings, and emit any changed `VideoConfig` / `AudioConfig` / `Metadata` frames.
    pub fn on_catalog_object(&mut self, payload: &[u8]) -> MoqAdapterResult<Vec<MediaFrame>> {
        let doc = MsfCatalogDocument::from_json_slice(payload)?;
        match doc {
            MsfCatalogDocument::Snapshot(snap) => {
                self.catalog = Some(snap);
            }
            MsfCatalogDocument::Delta(delta) => {
                let current = self.catalog.get_or_insert_with(MsfCatalog::default);
                current.apply_delta(&delta)?;
            }
        }

        let snap = self.catalog.as_ref().unwrap().clone();
        let mut out = self.rebuild_bindings_and_configs(&snap)?;

        // Replay any early media objects that arrived over QUIC out-of-order ahead of the initial catalog stream
        let queued: Vec<PendingPreCatalogObject> = self.pre_catalog_queue.drain(..).collect();
        for item in queued {
            if let Ok(frames) = self.on_media_object(
                &item.track_name,
                item.group_id,
                item.object_id,
                &item.properties,
                item.payload,
            ) {
                out.extend(frames);
            }
        }
        Ok(out)
    }

    /// Depackage a single media object received on `track_name` into `StreamCenter` [`MediaFrame`]s.
    pub fn on_media_object(
        &mut self,
        track_name: &str,
        group_id: GroupId,
        object_id: ObjectId,
        properties: &[LocProperty],
        payload: Bytes,
    ) -> MoqAdapterResult<Vec<MediaFrame>> {
        if track_name == FullTrackName::CATALOG_TRACK_NAME {
            return self.on_catalog_object(&payload);
        }
        if payload.is_empty() {
            return Ok(Vec::new());
        }

        let mut out = Vec::with_capacity(2);
        let loc_view = LocHeaderView::from_properties(properties);

        // Allow ad-hoc tracks if publisher didn't send catalog first or sent inline LOC CodecString
        let binding = if let Some(b) = self.tracks.get(track_name).cloned() {
            b
        } else if let Some(inline_codec) = &loc_view.codec_string {
            let role = if inline_codec.is_video() {
                MsfTrackRole::Video
            } else {
                MsfTrackRole::Audio
            };
            let b = IngestTrackBinding {
                role,
                codec: inline_codec.clone(),
                timescale: NonZeroU64::new(LOC_MICROSECOND_TIMESCALE),
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz48000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Stereo,
                },
            };
            self.tracks.insert(track_name.to_owned(), b.clone());
            b
        } else if self.catalog.is_none() && self.pre_catalog_queue.len() < MAX_PRE_CATALOG_OBJECTS {
            self.pre_catalog_queue.push_back(PendingPreCatalogObject {
                track_name: track_name.to_owned(),
                group_id,
                object_id,
                properties: properties.to_vec(),
                payload,
            });
            return Ok(Vec::new());
        } else {
            return Err(MoqAdapterError::UnknownTrack(track_name.to_owned()));
        };

        let pts_nano = loc_view.timestamp_ns(binding.timescale).unwrap_or_else(|| {
            let ts = self.fallback_pts_us * 1_000;
            self.fallback_pts_us += 20_000;
            ts
        });

        match binding.role {
            MsfTrackRole::Video => {
                if let Some(inline_vcfg) = &loc_view.video_config
                    && self.last_video_init_bytes.as_deref() != Some(inline_vcfg.as_ref())
                {
                    let vcfg = decode_inline_loc_video_config(&binding.codec, inline_vcfg)?;
                    self.last_video_init_bytes = Some(inline_vcfg.to_vec());
                    out.push(MediaFrame::VideoConfig {
                        timestamp_nano: pts_nano,
                        config: Box::new(vcfg),
                        layer_id: None,
                    });
                }

                let marked_key = loc_view.video_frame_marking.is_some_and(|m| m.independent);

                if binding.codec.is_h264() {
                    let (nal_units, inband_cfg) =
                        parse_h264_payload_auto(&payload, binding.codec.is_avc3_inband())?;
                    if nal_units.is_empty() {
                        return Ok(out);
                    }

                    if let Some((sps_raw, pps_raw, vcfg)) = inband_cfg {
                        let pair = (sps_raw, pps_raw);
                        if self.last_inband_sps_pps.as_ref() != Some(&pair)
                            && self.last_video_init_bytes.is_none()
                        {
                            self.last_inband_sps_pps = Some(pair);
                            out.push(MediaFrame::VideoConfig {
                                timestamp_nano: pts_nano,
                                config: Box::new(vcfg),
                                layer_id: None,
                            });
                        }
                    }

                    let unit = VideoFrameUnit::H264 { nal_units };
                    let is_key = marked_key || unit.has_idr() || (object_id.0 == 0 && marked_key);

                    out.push(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::AVC,
                            if is_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                        ),
                        payload: unit,
                    });
                } else if binding.codec.is_hevc() {
                    let (nal_units, inband_cfg) =
                        parse_hevc_payload_auto(&payload, binding.codec.is_hev1_inband())?;
                    if nal_units.is_empty() {
                        return Ok(out);
                    }
                    if let Some((sig, vcfg)) = inband_cfg
                        && self.last_inband_hevc_sig.as_ref() != Some(&sig)
                        && self.last_video_init_bytes.is_none()
                    {
                        self.last_inband_hevc_sig = Some(sig);
                        out.push(MediaFrame::VideoConfig {
                            timestamp_nano: pts_nano,
                            config: Box::new(vcfg),
                            layer_id: None,
                        });
                    }
                    let unit = VideoFrameUnit::Hevc { nal_units };
                    let is_key = marked_key || unit.has_idr();
                    out.push(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::HEVC,
                            if is_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                        ),
                        payload: unit,
                    });
                } else if matches!(binding.codec, WebCodecsCodec::Av01(_)) {
                    let av1_info = inspect_av1_sample(payload.clone())?;
                    if let Some(ref seq) = av1_info.sequence_header {
                        let raw_obus = av1_info
                            .sequence_header_obu
                            .as_ref()
                            .map(|o| encode_av1_obus(std::slice::from_ref(o)));
                        let av1_cfg = Av1VideoConfig::from_sequence_header(seq, raw_obus);
                        let sig = av1_cfg.av1c.config_obus.to_vec();
                        if self.last_inband_hevc_sig.as_ref() != Some(&sig)
                            && self.last_video_init_bytes.is_none()
                        {
                            self.last_inband_hevc_sig = Some(sig);
                            out.push(MediaFrame::VideoConfig {
                                timestamp_nano: pts_nano,
                                config: Box::new(VideoConfig::from(av1_cfg)),
                                layer_id: None,
                            });
                        }
                    }
                    let is_key = marked_key || av1_info.is_keyframe;
                    out.push(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::AV1,
                            if is_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                        ),
                        payload: VideoFrameUnit::Av1 { frame: payload },
                    });
                } else if matches!(binding.codec, WebCodecsCodec::Vp8) {
                    let vp8_hdr = Vp8FrameHeader::inspect(&payload)?;
                    if let Some(kf) = vp8_hdr.keyframe() {
                        let dims = kf.display_dimensions();
                        if self.last_inband_vp8_dims != Some(dims) {
                            self.last_inband_vp8_dims = Some(dims);
                            out.push(MediaFrame::VideoConfig {
                                timestamp_nano: pts_nano,
                                config: Box::new(VideoConfig::Vp8(
                                    Vp8VideoConfig::from_keyframe_header(kf),
                                )),
                                layer_id: None,
                            });
                        }
                    }
                    let is_key = marked_key || vp8_hdr.is_keyframe();
                    out.push(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::VP8,
                            if is_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                        ),
                        payload: VideoFrameUnit::Vp8 { frame: payload },
                    });
                } else if matches!(binding.codec, WebCodecsCodec::Vp09(_)) {
                    let vp9_hdr = inspect_vp9_sample(&payload)?;
                    if let Some(info) = vp9_hdr.intra_info() {
                        let dims = (info.render_width.get(), info.render_height.get());
                        if self.last_inband_vp8_dims != Some(dims)
                            && self.last_video_init_bytes.is_none()
                        {
                            self.last_inband_vp8_dims = Some(dims);
                            out.push(MediaFrame::VideoConfig {
                                timestamp_nano: pts_nano,
                                config: Box::new(VideoConfig::Vp9(
                                    Vp9VideoConfig::from_intra_info(vp9_hdr.profile, info),
                                )),
                                layer_id: None,
                            });
                        }
                    }
                    let is_key = marked_key || vp9_hdr.is_keyframe();
                    out.push(MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::VP9,
                            if is_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(pts_nano),
                        ),
                        payload: VideoFrameUnit::Vp9 { frame: payload },
                    });
                } else {
                    return Err(MoqAdapterError::UnsupportedCodec(format!(
                        "video codec '{}' not yet supported in StreamCenter",
                        binding.codec
                    )));
                }
            }
            MsfTrackRole::Audio => {
                let codec_id = match binding.codec {
                    WebCodecsCodec::Opus => AudioCodecCommon::OPUS,
                    WebCodecsCodec::Mp4a { .. } => AudioCodecCommon::AAC,
                    ref other => {
                        return Err(MoqAdapterError::UnsupportedCodec(format!(
                            "audio codec '{other}' not supported in StreamCenter"
                        )));
                    }
                };
                out.push(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        codec_id,
                        FrameType::CodedFrames,
                        binding.audio_format.sample_rate,
                        binding.audio_format.sample_format,
                        binding.audio_format.channels,
                        pts_nano,
                    ),
                    payload,
                });
            }
            other => {
                tracing::debug!("ignoring non-A/V MSF track role {:?}", other);
            }
        }

        Ok(out)
    }

    fn rebuild_bindings_and_configs(
        &mut self,
        snap: &MsfCatalog,
    ) -> MoqAdapterResult<Vec<MediaFrame>> {
        let mut frames = Vec::new();
        let mut meta = StreamMetadata::default();
        let mut has_meta = false;

        for track in &snap.tracks {
            let role = infer_track_role(track);
            let codec = track
                .codec
                .clone()
                .unwrap_or_else(|| WebCodecsCodec::Custom(String::new()));
            let timescale = track
                .timescale
                .and_then(NonZeroU64::new)
                .or_else(|| NonZeroU64::new(LOC_MICROSECOND_TIMESCALE));

            match role {
                MsfTrackRole::Video => {
                    meta.video_codec = Some(match &codec {
                        WebCodecsCodec::Hvc1(_) | WebCodecsCodec::Hev1(_) => VideoCodecCommon::HEVC,
                        WebCodecsCodec::Av01(_) => VideoCodecCommon::AV1,
                        WebCodecsCodec::Vp8 => VideoCodecCommon::VP8,
                        WebCodecsCodec::Vp09(_) => VideoCodecCommon::VP9,
                        _ => VideoCodecCommon::AVC,
                    });
                    meta.width = track.width;
                    meta.height = track.height;
                    meta.frame_rate = track.framerate;
                    meta.video_data_rate = track.bitrate.map(|b| (b as f64) / 1000.0);
                    has_meta = true;

                    let init_sig = match track.decoded_init_data()? {
                        Some(raw) => Some(raw),
                        None if matches!(
                            codec,
                            WebCodecsCodec::Vp8 | WebCodecsCodec::Vp09(_) | WebCodecsCodec::Av01(_)
                        ) =>
                        {
                            Some(
                                format!(
                                    "{codec}-{}x{}",
                                    track.width.unwrap_or(0),
                                    track.height.unwrap_or(0)
                                )
                                .into_bytes(),
                            )
                        }
                        None => None,
                    };
                    if let Some(sig) = init_sig
                        && self.last_video_init_bytes.as_ref() != Some(&sig)
                        && let Some(vcfg) = decode_video_config_from_track(track)?
                    {
                        if let VideoConfig::Vp8(ref vp8) = vcfg
                            && let (Some(w), Some(h)) = (vp8.width, vp8.height)
                        {
                            self.last_inband_vp8_dims = Some((w, h));
                        }
                        self.last_video_init_bytes = Some(sig);
                        frames.push(MediaFrame::VideoConfig {
                            timestamp_nano: 0,
                            config: Box::new(vcfg),
                            layer_id: None,
                        });
                    }

                    self.tracks.insert(
                        track.name.clone(),
                        IngestTrackBinding {
                            role: MsfTrackRole::Video,
                            codec,
                            timescale,
                            audio_format: AudioFormat {
                                sample_rate: SampleRate::Hz48000,
                                sample_format: SampleFormat::S16,
                                channels: ChannelLayout::Stereo,
                            },
                        },
                    );
                }
                MsfTrackRole::Audio => {
                    if let Some((afmt, acfg)) = decode_audio_config_from_track(track)? {
                        meta.audio_codec = Some((&acfg).into());
                        meta.audio_sample_rate = Some(afmt.sample_rate.as_hz());
                        meta.audio_sample_size = Some(afmt.sample_format.bit_depth());
                        meta.audio_channels = Some(afmt.channels.count());
                        meta.audio_data_rate = track.bitrate.map(|b| (b as f64) / 1000.0);
                        has_meta = true;

                        let init_sig = track
                            .init_data
                            .as_deref()
                            .unwrap_or("opus-default")
                            .as_bytes()
                            .to_vec();
                        if self.last_audio_init_bytes.as_ref() != Some(&init_sig) {
                            self.last_audio_init_bytes = Some(init_sig);
                            frames.push(MediaFrame::AudioConfig {
                                timestamp_nano: 0,
                                audio_format: afmt,
                                config: Box::new(acfg),
                            });
                        }

                        self.tracks.insert(
                            track.name.clone(),
                            IngestTrackBinding {
                                role: MsfTrackRole::Audio,
                                codec,
                                timescale,
                                audio_format: afmt,
                            },
                        );
                    }
                }
                other => {
                    self.tracks.insert(
                        track.name.clone(),
                        IngestTrackBinding {
                            role: other,
                            codec,
                            timescale,
                            audio_format: AudioFormat {
                                sample_rate: SampleRate::Hz48000,
                                sample_format: SampleFormat::S16,
                                channels: ChannelLayout::Stereo,
                            },
                        },
                    );
                }
            }
        }

        if has_meta && !frames.is_empty() {
            frames.insert(
                0,
                MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(meta),
                },
            );
        }

        Ok(frames)
    }
}

fn infer_track_role(track: &MsfTrack) -> MsfTrackRole {
    if let Some(r) = &track.role {
        return r.clone();
    }
    if let Some(codec) = &track.codec {
        if codec.is_h264()
            || matches!(
                codec,
                WebCodecsCodec::Hvc1(_)
                    | WebCodecsCodec::Hev1(_)
                    | WebCodecsCodec::Vp8
                    | WebCodecsCodec::Vp09(_)
                    | WebCodecsCodec::Av01(_)
            )
        {
            return MsfTrackRole::Video;
        }
        if matches!(
            codec,
            WebCodecsCodec::Opus
                | WebCodecsCodec::Mp4a { .. }
                | WebCodecsCodec::Flac
                | WebCodecsCodec::Pcm
        ) {
            return MsfTrackRole::Audio;
        }
    }
    if track.name.contains("video") {
        MsfTrackRole::Video
    } else if track.name.contains("audio") {
        MsfTrackRole::Audio
    } else {
        MsfTrackRole::Metadata
    }
}
