use bytes::Bytes;
use codec_av1::av1c::Av1CodecConfigurationRecord;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{
        VideoCodecCommon, VideoConfig, VideoFrameInfo, Vp8VideoConfig, Vp9VideoConfig,
        reader::{VpSample, VpTrack, parse_nal_units_zero_copy},
    },
};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use codec_hevc::hvcc::HevcDecoderConfigurationRecord;
use codec_vp8::vpcc::{VpCodec, VpCodecConfigurationRecord};
use flv_formats::tag::{
    enhanced::ex_video::ex_video_header::VideoPacketType,
    video_tag_header::{FrameTypeFLV, VideoTagHeader},
    video_tag_header_info::VideoTagHeaderWithoutMultiTrack,
};
use media_core::MediaFrame;
use smallvec::SmallVec;
use wire_codec::{NaluPackaging, WireDecode};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{FlvDemuxState, VideoDecoder, VideoTracks, timestamp_ns};
use crate::errors::{FlvAdapterError, FlvAdapterResult};

impl FlvDemuxState {
    pub(super) fn decode_video(
        &mut self,
        dts_ms: u64,
        header: VideoTagHeader,
        body: Bytes,
    ) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
        let mut frames = SmallVec::new();
        // Stage all tracks. Only a completely decoded tag can claim a track
        // or replace one of the committed decoder records.
        let mut ids = SmallVec::<[u8; 4]>::new();
        let mut changes = SmallVec::<[(u8, VideoDecoder); 1]>::new();
        let sequence_end = matches!(&header, VideoTagHeader::Enhanced(h) if h.packet_type == VideoPacketType::SequenceEnd);
        match header {
            VideoTagHeader::Legacy(legacy) => {
                if legacy.frame_type == FrameTypeFLV::CommandFrame {
                    return Ok(frames);
                }
                let info = VideoTagHeaderWithoutMultiTrack::from(&legacy);
                if info.packet_type == VideoPacketType::SequenceStart {
                    self.awaiting_config.insert(0);
                }
                ids.push(0);
                if let Some(change) = self.decode_track(dts_ms, 0, info, body, &mut frames)? {
                    changes.push((0, change));
                }
            }
            VideoTagHeader::Enhanced(ex) => {
                if ex.packet_type == VideoPacketType::Metadata
                    || ex.frame_type == FrameTypeFLV::CommandFrame
                {
                    return Ok(frames);
                }
                if matches!(self.video_tracks, VideoTracks::Single(_)) && ex.tracks.len() > 1 {
                    return Err(FlvAdapterError::MultipleTracks("video"));
                }
                ids.extend(ex.tracks.keys().copied());
                ids.sort_unstable();
                if ex.packet_type == VideoPacketType::SequenceStart {
                    self.awaiting_config.extend(ids.iter().copied());
                }
                frames.reserve(ids.len());
                for &track_id in &ids {
                    let track = &ex.tracks[&track_id];
                    let info = VideoTagHeaderWithoutMultiTrack {
                        packet_type: ex.packet_type,
                        frame_type: ex.frame_type,
                        codec_id: track.codec.into(),
                        composition_time: track.composition_time,
                        timestamp_nano: ex.packet_mod_ex.timestamp_nano,
                        track_type: ex.track_type,
                        video_command: ex.video_command,
                        is_enhanced_rtmp: true,
                    };
                    let payload = track.payload.as_ref().unwrap_or(&body).clone();
                    if let Some(change) =
                        self.decode_track(dts_ms, track_id, info, payload, &mut frames)?
                    {
                        changes.push((track_id, change));
                    }
                }
            }
        }
        if (!changes.is_empty() || !frames.is_empty())
            && let VideoTracks::Single(selected) = &mut self.video_tracks
        {
            *selected = ids.first().copied();
        }
        // A VP declaration can produce zero frames, its keyframe two.
        // Bind changes to track IDs, independently of the number of outputs.
        for (id, change) in changes {
            self.video_configs.insert(id, change);
            self.awaiting_config.remove(&id);
        }
        if sequence_end {
            for id in ids {
                if matches!(self.video_configs.get(&id), Some(VideoDecoder::Vp(_))) {
                    self.video_configs.remove(&id);
                }
            }
        }
        Ok(frames)
    }

    fn decode_track(
        &self,
        dts_ms: u64,
        track_id: u8,
        info: VideoTagHeaderWithoutMultiTrack,
        body: Bytes,
        frames: &mut SmallVec<[MediaFrame; 1]>,
    ) -> FlvAdapterResult<Option<VideoDecoder>> {
        let layer_id = self
            .video_tracks
            .select(track_id, info.track_type.is_some())?;
        let timestamp_nano = timestamp_ns(dts_ms, info.timestamp_nano)?;
        let codec_id = info.codec_id;
        match info.packet_type {
            VideoPacketType::SequenceStart => {
                let config = decode_config(codec_id, body).ctx(
                    FlvAdapterError::DecodeVideoConfig,
                    |err| {
                        frame!(
                            "flv.decode_video_config",
                            track_id,
                            dts_ms,
                            codec = codec_id.get_codec_name()
                        )
                        .with_reason(err.diagnostic())
                    },
                )?;

                if let Some(track) = VpTrack::from_config(&config) {
                    // SequenceStart has no VP dimensions. Keep it private until
                    // the first verified keyframe completes this declaration.
                    return Ok(Some(VideoDecoder::Vp(track)));
                }
                let decoder = VideoDecoder::Configured {
                    codec: codec_id,
                    nalu_length: config.nalu_length_size(),
                };
                frames.push(MediaFrame::VideoConfig {
                    timestamp_nano,
                    config: Box::new(config),
                    layer_id,
                });
                Ok(Some(decoder))
            }
            VideoPacketType::MPEG2TSSequenceStart => {
                Err(FlvAdapterError::UnsupportedMpeg2Ts { track_id })
            }
            VideoPacketType::SequenceEnd if body.is_empty() => Ok(None),
            _ => {
                let decoder = self.video_configs.get(&track_id);
                let configured = decoder.map(VideoDecoder::codec);
                if self.awaiting_config.contains(&track_id)
                    || configured.is_some_and(|codec| codec != codec_id)
                {
                    return Err(FlvAdapterError::VideoConfigRequired {
                        codec: codec_id,
                        configured,
                        track_id: Some(track_id),
                    });
                }
                let len_bytes = self.video_nalu_length_for(track_id);
                let context = |err: &codec_common::errors::CodecCommonError| {
                    frame!(
                        "flv.decode_video",
                        track_id,
                        dts_ms,
                        len_bytes,
                        codec = codec_id.get_codec_name()
                    )
                    .with_reason(err.diagnostic())
                };
                let vp = match decoder {
                    Some(VideoDecoder::Vp(track)) => Some(*track),
                    None if codec_id == VideoCodecCommon::VP8 => {
                        Some(VpTrack::in_band(VpCodec::Vp8))
                    }
                    None if codec_id == VideoCodecCommon::VP9 => {
                        Some(VpTrack::in_band(VpCodec::Vp9))
                    }
                    _ => None,
                };
                let (payload, keyframe, change) = if let Some(mut track) = vp {
                    let sample = track
                        .decode(body)
                        .ctx(FlvAdapterError::DecodeVideo, context)?;
                    let VpSample::Frame {
                        config,
                        keyframe,
                        payload,
                    } = sample
                    else {
                        // A valid inter frame claims its track even while we wait
                        // for a keyframe to establish the coded dimensions.
                        return Ok(decoder.is_none().then_some(VideoDecoder::Vp(track)));
                    };
                    let change = config.map(|config| {
                        frames.push(MediaFrame::VideoConfig {
                            timestamp_nano,
                            config: Box::new(config),
                            layer_id: layer_id.clone(),
                        });
                        VideoDecoder::Vp(track)
                    });
                    (payload, keyframe, change)
                } else {
                    let payload = parse_nal_units_zero_copy(
                        body,
                        codec_id,
                        NaluPackaging::LengthPrefixed { len_bytes },
                    )
                    .ctx(FlvAdapterError::DecodeVideo, context)?;
                    let keyframe = payload.is_random_access();
                    (payload, keyframe, None)
                };
                let frame_type = if info.packet_type == VideoPacketType::SequenceEnd {
                    FrameType::SequenceEnd
                } else if keyframe {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                };
                let cts_ns = i64::from(info.composition_time.unwrap_or(0)) * 1_000_000;
                let pts = timestamp_nano.checked_add_signed(cts_ns).ok_or(
                    FlvAdapterError::PresentationTimeOutOfRange {
                        track_id,
                        dts_ns: timestamp_nano,
                        offset_ns: cts_ns,
                    },
                )?;
                let timestamp = MediaFrameTimestamp::new(pts, timestamp_nano);
                let mut frame_info = VideoFrameInfo::new(codec_id, frame_type, timestamp);
                frame_info.layer_id = layer_id;
                frames.push(MediaFrame::Video {
                    frame_info,
                    payload,
                });
                Ok(change)
            }
        }
    }
}

fn decode_config(codec_id: VideoCodecCommon, body: Bytes) -> FlvAdapterResult<VideoConfig> {
    let video_config = match codec_id {
        VideoCodecCommon::AVC => {
            let config = AvcDecoderConfigurationRecord::decode_exact(body)?;
            let config = VideoConfig::from(config);
            config.validate_parameter_sets()?;
            config
        }
        VideoCodecCommon::HEVC => {
            let config = HevcDecoderConfigurationRecord::decode_exact(body)?;
            VideoConfig::try_from(config)?
        }
        VideoCodecCommon::AV1 => {
            let config = Av1CodecConfigurationRecord::decode_exact(body)?;
            VideoConfig::try_from(config)?
        }
        VideoCodecCommon::VP8 => {
            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(&body, VpCodec::Vp8)?;
            VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(vpcc))
        }
        VideoCodecCommon::VP9 => {
            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(&body, VpCodec::Vp9)?;
            VideoConfig::Vp9(Vp9VideoConfig::from_vpcc(vpcc))
        }
        other => return Err(FlvAdapterError::UnsupportedVideoConfig(other)),
    };
    Ok(video_config)
}
