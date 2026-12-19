use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum MoqAdapterError {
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
    UnsupportedCodec(String),
    #[error("unknown ingest track '{0}' (not declared in MSF catalog)")]
    UnknownTrack(String),
    #[error("missing or unrepresentable timestamp on track {track} at {group}/{object}")]
    Timestamp {
        track: String,
        group: u64,
        object: u64,
    },
    #[error("pre-catalog queue exceeded its object or byte budget")]
    PreCatalogLimit,
    #[error("invalid catalog: {0}")]
    Catalog(String),
}

impl MoqAdapterError {
    /// Only export reviewed identifiers and numeric coordinates from untrusted tracks.
    pub fn reason(&self) -> Reason {
        match self {
            Self::DecodeVideoObject(e) => e.diagnostic_or("moq.video_object"),
            Self::DecodeNalu(e) => e.diagnostic_or("moq.nalu"),
            Self::Io(e) => e.diagnostic_or("moq.io"),
            Self::Format(_) => reason!("moq.invalid_format"),
            Self::UnknownTrack(_) => reason!("moq.unknown_track"),
            Self::Timestamp { group, object, .. } => {
                reason!("moq.timestamp", group = *group, object = *object)
            }
            Self::PreCatalogLimit => reason!("moq.pre_catalog_limit"),
            Self::Catalog(_) => reason!("moq.invalid_catalog"),
            Self::UnsupportedCodec(_) => reason!("moq.unsupported_codec"),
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
