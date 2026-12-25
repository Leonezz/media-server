use std::{io, num::TryFromIntError};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use flv_formats::tag::flv_tag_header::FLVTagType;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum FlvAdapterError {
    #[context]
    #[error("invalid FLV tag body")]
    DecodeBody,
    #[context]
    #[error("invalid FLV aggregate sub-tag")]
    DecodeAggregateTag,
    #[error("unsupported filtered FLV {tag_type:?} aggregate sub-tag at byte {offset}")]
    FilteredAggregateTag { tag_type: FLVTagType, offset: usize },
    #[context]
    #[error("invalid FLV audio configuration")]
    DecodeAudioConfig,
    #[context]
    #[error("invalid FLV video configuration")]
    DecodeVideoConfig,
    #[context]
    #[error("invalid FLV video sample")]
    DecodeVideo,
    #[context]
    #[error("FLV video configuration could not be encoded")]
    EncodeVideoConfig,
    #[context]
    #[error("video sample cannot be encoded as FLV")]
    EncodeVideo,
    #[context]
    #[error("NAL unit exceeds the declared FLV length width")]
    NaluTooLarge,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("parse flv tag failed: {0}")]
    Flv(#[from] flv_formats::errors::FLVError),
    #[error("parse h264 codec elements failed: {0}")]
    H264Codec(#[from] codec_h264::errors::H264CodecError),
    #[error("parse hevc codec elements failed: {0}")]
    HevcCodec(#[from] codec_hevc::errors::HevcCodecError),
    #[error("parse aac codec elements failed: {0}")]
    AacCodec(#[from] codec_aac::errors::AACCodecError),
    #[error("parse opus codec elements failed: {0}")]
    OpusCodec(#[from] codec_opus::errors::OpusCodecError),
    #[error("parse vp8 codec elements failed: {0}")]
    Vp8Codec(#[from] codec_vp8::errors::Vp8CodecError),
    #[error("parse av1 codec elements failed: {0}")]
    Av1Codec(#[from] codec_av1::errors::Av1CodecError),
    #[error("codec common error: {0}")]
    CodecCommon(#[from] codec_common::errors::CodecCommonError),
    #[error("multiple FLV {0} tracks cannot be represented by this output")]
    MultipleTracks(&'static str),
    #[error("FLV video requires a matching {codec:?} sequence header")]
    VideoConfigRequired {
        codec: VideoCodecCommon,
        configured: Option<VideoCodecCommon>,
        track_id: Option<u8>,
    },
    #[error("missing FLV NAL length declaration for {0:?}")]
    MissingNaluLength(VideoCodecCommon),
    #[error("missing FLV decoder configuration record for {0:?}")]
    MissingDecoderRecord(VideoCodecCommon),
    #[error("invalid FLV NAL length width of {0} bytes")]
    InvalidNaluWidth(u8),
    #[error("FLV video declares {declared:?} but carries {actual:?}")]
    VideoCodecMismatch {
        declared: VideoCodecCommon,
        actual: VideoCodecCommon,
    },
    #[error("FLV tag body length {bytes} cannot be represented as u32")]
    BodyLengthOverflow {
        bytes: usize,
        source: TryFromIntError,
    },
    #[error("FLV startup would retain {frames} headers ({bytes} bytes) before the first sample")]
    StartupLimit { frames: usize, bytes: usize },
    #[error("FLV {tag_type:?} tag exceeds the 24-bit data size with at least {bytes} bytes")]
    TagTooLarge { tag_type: FLVTagType, bytes: usize },
    #[error("FLV timestamp {timestamp_ms} ms precedes stream origin {origin_ms} ms")]
    BeforeFlvOrigin { timestamp_ms: i64, origin_ms: i64 },
    #[error("RTMP timestamp {timestamp_ms} cannot be extended from {previous_ms} ms")]
    InvalidRtmpTimestamp { previous_ms: u64, timestamp_ms: u32 },
    #[error("media time at {dts_ms} ms plus {offset_ns} ns exceeds the nanosecond clock")]
    MediaTimeOverflow { dts_ms: u64, offset_ns: u64 },
    #[error(
        "FLV decode timestamp of {dts_ns} ns exceeds the signed millisecond range relative to {origin_ms} ms"
    )]
    TimestampOutOfRange {
        dts_ns: u64,
        origin_ms: u64,
        source: TryFromIntError,
    },
    #[error("FLV composition time of {cts_ms} ms exceeds signed 24-bit range")]
    CompositionTimeOutOfRange { cts_ms: i64 },
    #[error(
        "FLV presentation time out of range on track {track_id} at {dts_ns} ns with offset {offset_ns} ns"
    )]
    PresentationTimeOutOfRange {
        track_id: u8,
        dts_ns: u64,
        offset_ns: i64,
    },
    #[error("unsupported FLV MPEG-2 TS sequence header on track {track_id}")]
    UnsupportedMpeg2Ts { track_id: u8 },
    #[error("unsupported FLV audio codec {0:?} for this delivery")]
    UnsupportedAudioCodec(AudioCodecCommon),
    #[error("FLV audio configuration disagrees with {0:?} media")]
    AudioConfigMismatch(AudioCodecCommon),
    #[error("FLV audio tag exceeds {limit} frames")]
    AudioFrameLimit { limit: usize },
    #[error("unsupported FLV audio sequence header for {0:?}")]
    UnsupportedAudioConfig(AudioCodecCommon),
    #[error("unsupported FLV video sequence header for {0:?}")]
    UnsupportedVideoConfig(VideoCodecCommon),
}

pub(crate) const MAX_TAG_DATA_BYTES: usize = 0xff_ffff;

impl Diagnostic for FlvAdapterError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::DecodeBody(e)
            | Self::DecodeAggregateTag(e)
            | Self::DecodeAudioConfig(e)
            | Self::DecodeVideoConfig(e)
            | Self::DecodeVideo(e)
            | Self::EncodeVideoConfig(e)
            | Self::EncodeVideo(e)
            | Self::NaluTooLarge(e) => e.diagnostic(),
            Self::Io(e) => e.diagnostic(),
            Self::Flv(e) => e.diagnostic(),
            Self::H264Codec(e) => e.diagnostic(),
            Self::HevcCodec(e) => e.diagnostic(),
            Self::AacCodec(e) => e.diagnostic(),
            Self::OpusCodec(e) => e.diagnostic(),
            Self::Vp8Codec(e) => e.diagnostic(),
            Self::Av1Codec(e) => e.diagnostic(),
            Self::CodecCommon(e) => e.diagnostic(),
            Self::MultipleTracks(_) => Some(reason!("flv.multiple_tracks")),
            Self::FilteredAggregateTag { tag_type, offset } => Some(reason!(
                "flv.filtered_aggregate_tag",
                tag_type = u8::from(*tag_type),
                offset = *offset
            )),
            Self::VideoConfigRequired {
                codec,
                configured,
                track_id,
            } => {
                let mut reason =
                    reason!("flv.video_config_required", codec = codec.get_codec_name());
                if let Some(active) = configured {
                    reason = reason.field("configured", active.get_codec_name());
                }
                if let Some(id) = track_id {
                    reason = reason.field("track_id", *id);
                }
                Some(reason)
            }
            Self::MissingNaluLength(codec) => Some(reason!(
                "flv.missing_nalu_length",
                codec = codec.get_codec_name()
            )),
            Self::MissingDecoderRecord(codec) => Some(reason!(
                "flv.missing_decoder_record",
                codec = codec.get_codec_name()
            )),
            Self::InvalidNaluWidth(width) => Some(reason!("flv.nalu_width", len_bytes = *width)),
            Self::VideoCodecMismatch { declared, actual } => Some(reason!(
                "flv.video_codec_mismatch",
                declared = declared.get_codec_name(),
                actual = actual.get_codec_name()
            )),
            Self::BodyLengthOverflow { bytes, .. } => {
                Some(reason!("flv.body_length", bytes = *bytes, max = u32::MAX))
            }
            Self::StartupLimit { frames, bytes } => Some(reason!(
                "flv.startup_limit",
                frames = *frames,
                bytes = *bytes
            )),
            Self::TagTooLarge { tag_type, bytes } => Some(reason!(
                "flv.tag_too_large",
                tag_type = u8::from(*tag_type),
                bytes = *bytes,
                max = MAX_TAG_DATA_BYTES
            )),
            Self::BeforeFlvOrigin {
                timestamp_ms,
                origin_ms,
            } => Some(reason!(
                "flv.before_origin",
                timestamp_ms = *timestamp_ms,
                origin_ms = *origin_ms
            )),
            Self::InvalidRtmpTimestamp {
                previous_ms,
                timestamp_ms,
            } => Some(reason!(
                "rtmp.timestamp",
                previous_ms = *previous_ms,
                timestamp_ms = *timestamp_ms
            )),
            Self::MediaTimeOverflow { dts_ms, offset_ns } => Some(reason!(
                "flv.media_time_overflow",
                dts_ms = *dts_ms,
                offset_ns = *offset_ns
            )),
            Self::TimestampOutOfRange {
                dts_ns, origin_ms, ..
            } => Some(reason!(
                "flv.timestamp",
                dts_ns = *dts_ns,
                origin_ms = *origin_ms,
                max_ms = i32::MAX
            )),
            Self::CompositionTimeOutOfRange { cts_ms } => Some(reason!(
                "flv.composition_time",
                cts_ms = *cts_ms,
                min_ms = -8_388_608,
                max_ms = 8_388_607
            )),
            Self::PresentationTimeOutOfRange {
                track_id,
                dts_ns,
                offset_ns,
            } => Some(reason!(
                "flv.presentation_time",
                track_id = *track_id,
                dts_ns = *dts_ns,
                offset_ns = *offset_ns
            )),
            Self::UnsupportedMpeg2Ts { track_id } => {
                Some(reason!("flv.unsupported_mpeg2ts", track_id = *track_id))
            }
            Self::UnsupportedAudioCodec(codec) => Some(reason!(
                "flv.unsupported_audio_codec",
                codec = codec.get_codec_name()
            )),
            Self::AudioConfigMismatch(codec) => Some(reason!(
                "flv.audio_config_mismatch",
                codec = codec.get_codec_name()
            )),
            Self::AudioFrameLimit { limit } => {
                Some(reason!("flv.audio_frame_limit", limit = *limit))
            }
            Self::UnsupportedAudioConfig(codec) => Some(reason!(
                "flv.unsupported_audio_config",
                codec = codec.get_codec_name()
            )),
            Self::UnsupportedVideoConfig(codec) => Some(reason!(
                "flv.unsupported_video_config",
                codec = codec.get_codec_name()
            )),
        }
    }
}

pub type FlvAdapterResult<T> = Result<T, FlvAdapterError>;
