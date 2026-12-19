//! Error types and result alias for `hls-formats`.

use std::num::{ParseFloatError, ParseIntError};

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum NumberError {
    #[error("expected unsigned decimal digits")]
    Unsigned,
    #[error("expected unsigned decimal float")]
    Decimal,
    #[error("expected a non-negative finite value")]
    NonNegative,
    #[error("expected a positive finite value")]
    Positive,
    #[error("media sequence number overflow")]
    SequenceOverflow,
    #[error("invalid integer: {0}")]
    Integer(#[from] ParseIntError),
    #[error("invalid float: {0}")]
    Float(#[from] ParseFloatError),
}

#[derive(Debug, Error)]
pub enum HlsFormatError {
    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("format error: {0}")]
    Fmt(#[from] std::fmt::Error),
    #[error("missing #EXTM3U header on first non-empty line")]
    MissingHeader,
    #[error("invalid HLS tag `{tag}`: {detail}")]
    InvalidTag {
        tag: &'static str,
        detail: &'static str,
        byte_offset: Option<usize>,
    },
    #[error("invalid attribute `{name}`: {detail}")]
    InvalidAttribute {
        name: &'static str,
        detail: &'static str,
        byte_offset: Option<usize>,
    },
    #[error("missing required attribute `{name}` on {tag}")]
    MissingAttribute {
        tag: &'static str,
        name: &'static str,
    },
    #[error("invalid numeric value in `{context}`: {detail}")]
    InvalidNumber {
        context: &'static str,
        #[source]
        detail: NumberError,
        byte_offset: Option<usize>,
    },
    #[error("playlist mixes master and media playlist tags")]
    MixedPlaylistType,
    #[error("unexpected end of playlist while expecting URI after {tag}")]
    UnexpectedEof { tag: &'static str },
}

pub type HlsFormatResult<T> = Result<T, HlsFormatError>;

impl HlsFormatError {
    pub(crate) fn number(context: &'static str, detail: impl Into<NumberError>) -> Self {
        Self::InvalidNumber {
            context,
            detail: detail.into(),
            byte_offset: None,
        }
    }

    // The same checks also run on standalone values and during serialization,
    // where there may be no source document.
    pub(crate) fn at_byte(mut self, offset: Option<usize>) -> Self {
        match &mut self {
            Self::InvalidTag { byte_offset, .. }
            | Self::InvalidAttribute { byte_offset, .. }
            | Self::InvalidNumber { byte_offset, .. } => *byte_offset = offset,
            _ => {}
        }
        self
    }
}

impl Diagnostic for HlsFormatError {
    fn diagnostic(&self) -> Option<Reason> {
        let located = |reason: Reason, offset: Option<usize>| match offset {
            Some(offset) => reason.field("byte_offset", offset),
            None => reason,
        };
        Some(match self {
            Self::Wire(error) => return error.diagnostic(),
            Self::Fmt(_) => reason!("hls.format"),
            Self::MissingHeader => reason!("hls.missing_header"),
            Self::InvalidTag {
                tag, byte_offset, ..
            } => located(
                reason!("hls.invalid_tag", tag = tag.trim_start_matches('#')),
                *byte_offset,
            ),
            Self::InvalidAttribute {
                name, byte_offset, ..
            } => located(
                reason!("hls.invalid_attribute", field = *name),
                *byte_offset,
            ),
            Self::MissingAttribute { tag, name } => reason!(
                "hls.missing_attribute",
                tag = tag.trim_start_matches('#'),
                field = *name
            ),
            Self::InvalidNumber {
                context,
                detail,
                byte_offset,
            } => {
                let kind = match detail {
                    NumberError::Unsigned => "unsigned",
                    NumberError::Decimal => "decimal",
                    NumberError::NonNegative => "non_negative",
                    NumberError::Positive => "positive",
                    NumberError::SequenceOverflow => "sequence_overflow",
                    NumberError::Integer(_) => "integer",
                    NumberError::Float(_) => "float",
                };
                located(
                    reason!(
                        "hls.invalid_number",
                        field = context.trim_start_matches('#'),
                        kind
                    ),
                    *byte_offset,
                )
            }
            Self::MixedPlaylistType => reason!("hls.mixed_playlist_type"),
            Self::UnexpectedEof { tag } => {
                reason!("hls.unexpected_eof", tag = tag.trim_start_matches('#'))
            }
        })
    }
}
