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
        match header {
            VideoTagHeader::Legacy(legacy) => {
                frames.extend(self.decode_track(dts_ms, 0, (&legacy).into(), body)?);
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
                let mut track_ids: SmallVec<[u8; 4]> = ex.tracks.keys().copied().collect();
                track_ids.sort_unstable();
                frames.reserve(track_ids.len());
                for track_id in track_ids {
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
        Ok(frames)
    }

    fn decode_track(
        &mut self,
        dts_ms: u32,
        track_id: u8,
        info: VideoTagHeaderWithoutMultiTrack,
        body: Bytes,
    ) -> FlvAdapterResult<Option<MediaFrame>> {
        let layer_id = self
            .video_tracks
            .select(track_id, info.track_type.is_some())?;
        if info.frame_type == FrameTypeFLV::CommandFrame {
            return Ok(None);
        }
        let timestamp_nano = timestamp_ns(dts_ms, info.timestamp_nano);
        let codec_id = info.codec_id;
        match info.packet_type {
            VideoPacketType::SequenceStart => {
                let config = decode_config(codec_id, body)?;
                if let Some(len) = config.nalu_length_size() {
                    self.video_nalu_lengths.insert(track_id, len);
                }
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
                let nalus = codec_common::video::reader::parse_nal_units_zero_copy(
                    body,
                    codec_id,
                    NaluPackaging::LengthPrefixed {
                        len_bytes: self.video_nalu_length_for(track_id),
                    },
                )
                .map_err(|err| {
                    FlvAdapterError::RemuxFailed(format!(
                        "demux video nalus for codec id: {:?} failed: {}",
                        codec_id, err
                    ))
                })?;
                let frame_type = if info.packet_type == VideoPacketType::SequenceEnd {
                    FrameType::SequenceEnd
                } else if info.is_key_frame() || nalus.has_idr() {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                };
                let mut timestamp = MediaFrameTimestamp::with_timestamp_nano(timestamp_nano);
                timestamp.apply_offset_ms(u64::from(info.composition_time.unwrap_or(0)));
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
            let config = AvcDecoderConfigurationRecord::decode_from_bytes(body)?;
            VideoConfig::from(config)
        }
        VideoCodecCommon::HEVC => {
            let config = HevcDecoderConfigurationRecord::decode_from_bytes(body)?;
            VideoConfig::from(config)
        }
        VideoCodecCommon::AV1 => {
            let config = Av1CodecConfigurationRecord::decode_from_bytes(body)?;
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
    tracing::debug!("got video config: {:#?}", video_config);
    Ok(video_config)
}
