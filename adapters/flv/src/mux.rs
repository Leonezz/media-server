use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioConfig, AudioFrameInfo},
    errors::CodecCommonError,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo},
};
use flv_formats::tag::{
    FLVTag,
    audio_tag_header::{AudioTagHeader, LegacyAudioTagHeader},
    enhanced::{
        ex_audio::ex_audio_header::ExAudioTagHeader,
        ex_video::ex_video_header::{ExVideoTagHeader, VideoFourCC, VideoPacketType},
    },
    flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
    flv_tag_header::{FLVTagHeader, FLVTagType},
    video_tag_header::{
        AVCPacketType, CodecID, FrameTypeFLV, LegacyVideoTagHeader, VideoTagHeader,
    },
};
use media_core::MediaFrame;
use wire_codec::{NaluPackaging, WireCodecError, WireEncode, WireEncodeWith};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{FlvAdapterError, FlvAdapterResult, MAX_TAG_DATA_BYTES},
    metadata,
};

/// One output stream has a single active video sequence header. A failed
/// reconfiguration preserves the last committed plan but fences subsequent
/// samples until the publisher identifies their configuration again.
#[derive(Debug, Default, Clone)]
pub struct FlvMuxState {
    video: Option<(VideoCodecCommon, Option<u8>)>,
    awaiting_config: bool,
}

impl FlvMuxState {
    pub fn mux(&mut self, frame: &MediaFrame, emit_mod_ex: bool) -> FlvAdapterResult<FLVTag> {
        let width = match frame {
            MediaFrame::VideoConfig { config, .. } => {
                self.awaiting_config = true;
                let (tag, width) = encode_frame(frame, 4, emit_mod_ex)?;
                self.video = Some((config.as_ref().into(), width));
                self.awaiting_config = false;
                return Ok(tag);
            }
            MediaFrame::Video { frame_info, .. } => {
                let codec = frame_info.codec_id;
                if self.awaiting_config || self.video.is_some_and(|(active, _)| active != codec) {
                    return Err(FlvAdapterError::VideoConfigRequired {
                        codec,
                        configured: self.video.map(|(active, _)| active),
                        track_id: None,
                    });
                }
                match codec {
                    VideoCodecCommon::AVC | VideoCodecCommon::HEVC => self
                        .video
                        .and_then(|(_, width)| width)
                        .ok_or(FlvAdapterError::MissingNaluLength(codec))?,
                    _ => 4,
                }
            }
            _ => 4,
        };
        media_frame_to_flv_tag_with_options(frame, width, emit_mod_ex)
    }
}

pub fn media_frame_to_flv_tag(
    frame: &MediaFrame,
    nalu_size_length: u8,
) -> FlvAdapterResult<FLVTag> {
    media_frame_to_flv_tag_with_options(frame, nalu_size_length, true)
}

pub fn media_frame_to_flv_tag_with_options(
    frame: &MediaFrame,
    nalu_size_length: u8,
    emit_mod_ex: bool,
) -> FlvAdapterResult<FLVTag> {
    encode_frame(frame, nalu_size_length, emit_mod_ex).map(|(tag, _)| tag)
}

