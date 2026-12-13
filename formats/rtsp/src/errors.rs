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
    #[error("Unknown method: {0:?}")]
    UnknownMethod(String),
    #[error("invalid RTSP target for this method")]
    InvalidTarget,
    #[error("Unknown header: {0:?}")]
    UnknownHeader(String),
    #[error("Unknown status code: {0:?}")]
    UnknownStatusCode(u16),
    #[error("Unknown rtsp version: {0:?}")]
    UnknownRtspVersion(String),
    #[error("{0} is managed by the RTSP body")]
    ReservedHeader(crate::header::RtspHeader),
    #[error("invalid value for RTSP header {0}")]
    InvalidHeaderValue(crate::header::RtspHeader),
    #[error("RTSP body is not UTF-8")]
    InvalidBodyText(#[from] std::str::Utf8Error),
    #[error("Invalid message format: {0}")]
    InvalidRtspMessageFormat(String),
    #[error("Invalid Url: {0}")]
    InvalidUrl(#[from] url::ParseError),
    #[error("Invalid interleaved $ sign: {0}")]
    InvalidInterleavedSign(u8),
    #[error("Invalid interleaved data length: {0}")]
    InvalidInterleavedDataLength(usize),
    #[error("Invalid sdp control attribute: {0}")]
    InvalidSdpControlAttribute(String),
    #[error("Invalid sdp time range: {0}")]
    InvalidSdpRangeAttribute(String),
    #[error("Invalid sdp mtag attribute: {0}")]
    InvalidSdpMtagAttribute(String),
    #[error("Invalid Absolute Time: {0}")]
    InvalidAbsoluteTime(String),
    #[error("Invalid npt: {0}")]
    InvalidNPT(String),
    #[error("Invalid smpte: {0}")]
    InvalidSMPTE(String),
}

pub type RtspMessageResult<T> = Result<T, RtspMessageError>;
