use std::io;
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, find_source, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum FlvAdapterError {
    #[context]
    #[error("invalid FLV tag body")]
    DecodeBody,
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
    #[error("video sample cannot be encoded as FLV")]
    EncodeVideo,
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
    #[error("remux failed: {0}")]
    RemuxFailed(String),
}

impl Diagnostic for FlvAdapterError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::DecodeBody(e)
            | Self::DecodeAudioConfig(e)
            | Self::DecodeVideoConfig(e)
            | Self::DecodeVideo(e)
            | Self::EncodeVideo(e) => e.diagnostic(),
            Self::Io(e) => e.diagnostic(),
            Self::Flv(e) => e.diagnostic(),
            Self::H264Codec(e) => find_source::<wire_codec::WireCodecError>(e)
                .and_then(Diagnostic::diagnostic)
                .or_else(|| Some(reason!("flv.h264"))),
            Self::HevcCodec(e) => e.diagnostic(),
            Self::AacCodec(e) => e.diagnostic(),
            Self::OpusCodec(e) => e.diagnostic(),
            Self::Vp8Codec(e) => e.diagnostic(),
            Self::Av1Codec(e) => e.diagnostic(),
            Self::CodecCommon(e) => e.diagnostic(),
            Self::MultipleTracks(_) => Some(reason!("flv.multiple_tracks")),
            Self::RemuxFailed(_) => Some(reason!("flv.remux")),
        }
    }
}

pub type FlvAdapterResult<T> = Result<T, FlvAdapterError>;
