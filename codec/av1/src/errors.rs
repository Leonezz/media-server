use thiserror::Error;
use wire_codec::WireCodecError;

use crate::obu::Av1ObuType;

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
    #[error("truncated AV1 OBU: declared {declared_len} bytes, only {remaining} remaining")]
    TruncatedObu {
        declared_len: usize,
        remaining: usize,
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
    #[error("invalid AV1 4-bit initial_display_delay_minus_1 {0} (expected 0..=15)")]
    InvalidInitialDisplayDelay(u8),
    #[error("AV1 High tier is forbidden for seq_level_idx {0} (< 8 / Level 4.0)")]
    InvalidHighTierForLowLevel(u8),
    #[error("invalid AV1 sequence header ({context}): {reason}")]
    InvalidSequenceHeader {
        context: &'static str,
        reason: String,
    },
    #[error(transparent)]
    InvalidConfigObus(WireCodecError),
    #[error("invalid av1C marker bit (expected 1, got {0})")]
    InvalidAv1cMarker(u8),
    #[error("unsupported av1C version {0} (expected 1)")]
    UnsupportedAv1cVersion(u8),
    #[error("invalid AV1 RFC 6381 codec string: {0}")]
    InvalidCodecString(String),
}

pub type Av1CodecResult<T> = Result<T, Av1CodecError>;