// The new width is returned by the exact record serialized into the tag.
fn encode_frame(
    frame: &MediaFrame,
    nalu_size_length: u8,
    emit_mod_ex: bool,
) -> FlvAdapterResult<(FLVTag, Option<u8>)> {
    if !matches!(nalu_size_length, 1 | 2 | 4) {
        return Err(FlvAdapterError::InvalidNaluWidth(nalu_size_length));
    }
    let dts_ns = frame.get_decode_timestamp_ns();
    let timestamp = u32::try_from(dts_ns / 1_000_000)
        .map_err(|source| FlvAdapterError::TimestampOutOfRange { dts_ns, source })?;
    let fraction = (dts_ns % 1_000_000) as u32;
    let mod_ex = (emit_mod_ex && fraction > 0).then_some(fraction);

    let mut declared_width = None;
    let body = match frame {
        MediaFrame::Audio {
            frame_info,
            payload,
        } => FLVTagBody::Audio {
            header: audio_header(frame_info, mod_ex)?,
            body: payload.clone(),
        },
        MediaFrame::AudioConfig {
            audio_format,
            config,
            ..
        } => {
            let frame_info = AudioFrameInfo::new(
                config.as_ref().into(),
                FrameType::SequenceStart,
                audio_format.sample_rate,
                audio_format.sample_format,
                audio_format.channels,
                dts_ns,
            );
            FLVTagBody::Audio {
                header: audio_header(&frame_info, mod_ex)?,
                body: match config.as_ref() {
                    AudioConfig::AAC(asc) => asc.to_bytes()?,
                    AudioConfig::Opus(opus) => opus.to_opus_head()?.encode_to_bytes()?,
                },
            }
        }
        MediaFrame::Video {
            frame_info,
            payload,
        } => {
            if payload.codec_id() != frame_info.codec_id {
                return Err(FlvAdapterError::VideoCodecMismatch {
                    declared: frame_info.codec_id,
                    actual: payload.codec_id(),
                });
            }
            let header = video_header(frame_info, mod_ex)?;
            let bytes = payload.bytes_cnt(nalu_size_length as usize);
            if bytes > MAX_TAG_DATA_BYTES {
                return Err(FlvAdapterError::TagTooLarge {
                    tag_type: FLVTagType::Video,
                    bytes,
                });
            }
            let encoded = payload.encode_with_to_bytes(NaluPackaging::LengthPrefixed {
                len_bytes: nalu_size_length,
            });
            // Only the length-prefix preflight can reject a NAL without
            // invalidating the active plan. Nested codec errors stay fatal.
            let operation = match &encoded {
                Err(CodecCommonError::Wire(WireCodecError::LengthOverflow { .. })) => {
                    FlvAdapterError::NaluTooLarge
                }
                _ => FlvAdapterError::EncodeVideo,
            };
            let body = encoded.ctx(operation, |err| {
                frame!(
                    "flv.encode_video",
                    dts_ns,
                    len_bytes = nalu_size_length,
                    codec = frame_info.codec_id.get_codec_name()
                )
                .with_reason(err.diagnostic())
            })?;
            FLVTagBody::Video { header, body }
        }
        MediaFrame::VideoConfig { config, .. } => {
            let (body, width) = video_config(config, dts_ns, mod_ex).ctx(
                FlvAdapterError::EncodeVideoConfig,
                |error| {
                    frame!(
                        "flv.encode_video_config",
                        dts_ns,
                        codec = VideoCodecCommon::from(config.as_ref()).get_codec_name()
                    )
                    .with_reason(error.diagnostic())
                },
            )?;
            declared_width = width;
            body
        }
        MediaFrame::Metadata { metadata, .. } => FLVTagBody::Script {
            value: metadata::encode_script(metadata),
        },
    };
    Ok((build_tag(timestamp, body)?, declared_width))
}

fn audio_header(info: &AudioFrameInfo, mod_ex: Option<u32>) -> FlvAdapterResult<AudioTagHeader> {
    if let Ok(header) = LegacyAudioTagHeader::try_from(info) {
        return Ok(AudioTagHeader::Legacy(header));
    }
    Ok(AudioTagHeader::Enhanced(ExAudioTagHeader::single_track(
        info.frame_type.try_into()?,
        info.codec_id.try_into()?,
        mod_ex,
    )))
}

