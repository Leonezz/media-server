use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum MoqAdapterError {
    #[context]
    #[error("failed to read the MSF catalog")]
    ReadCatalog,
    #[context]
    #[error("failed to apply an MSF catalog delta")]
    ApplyDelta,
    #[context]
    #[error("failed to configure an MSF track")]
    ConfigureTrack,
    #[context]
    #[error("invalid MSF audio channel count")]
    ParseChannelCount,
    #[error("MSF declares {declared} channels but codec initialization provides {actual}")]
    ChannelMismatch { declared: u8, actual: u8 },
    #[context]
    #[error("failed to decode an inline video configuration")]
    DecodeInlineVideo,
    #[context]
    #[error("failed to decode an audio object")]
    DecodeAudioObject,
    #[context]
    #[error("failed to decode a video object")]
    DecodeVideoObject,
    #[context]
    #[error("invalid video NAL unit")]
    DecodeNalu,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("moq format error: {0}")]
    Format(#[from] moq_formats::errors::MoqFormatError),
    #[error("codec common error: {0}")]
    CodecCommon(#[from] codec_common::errors::CodecCommonError),
    #[error("h264 codec error: {0}")]
    H264(#[from] codec_h264::errors::H264CodecError),
    #[error("hevc codec error: {0}")]
    Hevc(#[from] codec_hevc::errors::HevcCodecError),
    #[error("aac codec error: {0}")]
    Aac(#[from] codec_aac::errors::AACCodecError),
    #[error("opus codec error: {0}")]
    Opus(#[from] codec_opus::errors::OpusCodecError),
    #[error("vp8 codec error: {0}")]
    Vp8(#[from] codec_vp8::errors::Vp8CodecError),
    #[error("vp9 codec error: {0}")]
    Vp9(#[from] codec_vp9::errors::Vp9CodecError),
    #[error("av1 codec error: {0}")]
    Av1(#[from] codec_av1::errors::Av1CodecError),
    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("unsupported or missing codec configuration: {0}")]
    UnsupportedCodec(&'static str),
    #[error("the video codec cannot be represented by this MSF/LOC implementation")]
    UnsupportedVideoCodec,
    #[error("the audio codec cannot be represented by this MSF/LOC implementation")]
    UnsupportedAudioCodec,
    #[error("unknown ingest track at {group}/{object}")]
    UnknownTrack { group: u64, object: u64 },
    #[error("MoQ object {group}/{object} arrived after media from group {newer}")]
    LateGroup { group: u64, object: u64, newer: u64 },
    #[error("missing or unrepresentable timestamp at {group}/{object}")]
    Timestamp { group: u64, object: u64 },
    #[error("pre-catalog queue exceeded its object or byte budget")]
    PreCatalogLimit,
    #[error("out-of-order MSF subgroups exceeded the object, byte or time budget")]
    ObjectOrderLimit,
    #[error("catalog update at {group}/{object} requires a preceding object")]
    CatalogGap { group: u64, object: u64 },
    #[error("invalid catalog group: {0}")]
    InvalidCatalogGroup(&'static str),
    #[error("invalid or oversized MSF payload or conflicting compression properties")]
    InvalidCompression,
    #[error("publisher exceeded its media capacity")]
    MediaCapacity,
    #[error("publisher exhausted the group or object ID space")]
    LocationExhausted,
    #[error("catalog delta before snapshot")]
    DeltaBeforeSnapshot,
    #[error("invalid MSF catalog sequence at {group}/{object}")]
    CatalogPosition { group: u64, object: u64 },
    #[error("invalid MSF track at index {index} ({issue})")]
    InvalidTrack { index: usize, issue: &'static str },
}

impl MoqAdapterError {
    /// Only export reviewed identifiers and numeric coordinates from untrusted tracks.
    pub fn reason(&self) -> Reason {
        match self {
            Self::ReadCatalog(e) => e.diagnostic_or("moq.catalog"),
            Self::ApplyDelta(e) => e.diagnostic_or("moq.catalog_delta"),
            Self::ConfigureTrack(e) => e.diagnostic_or("moq.configure_track"),
            Self::ParseChannelCount(_) => reason!("moq.channel_count"),
            Self::ChannelMismatch { declared, actual } => reason!(
                "moq.channel_mismatch",
                declared = *declared,
                actual = *actual
            ),
            Self::DecodeAudioObject(e) => e.diagnostic_or("moq.audio_object"),
            Self::DecodeInlineVideo(e) => e.diagnostic_or("moq.inline_video"),
            Self::DecodeVideoObject(e) => e.diagnostic_or("moq.video_object"),
            Self::DecodeNalu(e) => e.diagnostic_or("moq.nalu"),
            Self::Io(e) => e.diagnostic_or("moq.io"),
            Self::Format(e) => e.diagnostic_or("moq.invalid_format"),
            Self::UnknownTrack { group, object } => {
                reason!("moq.unknown_track", group = *group, object = *object)
            }
            Self::LateGroup {
                group,
                object,
                newer,
            } => {
                reason!(
                    "moq.late_group",
                    group = *group,
                    object = *object,
                    newer = *newer
                )
            }
            Self::Timestamp { group, object } => {
                reason!("moq.timestamp", group = *group, object = *object)
            }
            Self::PreCatalogLimit => reason!("moq.pre_catalog_limit"),
            Self::ObjectOrderLimit => reason!("moq.object_order_limit"),
            Self::CatalogGap { group, object } => {
                reason!("moq.catalog_gap", group = *group, object = *object)
            }
            Self::InvalidCatalogGroup(issue) => {
                reason!("moq.invalid_catalog_group", issue = *issue)
            }
            Self::InvalidCompression => reason!("moq.invalid_compression"),
            Self::MediaCapacity => reason!("moq.media_capacity"),
            Self::LocationExhausted => reason!("moq.location_exhausted"),
            Self::DeltaBeforeSnapshot => reason!("moq.delta_before_snapshot"),
            Self::CatalogPosition { group, object } => {
                reason!("moq.catalog_position", group = *group, object = *object)
            }
            Self::InvalidTrack { index, issue } => {
                reason!("moq.invalid_track", index = *index, issue = *issue)
            }
            Self::UnsupportedCodec(issue) => reason!("moq.unsupported_codec", issue = *issue),
            Self::UnsupportedVideoCodec => reason!("moq.unsupported_video_codec"),
            Self::UnsupportedAudioCodec => reason!("moq.unsupported_audio_codec"),
            Self::Wire(e) => e.diagnostic_or("moq.wire"),
            Self::CodecCommon(e) => e.diagnostic_or("moq.codec"),
            Self::H264(e) => e.diagnostic_or("moq.h264"),
            Self::Hevc(e) => e.diagnostic_or("moq.hevc"),
            Self::Aac(e) => e.diagnostic_or("moq.aac"),
            Self::Opus(e) => e.diagnostic_or("moq.opus"),
            Self::Vp8(e) => e.diagnostic_or("moq.vp8"),
            Self::Vp9(e) => e.diagnostic_or("moq.vp9"),
            Self::Av1(e) => e.diagnostic_or("moq.av1"),
        }
    }
}

pub type MoqAdapterResult<T> = Result<T, MoqAdapterError>;
