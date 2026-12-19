use codec_av1::av1c::Av1CodecConfigurationRecord;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, Vp8VideoConfig, Vp9VideoConfig},
};
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use codec_hevc::hvcc::HevcDecoderConfigurationRecord;
use codec_vp8::vpcc::VpCodecConfigurationRecord;
use flv_formats::tag::{
    enhanced::ex_video::ex_video_header::VideoPacketType,
    video_tag_header::{FrameTypeFLV, VideoTagHeader},
    video_tag_header_info::VideoTagHeaderWithoutMultiTrack,
};
use media_core::MediaFrame;
use smallvec::SmallVec;
use tokio_util::bytes::Bytes;
use wire_codec::{NaluPackaging, WireDecode};

use yams_diagnostics::{Diagnostic, ResultExt, find_source, frame};

use super::{FlvDemuxState, VideoTracks, timestamp_ns};
use crate::errors::{FlvAdapterError, FlvAdapterResult};

impl FlvDemuxState {
    pub(super) fn decode_video(
        &mut self,
        dts_ms: u32,
        header: VideoTagHeader,
        body: Bytes,
    ) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
        let mut frames = SmallVec::new();
        // Stage all tracks. Only a completely decoded tag can claim a track
        // or replace one of the committed decoder records.
        let mut ids = SmallVec::<[u8; 4]>::new();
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
                frames.extend(self.decode_track(dts_ms, 0, info, body)?);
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
                    frames.extend(self.decode_track(dts_ms, track_id, info, payload)?);
                }
            }
        }
        if !frames.is_empty()
            && let VideoTracks::Single(selected) = &mut self.video_tracks
        {
            *selected = ids.first().copied();
        }
        for (id, frame) in ids.into_iter().zip(&frames) {
            if let MediaFrame::VideoConfig { config, .. } = frame {
                self.video_configs
                    .insert(id, (config.as_ref().into(), config.nalu_length_size()));
                self.awaiting_config.remove(&id);
            }
        }
        Ok(frames)
    }

    fn decode_track(
        &self,
        dts_ms: u32,
        track_id: u8,
        info: VideoTagHeaderWithoutMultiTrack,
        body: Bytes,
    ) -> FlvAdapterResult<Option<MediaFrame>> {
        let layer_id = self
            .video_tracks
            .select(track_id, info.track_type.is_some())?;
        let timestamp_nano = timestamp_ns(dts_ms, info.timestamp_nano);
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
                        .with_reason(
                            find_source::<wire_codec::WireCodecError>(err)
                                .and_then(Diagnostic::diagnostic),
                        )
                    },
                )?;
                config.validate_parameter_sets().ctx(
                    FlvAdapterError::DecodeVideoConfig,
                    |err| {
                        frame!(
                            "flv.validate_video_config",
                            track_id,
                            dts_ms,
                            codec = codec_id.get_codec_name()
                        )
                        .with_reason(err.diagnostic())
                    },
                )?;
                Ok(Some(MediaFrame::VideoConfig {
                    timestamp_nano,
                    config: Box::new(config),
                    layer_id,
                }))
            }
            VideoPacketType::MPEG2TSSequenceStart => Err(FlvAdapterError::RemuxFailed(
                "mpeg2ts sequence start in flv is not supported".to_string(),
            )),
            VideoPacketType::SequenceEnd if body.is_empty() => Ok(None),
            _ => {
                if self.awaiting_config.contains(&track_id)
                    || self
                        .video_configs
                        .get(&track_id)
                        .is_some_and(|(codec, _)| *codec != codec_id)
                {
                    return Err(FlvAdapterError::RemuxFailed(format!(
                        "missing matching FLV video configuration for track {track_id}"
                    )));
                }
                let nalus = codec_common::video::reader::parse_nal_units_zero_copy(
                    body,
                    codec_id,
                    NaluPackaging::LengthPrefixed {
                        len_bytes: self.video_nalu_length_for(track_id),
                    },
                )
                .ctx(FlvAdapterError::DecodeVideo, |err| {
                    frame!(
                        "flv.decode_video",
                        track_id,
                        dts_ms,
                        codec = codec_id.get_codec_name()
                    )
                    .with_reason(err.diagnostic())
                })?;
                let frame_type = if info.packet_type == VideoPacketType::SequenceEnd {
                    FrameType::SequenceEnd
                } else if info.is_key_frame() || nalus.is_random_access() {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                };
                let cts_ns = i64::from(info.composition_time.unwrap_or(0)) * 1_000_000;
                let pts = timestamp_nano.checked_add_signed(cts_ns).ok_or_else(|| {
                    FlvAdapterError::RemuxFailed(format!("FLV presentation time out of range: DTS {timestamp_nano} ns, offset {cts_ns} ns"))
                })?;
                let timestamp = MediaFrameTimestamp::new(pts, timestamp_nano);
                let mut frame_info = VideoFrameInfo::new(codec_id, frame_type, timestamp);
                frame_info.layer_id = layer_id;
                Ok(Some(MediaFrame::Video {
                    frame_info,
                    payload: nalus,
                }))
            }
        }
    }
}

fn decode_config(codec_id: VideoCodecCommon, body: Bytes) -> FlvAdapterResult<VideoConfig> {
    let video_config = match codec_id {
        VideoCodecCommon::AVC => {
            let config = AvcDecoderConfigurationRecord::decode_exact(body)?;
            VideoConfig::from(config)
        }
        VideoCodecCommon::HEVC => {
            let config = HevcDecoderConfigurationRecord::decode_exact(body)?;
            VideoConfig::from(config)
        }
        VideoCodecCommon::AV1 => {
            let config = Av1CodecConfigurationRecord::decode_exact(body)?;
            VideoConfig::from(config)
        }
        VideoCodecCommon::VP8 => {
            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(&body)?;
            VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(vpcc))
        }
        VideoCodecCommon::VP9 => {
            let vpcc = VpCodecConfigurationRecord::decode_vpcc_flexible(&body)?;
            VideoConfig::Vp9(Vp9VideoConfig::from_vpcc(vpcc))
        }
        other => {
            return Err(FlvAdapterError::RemuxFailed(format!(
                "unsupported video sequence start codec in flv: {:?}",
                other
            )));
        }
    };
    Ok(video_config)
}
