use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum HevcCodecError {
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

    #[error("HEVC {field} of {bits} bits cannot be represented in hvcC")]
    HvccBitDepth {
        field: &'static str,
        bits: u8,
        origin: yams_diagnostics::SourceLocation,
    },
    #[context]
    #[error("HEVC decoder record exceeds its wire length field")]
    HvccLength,
    #[error("unsupported HEVCDecoderConfigurationRecord configurationVersion: {0} (expected 1)")]
    UnsupportedHvccVersion(u8),

    #[error("invalid HEVC lengthSizeMinusOne {0} (must encode 1, 2, or 4 bytes)")]
    InvalidNaluLengthSizeMinusOne(u8),

    #[error("invalid HEVC RFC 6381 codec string: {0}")]
    InvalidCodecString(#[from] wire_codec::TextFieldError),
}

impl Diagnostic for HevcCodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::InvalidCodecString(ref e) => {
                return e.diagnostic().map(|r| r.field("codec", "hevc"));
            }
            Self::TruncatedNalHeader => reason!("hevc.truncated_nal_header"),
            Self::NonZeroForbiddenBit => reason!("hevc.forbidden_bit"),
            Self::InvalidNaluType(value) => reason!("hevc.nalu_type", value),
            Self::InvalidLayerId(layer_id) => reason!("hevc.layer_id", layer_id),
            Self::InvalidTemporalIdPlus1(temporal_id_plus_one) => {
                reason!("hevc.temporal_id", temporal_id_plus_one)
            }
            Self::UnexpectedNaluType { expected, actual } => reason!(
                "hevc.unexpected_nalu_type",
                expected = u8::from(expected),
                actual = u8::from(actual)
            ),
            Self::InvalidParameterSet { context, .. } => {
                let field = match context {
                    "SPS chroma_format_idc" => "sps.chroma_format_idc",
                    "SPS pic_width_in_luma_samples" => "sps.pic_width_in_luma_samples",
                    "SPS pic_height_in_luma_samples" => "sps.pic_height_in_luma_samples",
                    other => other,
                };
                reason!("hevc.parameter_set", field)
            }
            Self::HvccBitDepth {
                field,
                bits,
                origin,
            } => reason!("hevc.hvcc_bit_depth", field, bits, max = 15u8).with_origin(origin),
            Self::HvccLength(ref e) => e.diagnostic_or("hevc.hvcc_length"),
            Self::UnsupportedHvccVersion(version) => reason!("hevc.config_version", version),
            Self::InvalidNaluLengthSizeMinusOne(length_minus_one) => {
                reason!("hevc.length_size", length_minus_one)
            }
        })
    }
}

pub type HevcCodecResult<T> = Result<T, HevcCodecError>;
