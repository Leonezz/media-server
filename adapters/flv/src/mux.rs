use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioConfig, AudioFrameInfo},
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
    video_tag_header::{FrameTypeFLV, VideoTagHeader},
};
use media_core::MediaFrame;
use tracing::debug_span;
use wire_codec::{NaluPackaging, WireEncode, WireEncodeWith};

use crate::{
    errors::{FlvAdapterError, FlvAdapterResult},
    metadata,
};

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
    assert!(matches!(nalu_size_length, 1 | 2 | 4));
    let dts_ns = frame.get_decode_timestamp_ns();
    let timestamp = u32::try_from(dts_ns / 1_000_000).map_err(|_| {
        FlvAdapterError::RemuxFailed(format!("FLV timestamp out of range: {dts_ns} ns"))
    })?;
    let fraction = (dts_ns % 1_000_000) as u32;
    let mod_ex = (emit_mod_ex && fraction > 0).then_some(fraction);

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
            let _span = debug_span!("audio_config", ?frame_info).entered();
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
            let body = payload
                .encode_with_to_bytes(NaluPackaging::LengthPrefixed {
                    len_bytes: nalu_size_length,
                })
                .map_err(|err| {
                    FlvAdapterError::RemuxFailed(format!(
                        "remux from video frame to flv video tag failed: {err}"
                    ))
                })?;
            FLVTagBody::Video {
                header: video_header(frame_info, mod_ex)?,
                body,
            }
        }
        MediaFrame::VideoConfig { config, .. } => video_config(config, dts_ns, mod_ex)?,
        MediaFrame::Metadata { metadata, .. } => FLVTagBody::Script {
            value: metadata::encode_script(metadata),
        },
    };
    build_tag(timestamp, body)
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
    if info.codec_id == VideoCodecCommon::AVC {
        return Ok(VideoTagHeader::Legacy(info.try_into()?));
    }
    let fourcc = info.codec_id.try_into()?;
    let cts_ms = info
        .timestamp
        .pts_ms()
        .saturating_sub(info.timestamp.dts_ms()) as u32;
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
) -> FlvAdapterResult<FLVTagBody> {
    let frame_info = VideoFrameInfo::new(
        config.into(),
        FrameType::SequenceStart,
        MediaFrameTimestamp::with_timestamp_nano(dts_ns),
    );
    let _span = debug_span!("video_config", ?frame_info).entered();
    let header = match config {
        VideoConfig::H264(_) => VideoTagHeader::Legacy((&frame_info).try_into()?),
        _ => VideoTagHeader::Enhanced(ExVideoTagHeader::single_track(
            FrameTypeFLV::KeyFrame,
            VideoPacketType::SequenceStart,
            frame_info.codec_id.try_into()?,
            None,
            mod_ex,
        )),
    };
    let missing = |codec: &str| {
        FlvAdapterError::RemuxFailed(format!(
            "missing {codec} decoder configuration record for flv video config"
        ))
    };
    let body = match config {
        VideoConfig::H264(cfg) => cfg
            .avc_decoder_configuration_record
            .as_ref()
            .ok_or_else(|| missing("avc"))?
            .encode_to_bytes()?,
        VideoConfig::Hevc(cfg) => cfg
            .to_or_get_hvcc()
            .ok_or_else(|| missing("hevc"))?
            .encode_to_bytes()?,
        VideoConfig::Av1(cfg) => cfg.av1c.encode_to_bytes()?,
        VideoConfig::Vp8(cfg) => cfg.vpcc.into_full_box().encode_to_bytes()?,
        VideoConfig::Vp9(cfg) => cfg.vpcc.into_full_box().encode_to_bytes()?,
    };
    Ok(FLVTagBody::Video { header, body })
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
    let data_size = u32::try_from(size)
        .map_err(|_| FlvAdapterError::RemuxFailed(format!("oversize FLV payload: {size}")))?;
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
