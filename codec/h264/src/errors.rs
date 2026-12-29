use std::{io, num::TryFromIntError};

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, SourceLocation, reason};

#[derive(Debug, Error)]
pub enum H264CodecError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("forbidden_zero_bit set in nalu header: 0x{0:02x}")]
    ForbiddenZeroBitSet(u8),
    #[error("unknown nalu type: {0}")]
    UnknownNaluType(u8),
    #[error("invalid AVC parameter set field {field}")]
    ParameterField { field: &'static str },
    #[error("invalid AVC parameter set escape at byte {offset}")]
    ParameterEscape { offset: usize },
    #[error("missing H.264 PPS #{id} for slice header")]
    MissingPps { id: u8 },
    #[error("H.264 PPS #{id} is incompatible with the current SPS #{sps_id}")]
    IncompatiblePps { id: u8, sps_id: u8 },
    #[error("PPS requires unavailable SPS {id}")]
    MissingSps { id: u8 },
    #[error("AVC {field} value {actual} outside {min}..={max}", min = u8::MIN, max = u8::MAX)]
    UnsignedByteRange {
        field: &'static str,
        actual: u64,
        origin: SourceLocation,
        #[source]
        source: TryFromIntError,
    },
    #[error("AVC {field} value {actual} outside {min}..={max}", min = i8::MIN, max = i8::MAX)]
    SignedByteRange {
        field: &'static str,
        actual: i64,
        origin: SourceLocation,
        #[source]
        source: TryFromIntError,
    },
    #[error("invalid Exp-Golomb code: {0}")]
    InvalidExpGolombCode(String),
    #[error("syntax error: {0}")]
    SyntaxError(String),
    #[error("unknown chroma format idc: {0}")]
    UnknownChromaFormatIdc(u8),
    #[error("unknown avc decoder configuration version: {0}")]
    UnknownAvcDecoderConfigurationVersion(u8),
    #[error("invalid length size minus one: {0}")]
    InvalidLengthSizeMinusOne(u8),
}

impl Diagnostic for H264CodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::ForbiddenZeroBitSet(_) => reason!("h264.forbidden_bit"),
            Self::ParameterField { field } => reason!("h264.parameter_field", field),
            Self::ParameterEscape { offset } => reason!("h264.parameter_escape", offset),
            Self::MissingPps { id } => reason!("h264.missing_pps", id),
            Self::IncompatiblePps { id, sps_id } => reason!("h264.incompatible_pps", id, sps_id),
            Self::MissingSps { id } => reason!("h264.missing_sps", id),
            Self::UnknownNaluType(kind) => reason!("h264.nalu_type", kind),
            Self::UnsignedByteRange {
                field,
                actual,
                origin,
                ..
            } => reason!(
                "h264.ue_u8_range",
                field,
                actual,
                min = u8::MIN,
                max = u8::MAX
            )
            .with_origin(origin),
            Self::SignedByteRange {
                field,
                actual,
                origin,
                ..
            } => reason!(
                "h264.se_i8_range",
                field,
                actual,
                min = i8::MIN,
                max = i8::MAX
            )
            .with_origin(origin),
            Self::InvalidExpGolombCode(_) => reason!("h264.exp_golomb"),
            Self::SyntaxError(_) => reason!("h264.syntax"),
            Self::UnknownChromaFormatIdc(idc) => reason!("h264.chroma_format", idc),
            Self::UnknownAvcDecoderConfigurationVersion(version) => {
                reason!("h264.config_version", version)
            }
            Self::InvalidLengthSizeMinusOne(length_minus_one) => {
                reason!("h264.nalu_width", length_minus_one)
            }
        })
    }
}

pub type H264CodecResult<T> = Result<T, H264CodecError>;
