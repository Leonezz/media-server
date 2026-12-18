use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;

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

pub type RtspMessageResult<T> = Result<T, RtspMessageError>;
