use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

use crate::obu::Av1ObuType;

#[with_context]
#[derive(Debug, Error)]
pub enum Av1CodecError {
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("AV1 OBU forbidden_bit must be 0")]
    NonZeroObuForbiddenBit,
    #[error("invalid AV1 4-bit OBU type: {0}")]
    InvalidObuType(u8),
    #[error("AV1 OBU leb128 size {0} exceeds 32-bit conformance limit")]
    InvalidObuSizeOverflow(u64),
    #[error("AV1 metadata_type {0} exceeds 32-bit conformance limit")]
    InvalidMetadataType(u64),
    #[error("truncated AV1 OBU: declared {declared_len} bytes, only {remaining} remaining")]
    TruncatedObu {
        declared_len: usize,
        remaining: usize,
        #[source]
        source: WireCodecError,
    },
    #[error("unexpected AV1 OBU type: expected {expected:?}, got {actual:?}")]
    UnexpectedObuType {
        expected: Av1ObuType,
        actual: Av1ObuType,
    },
    #[error("invalid AV1 seq_profile {0} (expected 0..=2)")]
    InvalidProfile(u8),
    #[error("invalid AV1 seq_level_idx {0} (expected 0..=31)")]
    InvalidLevel(u8),
    #[error("invalid AV1 3-bit temporal_id {0} (expected 0..=7)")]
    InvalidTemporalId(u8),
    #[error("invalid AV1 2-bit spatial_id {0} (expected 0..=3)")]
    InvalidSpatialId(u8),
    #[error("invalid AV1 operating point index {0} (expected 0..=31)")]
    InvalidOperatingPointIndex(u8),
    #[error("AV1 operating point {index} is not one of the {declared} declared points")]
    UndeclaredOperatingPoint { index: u8, declared: usize },
    #[error("invalid AV1 12-bit operating_point_idc {0}")]
    InvalidOperatingPointIdc(u16),
    #[error("AV1 operating point {index} repeats operating_point_idc {mask:#05x}")]
    DuplicateOperatingPointIdc { index: usize, mask: u16 },
    #[error("invalid AV1 4-bit initial_display_delay_minus_1 {0} (expected 0..=15)")]
    InvalidInitialDisplayDelay(u8),
    #[error("AV1 High tier is forbidden for seq_level_idx {0} (< 8 / Level 4.0)")]
    InvalidHighTierForLowLevel(u8),
    #[error("AV1 OBU_FRAME cannot use show_existing_frame")]
    ShowExistingInFrame,
    #[error("invalid AV1 frame header at {field}: {reason}")]
    InvalidFrameHeader {
        field: &'static str,
        reason: &'static str,
    },
    #[error("AV1 reference slot {slot} is unavailable")]
    MissingReference { slot: u8 },
    #[error("invalid AV1 tile group at {field}: {reason}")]
    InvalidTileGroup {
        field: &'static str,
        reason: &'static str,
    },
    #[error("invalid AV1 trailing bits at {field}")]
    InvalidTrailingBits { field: &'static str },
    #[error("invalid AV1 sequence header ({context}): {reason}")]
    InvalidSequenceHeader {
        context: &'static str,
        reason: String,
    },
    #[context]
    #[error("invalid OBU in AV1 stream")]
    StreamObu,
    #[error("AV1 stream exceeds the limit of {max} OBUs")]
    ObuLimit { max: u32 },
    #[error("av1C field {field} disagrees with the sequence header")]
    ConfigurationMismatch { field: &'static str },
    #[error("invalid config OBU {index} at offset {offset}: {reason}")]
    InvalidConfigObu {
        index: usize,
        offset: usize,
        reason: &'static str,
    },
    #[error("invalid av1C marker bit (expected 1, got {0})")]
    InvalidAv1cMarker(u8),
    #[error("unsupported av1C version {0} (expected 1)")]
    UnsupportedAv1cVersion(u8),
    #[error("invalid AV1 RFC 6381 codec string: {0}")]
    InvalidCodecString(#[from] wire_codec::TextFieldError),
}

impl Diagnostic for Av1CodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::InvalidCodecString(ref e) => {
                return e.diagnostic().map(|r| r.field("codec", "av1"));
            }
            Self::NonZeroObuForbiddenBit => reason!("av1.obu_forbidden_bit"),
            Self::InvalidObuType(value) => reason!("av1.obu_type", value),
            Self::InvalidObuSizeOverflow(bytes) => reason!("av1.obu_size", bytes),
            Self::InvalidMetadataType(value) => reason!("av1.metadata_type", value),
            Self::TruncatedObu {
                declared_len,
                remaining,
                ..
            } => reason!("av1.truncated_obu", declared_len, remaining),
            Self::UnexpectedObuType { expected, actual } => reason!(
                "av1.unexpected_obu_type",
                expected = u8::from(expected),
                actual = u8::from(actual)
            ),
            Self::InvalidProfile(profile) => reason!("av1.profile", profile),
            Self::InvalidLevel(level) => reason!("av1.level", level),
            Self::InvalidTemporalId(temporal_id) => reason!("av1.temporal_id", temporal_id),
            Self::InvalidSpatialId(spatial_id) => reason!("av1.spatial_id", spatial_id),
            Self::InvalidOperatingPointIndex(index) => reason!("av1.operating_point_index", index),
            Self::UndeclaredOperatingPoint { index, declared } => {
                reason!("av1.undeclared_operating_point", index, declared)
            }
            Self::InvalidOperatingPointIdc(mask) => reason!("av1.operating_point_idc", mask),
            Self::DuplicateOperatingPointIdc { index, mask } => {
                reason!("av1.duplicate_operating_point", index, mask)
            }
            Self::InvalidInitialDisplayDelay(delay_minus_one) => {
                reason!("av1.display_delay", delay_minus_one)
            }
            Self::InvalidHighTierForLowLevel(level) => reason!("av1.high_tier", level),
            Self::ShowExistingInFrame => reason!("av1.show_existing_in_frame"),
            Self::InvalidFrameHeader { field, .. } => reason!("av1.frame_header", field),
            Self::MissingReference { slot } => reason!("av1.missing_reference", slot),
            Self::InvalidTileGroup { field, .. } => reason!("av1.tile_group", field),
            Self::InvalidTrailingBits { field } => reason!("av1.trailing_bits", field),
            Self::InvalidSequenceHeader { context, .. } => {
                let field = if context == "av1C bit_depth" {
                    "av1C.bit_depth"
                } else {
                    context
                };
                reason!("av1.sequence_header", field)
            }
            Self::StreamObu(ref e) => return e.diagnostic(),
            Self::ObuLimit { max } => reason!("av1.obu_limit", max),
            Self::ConfigurationMismatch { field } => reason!("av1.config_mismatch", field),
            Self::InvalidConfigObu { index, offset, .. } => {
                reason!("av1.config_obu", index, offset)
            }
            Self::InvalidAv1cMarker(marker) => reason!("av1.config_marker", marker),
            Self::UnsupportedAv1cVersion(version) => reason!("av1.config_version", version),
        })
    }
}

pub type Av1CodecResult<T> = Result<T, Av1CodecError>;
