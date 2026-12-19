use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum RtspMessageError {
    #[error("RTSP {0} exceeds the configured framing limit")]
    LimitExceeded(&'static str),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("format error: {0}")]
    FormatError(#[from] std::fmt::Error),
    #[error("unknown RTSP method")]
    UnknownMethod,
    #[error("invalid RTSP target for this method")]
    InvalidTarget,
    #[error("unknown RTSP header")]
    UnknownHeader,
    #[error("Unknown status code: {0:?}")]
    UnknownStatusCode(u16),
    #[error("unknown RTSP version")]
    UnknownRtspVersion,
    #[error("{0} is managed by the RTSP body")]
    ReservedHeader(crate::header::RtspHeader),
    #[error("invalid value for RTSP header {0}")]
    InvalidHeaderValue(crate::header::RtspHeader),
    #[error("RTSP body is not UTF-8")]
    InvalidBodyText(#[from] std::str::Utf8Error),
    #[error("Invalid message format: {0}")]
    InvalidRtspMessageFormat(&'static str),
    #[error("invalid integer in RTSP {field}")]
    InvalidInteger {
        field: &'static str,
        #[source]
        source: std::num::ParseIntError,
    },
    #[error("invalid decimal in RTSP {field}")]
    InvalidDecimal {
        field: &'static str,
        #[source]
        source: std::num::ParseFloatError,
    },
    #[error("Invalid Url: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error("Invalid interleaved $ sign: {0}")]
    InvalidInterleavedSign(u8),
    #[error("Invalid interleaved data length: {0}")]
    InvalidInterleavedDataLength(usize),
    #[error("invalid SDP time range")]
    InvalidSdpRangeAttribute,
    #[error("invalid absolute time format")]
    InvalidAbsoluteTime,
    #[error("invalid normal play time format")]
    InvalidNPT,
}

impl Diagnostic for RtspMessageError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Io(ref error) => return error.diagnostic(),
            Self::Wire(ref error) => return error.diagnostic(),
            Self::FormatError(_) => reason!("rtsp.format"),
            Self::LimitExceeded(part) => reason!("rtsp.framing_limit", part),
            Self::UnknownMethod => reason!("rtsp.unknown_method"),
            Self::InvalidTarget => reason!("rtsp.target"),
            Self::UnknownHeader => reason!("rtsp.unknown_header"),
            Self::UnknownStatusCode(status) => reason!("rtsp.unknown_status", status),
            Self::UnknownRtspVersion => reason!("rtsp.version"),
            // An extension header name can be arbitrary peer input.
            Self::ReservedHeader(_) => reason!("rtsp.reserved_header"),
            Self::InvalidHeaderValue(_) => reason!("rtsp.header_value"),
            Self::InvalidBodyText(error) => {
                reason!("rtsp.body_utf8", valid_up_to = error.valid_up_to())
            }
            Self::InvalidRtspMessageFormat(_) => reason!("rtsp.invalid_message"),
            Self::InvalidInteger { field, .. } => reason!("rtsp.integer", field),
            Self::InvalidDecimal { field, .. } => reason!("rtsp.decimal", field),
            Self::InvalidUrl(_) => reason!("rtsp.url"),
            Self::InvalidInterleavedSign(_) => reason!("rtsp.interleaved_sign"),
            Self::InvalidInterleavedDataLength(bytes) => reason!("rtsp.interleaved_length", bytes),
            Self::InvalidSdpRangeAttribute => reason!("rtsp.range"),
            Self::InvalidAbsoluteTime => reason!("rtsp.absolute_time"),
            Self::InvalidNPT => reason!("rtsp.npt"),
        })
    }
}

pub type RtspMessageResult<T> = Result<T, RtspMessageError>;
