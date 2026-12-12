use thiserror::Error;
use wire_codec::WireCodecError;

#[derive(Debug, Error)]
pub enum HevcCodecError {
    #[cfg(feature = "reconstruct")]
    #[error("HEVC picture reconstruction failed: {0}")]
    Reconstruction(#[from] rusty_h265::Error),

    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("empty or truncated HEVC NAL unit (requires at least 2-byte ITU-T H.265 header)")]
    TruncatedNalHeader,

    #[error("HEVC NAL unit forbidden_zero_bit is 1")]
    NonZeroForbiddenBit,

    #[error("HEVC NAL unit type {0} out of 6-bit range (0..=63)")]
    InvalidNaluType(u8),

    #[error("HEVC nuh_layer_id {0} out of 6-bit range (0..=63)")]
    InvalidLayerId(u8),

    #[error("HEVC nuh_temporal_id_plus1 {0} is invalid (ITU-T H.265 §7.4.2.2 requires 1..=7)")]
    InvalidTemporalIdPlus1(u8),

    #[error("unexpected HEVC NAL unit type {actual:?} (expected {expected:?})")]
    UnexpectedNaluType {
        expected: crate::nalu::HevcNaluType,
        actual: crate::nalu::HevcNaluType,
    },

    #[error("invalid HEVC parameter set ({context}): {reason}")]
    InvalidParameterSet {
        context: &'static str,
        reason: String,
    },

    #[error("unsupported HEVCDecoderConfigurationRecord configurationVersion: {0} (expected 1)")]
    UnsupportedHvccVersion(u8),

    #[error("invalid HEVC lengthSizeMinusOne {0} (must encode 1, 2, or 4 bytes)")]
    InvalidNaluLengthSizeMinusOne(u8),

    #[error("invalid HEVC RFC 6381 codec string: {0}")]
    InvalidCodecString(String),
}

pub type HevcCodecResult<T> = Result<T, HevcCodecError>;
