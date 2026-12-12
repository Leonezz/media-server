use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;

#[derive(Debug, Error)]
pub enum H264CodecError {
    #[cfg(feature = "reconstruct")]
    #[error("AVC macroblock decoding failed: {0}")]
    Reconstruction(#[from] h264r_common::error::Error),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("forbidden_zero_bit set in nalu header: 0x{0:02x}")]
    ForbiddenZeroBitSet(u8),
    #[error("unknown nalu type: {0}")]
    UnknownNaluType(u8),
    #[error("invalid Exp-Golomb code: {0}")]
    InvalidExpGolombCode(String),
    #[error("syntax error: {0}")]
    SyntaxError(String),
    #[error("unknown video format: {0}")]
    UnknownVideoFormat(u8),
    #[error("unknown chroma format idc: {0}")]
    UnknownChromaFormatIdc(u8),
    #[error("unknown avc decoder configuration version: {0}")]
    UnknownAvcDecoderConfigurationVersion(u8),
    #[error("invalid length size minus one: {0}")]
    InvalidLengthSizeMinusOne(u8),
}

pub type H264CodecResult<T> = Result<T, H264CodecError>;
