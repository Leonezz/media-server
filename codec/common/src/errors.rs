use thiserror::Error;
use wire_codec::WireCodecError;

use crate::audio::AudioConfig;

#[derive(Debug, Error)]
pub enum CodecCommonError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid video parameter sets: {0}")]
    InvalidParameterSets(&'static str),
    #[error("invalid codec id: {0}")]
    InvalidCodecId(u8),
    #[error("invalid nalu size length minus one: {0}")]
    InvalidNaluSizeLengthMinueOne(u8),
    #[error("parse h264 nalu failed: {0}")]
    ParseH264NaluFailed(#[from] codec_h264::errors::H264CodecError),
    #[error("hevc codec error: {0}")]
    HevcCodec(#[from] codec_hevc::errors::HevcCodecError),
    #[error("opus codec error: {0}")]
    OpusCodec(#[from] codec_opus::errors::OpusCodecError),
    #[error("vp8 codec error: {0}")]
    Vp8Codec(#[from] codec_vp8::errors::Vp8CodecError),
    #[error("vp9 codec error: {0}")]
    Vp9Codec(#[from] codec_vp9::errors::Vp9CodecError),
    #[error("av1 codec error: {0}")]
    Av1Codec(#[from] codec_av1::errors::Av1CodecError),
    #[error("write audio config failed: {0:?}, {1}")]
    WriteAudioConfigFailed(Box<AudioConfig>, String),
    #[error("invalid sampling frequency index: {0}")]
    InvalidSamplingFrequencyIndex(u8),
}

pub type CodecCommonResult<T> = Result<T, CodecCommonError>;