fn video_header(info: &VideoFrameInfo, mod_ex: Option<u32>) -> FlvAdapterResult<VideoTagHeader> {
    // Both values are u64 nanoseconds divided by 1_000_000, so even
    // the largest possible signed difference fits in i64 milliseconds.
    let cts_ms = info.timestamp.pts_ms() as i64 - info.timestamp.dts_ms() as i64;
    if !(-8_388_608..=8_388_607).contains(&cts_ms) {
        return Err(FlvAdapterError::CompositionTimeOutOfRange { cts_ms });
    }
    let cts_ms = cts_ms as i32;
    if info.codec_id == VideoCodecCommon::AVC {
        return Ok(VideoTagHeader::Legacy(LegacyVideoTagHeader {
            codec_id: CodecID::AVC,
            frame_type: info.frame_type.into(),
            video_command: None,
            avc_packet_type: Some(match info.frame_type {
                FrameType::SequenceStart => AVCPacketType::SequenceHeader,
                FrameType::SequenceEnd => AVCPacketType::EndOfSequence,
                FrameType::KeyFrame | FrameType::CodedFrames => AVCPacketType::NALU,
            }),
            composition_time: Some(cts_ms),
        }));
    }
    let fourcc = info.codec_id.try_into()?;
    let (packet_type, composition_time) = match fourcc {
        VideoFourCC::AVC | VideoFourCC::HEVC if cts_ms == 0 => {
            (VideoPacketType::CodedFramesX, None)
        }
        VideoFourCC::AVC | VideoFourCC::HEVC => (VideoPacketType::CodedFrames, Some(cts_ms)),
        VideoFourCC::VP8 | VideoFourCC::VP9 | VideoFourCC::AV1 => {
            (VideoPacketType::CodedFrames, None)
        }
    };
    Ok(VideoTagHeader::Enhanced(ExVideoTagHeader::single_track(
        info.frame_type.into(),
        packet_type,
        fourcc,
        composition_time,
        mod_ex,
    )))
}

fn video_config(
    config: &VideoConfig,
    dts_ns: u64,
    mod_ex: Option<u32>,
) -> FlvAdapterResult<(FLVTagBody, Option<u8>)> {
    config.validate_parameter_sets()?;
    let frame_info = VideoFrameInfo::new(
        config.into(),
        FrameType::SequenceStart,
        MediaFrameTimestamp::with_timestamp_nano(dts_ns),
    );
    let header = match config {
        VideoConfig::H264(_) => video_header(&frame_info, mod_ex)?,
        _ => VideoTagHeader::Enhanced(ExVideoTagHeader::single_track(
            FrameTypeFLV::KeyFrame,
            VideoPacketType::SequenceStart,
            frame_info.codec_id.try_into()?,
            None,
            mod_ex,
        )),
    };
    let missing = || FlvAdapterError::MissingDecoderRecord(frame_info.codec_id);
    let (body, width) = match config {
        VideoConfig::H264(cfg) => {
            let record = cfg
                .avc_decoder_configuration_record
                .as_ref()
                .ok_or_else(missing)?;
            (
                record.encode_to_bytes()?,
                Some(record.length_size_minus_one + 1),
            )
        }
        VideoConfig::Hevc(cfg) => {
            let record = cfg.to_or_get_hvcc()?.ok_or_else(missing)?;
            (
                record.encode_to_bytes()?,
                Some(record.length_size.byte_len()),
            )
        }
        VideoConfig::Av1(cfg) => (cfg.av1c.encode_to_bytes()?, None),
        VideoConfig::Vp8(cfg) => (cfg.vpcc.into_full_box().encode_to_bytes()?, None),
        VideoConfig::Vp9(cfg) => (cfg.vpcc.into_full_box().encode_to_bytes()?, None),
    };
    Ok((FLVTagBody::Video { header, body }, width))
}

fn build_tag(timestamp: u32, body: FLVTagBody) -> FlvAdapterResult<FLVTag> {
    let (tag_type, size) = match &body {
        FLVTagBody::Audio { header, body } => {
            let len = match header {
                AudioTagHeader::Legacy(h) => h.encoded_len(),
                AudioTagHeader::Enhanced(h) => h.encoded_len()?,
            };
            (FLVTagType::Audio, len + body.len())
        }
        FLVTagBody::Video { header, body } => {
            let len = match header {
                VideoTagHeader::Legacy(h) => h.encoded_len(),
                VideoTagHeader::Enhanced(h) => h.encoded_len()?,
            };
            (FLVTagType::Video, len + body.len())
        }
        FLVTagBody::Script { value } => (
            FLVTagType::Script,
            value
                .iter()
                .map(amf_formats::amf0::Value::encoded_len)
                .sum(),
        ),
    };
    if size > MAX_TAG_DATA_BYTES {
        return Err(FlvAdapterError::TagTooLarge {
            tag_type,
            bytes: size,
        });
    }
    let data_size = size as u32;
    Ok(FLVTag {
        tag_header: FLVTagHeader {
            tag_type,
            data_size,
            timestamp,
            filter_enabled: false,
        },
        body_with_filter: FLVTagBodyWithFilter { filter: None, body },
    })
}
