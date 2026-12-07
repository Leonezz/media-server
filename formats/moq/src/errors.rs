use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;

use crate::transport::error_codes::SessionErrorCode;

#[derive(Debug, Error)]
pub enum MoqFormatError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("varint exceeds 62-bit maximum: {0}")]
    VarIntOverflow(u64),
    #[error("unexpected end of buffer while decoding {0}")]
    UnexpectedEof(&'static str),
    #[error("control message payload exceeds 16-bit length limit: {0} bytes")]
    MessageTooLarge(usize),
    #[error("invalid utf-8 in {field}: {source}")]
    InvalidUtf8 {
        field: &'static str,
        #[source]
        source: std::string::FromUtf8Error,
    },
    #[error("invalid track namespace tuple count: {0} (must be 1..=32)")]
    InvalidNamespaceLength(usize),
    #[error("key-value pair formatting error: {0}")]
    KeyValueFormatting(String),
    #[error("protocol violation: {0}")]
    ProtocolViolation(String),
    #[error("malformed path option: {0}")]
    MalformedPath(String),
    #[error("malformed authority option: {0}")]
    MalformedAuthority(String),
    #[error("malformed auth token: {0}")]
    MalformedAuthToken(String),
    #[error("invalid LOC property {property_id:#x}: {reason}")]
    InvalidLocProperty { property_id: u64, reason: String },
    #[error("invalid MSF catalog JSON: {0}")]
    InvalidCatalogJson(#[from] serde_json::Error),
    #[error("invalid MSF catalog semantics: {0}")]
    InvalidCatalogSemantics(String),
    #[error("invalid base64 initData: {0}")]
    InvalidBase64(#[from] base64::DecodeError),
    #[error("invalid HTTP/3 or WebTransport framing: {0}")]
    WebTransportFraming(String),
}

impl MoqFormatError {
    /// Map wire-format decoding failures to the normative MOQT [`SessionErrorCode`].
    pub fn session_error_code(&self) -> SessionErrorCode {
        match self {
            Self::KeyValueFormatting(_) => SessionErrorCode::KeyValueFormattingError,
            Self::MalformedPath(_) => SessionErrorCode::MalformedPath,
            Self::MalformedAuthority(_) => SessionErrorCode::MalformedAuthority,
            Self::MalformedAuthToken(_) => SessionErrorCode::MalformedAuthToken,
            Self::ProtocolViolation(_)
            | Self::InvalidNamespaceLength(_)
            | Self::MessageTooLarge(_)
            | Self::VarIntOverflow(_)
            | Self::Wire(_)
            | Self::InvalidUtf8 { .. } => SessionErrorCode::ProtocolViolation,
            _ => SessionErrorCode::InternalError,
        }
    }
}

pub type MoqFormatResult<T> = Result<T, MoqFormatError>;
