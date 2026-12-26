use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum SipFormatError {
    #[error("wire error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("XML error: {0}")]
    Xml(#[from] wire_codec::xml::XmlError),
    #[error("SDP error: {0}")]
    Sdp(#[from] sdp_formats::errors::SDPError),
    #[error("invalid UTF-8 in SIP message")]
    InvalidUtf8,
    #[error("SIP header block exceeds {limit} bytes")]
    HeaderTooLarge { limit: usize },
    #[error("SIP header count exceeds {limit}")]
    TooManyHeaders { limit: usize },
    #[error("SIP Content-Length {len} exceeds {limit} bytes")]
    ContentLengthTooLarge { len: usize, limit: usize },
    #[error("SIP body incomplete: expected {expected} bytes, got {actual}")]
    BodyTruncated { expected: usize, actual: usize },
    #[error("SIP trailing bytes ({remaining})")]
    TrailingBytes { remaining: usize },
    #[error("invalid SIP start line")]
    InvalidStartLine,
    #[error("unsupported SIP method")]
    UnsupportedMethod,
    #[error("invalid SIP status code")]
    InvalidStatusCode,
    #[error("invalid SIP header syntax: {header}")]
    InvalidHeader { header: &'static str },
    #[error("missing required SIP header: {header}")]
    MissingHeader { header: &'static str },
    #[error("invalid SIP URI")]
    InvalidUri,
    #[error("invalid GB/T 28181 device ID")]
    InvalidDeviceId,
    #[error("invalid GB/T 28181 SDP field: {field}")]
    InvalidSdpField { field: &'static str },
    #[error("invalid MANSCDP XML: {reason}")]
    InvalidManscdp { reason: &'static str },
    #[error("invalid GB/T 28181 PTZ command: {reason}")]
    InvalidPtz { reason: &'static str },
}

impl Diagnostic for SipFormatError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::Xml(ref e) => return e.diagnostic(),
            Self::Sdp(ref e) => return e.diagnostic(),
            Self::InvalidUtf8 => reason!("sip.invalid_utf8"),
            Self::HeaderTooLarge { limit } => reason!("sip.header_too_large", limit),
            Self::TooManyHeaders { limit } => reason!("sip.too_many_headers", limit),
            Self::ContentLengthTooLarge { len, limit } => {
                reason!("sip.content_length_limit", len, limit)
            }
            Self::BodyTruncated { expected, actual } => {
                reason!("sip.body_truncated", expected, actual)
            }
            Self::TrailingBytes { remaining } => reason!("sip.trailing_bytes", remaining),
            Self::InvalidStartLine => reason!("sip.start_line"),
            Self::UnsupportedMethod => reason!("sip.method"),
            Self::InvalidStatusCode => reason!("sip.status_code"),
            Self::InvalidHeader { header } => reason!("sip.header", header),
            Self::MissingHeader { header } => reason!("sip.missing_header", header),
            Self::InvalidUri => reason!("sip.uri"),
            Self::InvalidDeviceId => reason!("sip.device_id"),
            Self::InvalidSdpField { field } => reason!("sip.sdp_field", field),
            Self::InvalidManscdp { reason: r } => reason!("sip.manscdp", detail = r),
            Self::InvalidPtz { reason: r } => reason!("sip.ptz", detail = r),
        })
    }
}

pub type SipFormatResult<T> = Result<T, SipFormatError>;
