use std::{
    fmt, io,
    num::{ParseFloatError, ParseIntError},
};

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{
    ContextError, Diagnostic, Reason, SourceLocation, frame, reason, with_context,
};

#[with_context]
#[derive(Debug, Error)]
pub enum SDPError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("fmt error: {0}")]
    FMTError(#[from] fmt::Error),
    #[error("invalid SDP payload: {0}")]
    InvalidPayload(&'static str),
    #[error("invalid integer in SDP {field}")]
    InvalidInteger {
        field: &'static str,
        origin: SourceLocation,
        range: Option<std::ops::Range<usize>>,
        #[source]
        source: ParseIntError,
    },
    #[error("invalid decimal in SDP {field}")]
    InvalidDecimal {
        field: &'static str,
        origin: SourceLocation,
        #[source]
        source: ParseFloatError,
    },
    #[error("SDP time overflows seconds when multiplied by {0}")]
    IntegerOverflow(i64),
    #[error("parse url failed: {0}")]
    ParseUrlFailed(#[from] url::ParseError),
    #[error("syntax error: {0}")]
    SyntaxError(&'static str),
    #[error("invalid attribute line: {0}")]
    InvalidAttributeLine(&'static str),
    #[error("conflicting {attribute} for PT {payload_type}")]
    ConflictingPayload {
        attribute: &'static str,
        payload_type: u8,
    },
    #[error("expected SDP attribute {0}")]
    UnexpectedAttribute(&'static str),
    #[error("missing value for SDP attribute {0}")]
    MissingAttributeValue(&'static str),
    #[error("invalid attribute extension: {0}")]
    InvalidAttributeExtension(&'static str),
    #[context]
    #[error("SDP attribute extension could not be parsed")]
    ParseExtension,
}

impl SDPError {
    /// Attach a static field name and the failing parser location, including in extension crates.
    #[track_caller]
    pub fn integer(field: &'static str, source: ParseIntError) -> Self {
        Self::InvalidInteger {
            field,
            range: None,
            source,
            origin: SourceLocation::caller(),
        }
    }

    #[track_caller]
    pub fn integer_at(field: &'static str, root: &str, token: &str, source: ParseIntError) -> Self {
        Self::InvalidInteger {
            field,
            source,
            range: wire_codec::subslice_byte_range(root.as_bytes(), token.as_bytes()),
            origin: SourceLocation::caller(),
        }
    }

    #[track_caller]
    pub(crate) fn decimal(field: &'static str, source: ParseFloatError) -> Self {
        Self::InvalidDecimal {
            field,
            source,
            origin: SourceLocation::caller(),
        }
    }

    /// For extensions with typed causes. Never pass the attribute value as its name.
    #[track_caller]
    pub fn extension(
        attribute: &'static str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        ContextError::with_frame(
            source,
            frame!("sdp.parse_extension", attribute).with_reason(reason!("sdp.invalid_extension")),
        )
        .into_variant(Self::ParseExtension)
    }
}

impl Diagnostic for SDPError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref error) => return error.diagnostic(),
            Self::Io(_) => reason!("sdp.io"),
            Self::FMTError(_) => reason!("sdp.format"),
            Self::InvalidPayload(_) => reason!("sdp.invalid_payload"),
            Self::InvalidInteger {
                field,
                origin,
                ref range,
                ..
            } => {
                let mut reason = reason!("sdp.invalid_integer", field).with_origin(origin);
                if let Some(span) = range {
                    reason = reason
                        .field("byte_offset", span.start)
                        .field("bytes", span.len());
                }
                reason
            }
            Self::InvalidDecimal { field, origin, .. } => {
                reason!("sdp.invalid_decimal", field).with_origin(origin)
            }
            Self::IntegerOverflow(multiplier) => reason!("sdp.time_overflow", multiplier),
            Self::ParseUrlFailed(_) => reason!("sdp.invalid_url"),
            Self::SyntaxError(_) => reason!("sdp.syntax"),
            Self::InvalidAttributeLine(attribute) => reason!("sdp.invalid_attribute", attribute),
            Self::ConflictingPayload {
                attribute,
                payload_type,
            } => reason!("sdp.payload_conflict", attribute, payload_type),
            Self::UnexpectedAttribute(expected) => reason!("sdp.unexpected_attribute", expected),
            Self::MissingAttributeValue(attribute) => reason!("sdp.missing_value", attribute),
            Self::InvalidAttributeExtension(attribute) => {
                reason!("sdp.invalid_extension", attribute)
            }
            Self::ParseExtension(_) => return None,
        })
    }
}

pub type SDPResult<T> = Result<T, SDPError>;
