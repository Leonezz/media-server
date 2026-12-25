use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum SrtFormatError {
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("SRT field {field} out of range (value={value})")]
    FieldOutOfRange { field: &'static str, value: u32 },

    #[error("SRT packet truncated: needed {needed} bytes, got {available}")]
    Truncated { needed: usize, available: usize },

    #[error("invalid SRT control packet CIF: {0}")]
    InvalidControl(&'static str),

    #[error("invalid SRT handshake CIF: {0}")]
    InvalidHandshake(&'static str),

    #[error("invalid SRT HSv5 extension type {ext_type}: {detail}")]
    InvalidExtension { ext_type: u16, detail: &'static str },

    #[error("SRT HSv5 extension list has {count} entries, limit {limit}")]
    TooManyExtensions { count: usize, limit: usize },

    #[error("invalid HaiCrypt KM message: {0}")]
    InvalidKm(&'static str),

    #[error("SRT NAK CIF has {count} entries, limit {limit}")]
    TooManyNakEntries { count: usize, limit: usize },

    #[error("SRT NAK range is missing its end sequence number")]
    IncompleteNakRange,

    #[error("SRT string extension is not valid UTF-8")]
    InvalidUtf8,

    #[error("SRT streamid exceeds {limit} byte limit (got {len})")]
    StreamIdTooLong { len: usize, limit: usize },

    #[error("invalid SRT streamid syntax: {0}")]
    InvalidStreamId(&'static str),

    #[error("duplicate key in SRT streamid")]
    DuplicateStreamIdKey,

    #[error("unsupported SRT streamid resource type")]
    UnsupportedStreamIdType,
}

pub type SrtFormatResult<T> = Result<T, SrtFormatError>;

impl SrtFormatError {
    #[inline]
    pub fn is_truncated(&self) -> bool {
        matches!(
            self,
            Self::Wire(WireCodecError::UnexpectedEof { .. }) | Self::Truncated { .. }
        )
    }
}

impl Diagnostic for SrtFormatError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref error) => return error.diagnostic(),
            Self::FieldOutOfRange { field, value } => {
                reason!("srt.field_out_of_range", field, value)
            }
            Self::Truncated { needed, available } => {
                reason!("srt.truncated", needed, available)
            }
            Self::InvalidControl(detail) => reason!("srt.invalid_control", detail),
            Self::InvalidHandshake(detail) => reason!("srt.invalid_handshake", detail),
            Self::InvalidExtension { ext_type, detail } => {
                reason!("srt.invalid_extension", ext_type, detail)
            }
            Self::TooManyExtensions { count, limit } => {
                reason!("srt.too_many_extensions", count, limit)
            }
            Self::InvalidKm(detail) => reason!("srt.invalid_km", detail),
            Self::TooManyNakEntries { count, limit } => {
                reason!("srt.too_many_nak_entries", count, limit)
            }
            Self::IncompleteNakRange => reason!("srt.incomplete_nak_range"),
            Self::InvalidUtf8 => reason!("srt.invalid_utf8"),
            Self::StreamIdTooLong { len, limit } => {
                reason!("srt.streamid_too_long", len, limit)
            }
            Self::InvalidStreamId(detail) => reason!("srt.invalid_streamid", detail),
            Self::DuplicateStreamIdKey => reason!("srt.duplicate_streamid_key"),
            Self::UnsupportedStreamIdType => reason!("srt.unsupported_streamid_type"),
        })
    }
}
