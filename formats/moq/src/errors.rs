use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::transport::error_codes::SessionErrorCode;

#[derive(Error)]
pub enum MoqFormatError {
    #[error("MoQ I/O failed")]
    Io(#[from] io::Error),
    #[error("MoQ wire decoding failed")]
    Wire(#[from] WireCodecError),
    #[error("varint exceeds 62-bit maximum: {0}")]
    VarIntOverflow(u64),
    #[error("unexpected end of buffer while decoding {field}")]
    UnexpectedEof {
        field: &'static str,
        source: WireCodecError,
    },
    #[error("truncated delta key in {field}")]
    TruncatedDeltaKey {
        field: &'static str,
        source: WireCodecError,
    },
    #[error("truncated value for key {key:#x} in {field} at block byte {block_offset}")]
    TruncatedKeyValue {
        field: &'static str,
        key: u64,
        /// Byte offset from the start of this block, including its count when present.
        block_offset: usize,
        source: WireCodecError,
    },
    #[error("control message payload exceeds 16-bit length limit: {0} bytes")]
    MessageTooLarge(usize),
    #[error("invalid utf-8 in {field}: {source}")]
    InvalidUtf8 {
        field: &'static str,
        #[source]
        source: std::str::Utf8Error,
    },
    #[error("track namespace contains {0} fields (maximum 32)")]
    InvalidNamespaceLength(u64),
    #[error("empty track namespace field at index {0}")]
    EmptyNamespaceField(usize),
    #[error("{field} length {length} exceeds {max} bytes")]
    FieldLengthExceeded {
        field: &'static str,
        length: u64,
        max: u64,
    },
    #[error("invalid MOQT stream or datagram flags {0:#x}")]
    InvalidStreamHeader(u64),
    #[error("invalid object status {code:#x} (properties: {properties}, payload: {payload})")]
    InvalidObjectStatus {
        code: u64,
        properties: bool,
        payload: bool,
    },
    #[error("invalid FETCH object status {code:#x} (extensions: {properties}, payload: {payload})")]
    InvalidFetchStatus {
        code: u64,
        properties: bool,
        payload: bool,
    },
    #[error("MOQT delta {delta} overflows base {base}")]
    DeltaEncodingOverflow { base: u64, delta: u64 },
    #[error("key-value pair formatting error: {0}")]
    KeyValueFormatting(String),
    #[error("protocol violation: {0}")]
    ProtocolViolation(String),
    #[error("malformed path option: {0}")]
    MalformedPath(String),
    #[error("malformed authority option: {0}")]
    MalformedAuthority(String),
    #[error("invalid UTF-8 in path")]
    PathEncoding(#[source] std::str::Utf8Error),
    #[error("invalid UTF-8 in authority")]
    AuthorityEncoding(#[source] std::str::Utf8Error),
    #[error("malformed auth token: {0}")]
    MalformedAuthToken(String),
    #[error("invalid LOC property {property_id:#x}: {reason}")]
    InvalidLocProperty { property_id: u64, reason: String },
    #[error("invalid MSF catalog JSON at line {}, column {}", .0.line(), .0.column())]
    InvalidCatalogJson(#[from] serde_json::Error),
    #[error("unsupported MSF catalog version {0}")]
    CatalogVersion(u32),
    #[error("unsupported SFrame cipher suite {0:#06x}")]
    UnsupportedSFrameCipherSuite(u16),
    #[error("deltaUpdate flag must be true")]
    NotDelta,
    #[error("missing MSF track for {action} at index {index}")]
    MissingTrack { action: &'static str, index: usize },
    #[error("invalid base64 initData")]
    InvalidBase64(#[from] base64::DecodeError),
    #[error("invalid HTTP/3 or WebTransport framing: {0}")]
    WebTransportFraming(String),
}

impl std::fmt::Debug for MoqFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl Diagnostic for MoqFormatError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(e) => e.diagnostic_or("moq.io"),
            Self::Wire(e) => e.diagnostic_or("moq.wire"),
            Self::VarIntOverflow(value) => reason!("moq.varint_overflow", value = *value),
            Self::UnexpectedEof { field, source } | Self::TruncatedDeltaKey { field, source } => {
                source.diagnostic_or("moq.eof").field("field", *field)
            }
            Self::TruncatedKeyValue {
                field,
                key,
                block_offset,
                source,
            } => source
                .diagnostic_or("moq.key_value")
                .field("field", *field)
                .field("key", *key)
                .field("block_offset", *block_offset),
            Self::MessageTooLarge(bytes) => reason!("moq.message_too_large", bytes = *bytes),
            Self::InvalidUtf8 { field, source } => reason!(
                "moq.invalid_utf8",
                field = *field,
                offset = source.valid_up_to()
            ),
            Self::InvalidNamespaceLength(count) => reason!("moq.namespace_length", count = *count),
            Self::EmptyNamespaceField(index) => {
                reason!("moq.empty_namespace_field", index = *index)
            }
            Self::FieldLengthExceeded { field, length, max } => reason!(
                "moq.field_length",
                field = *field,
                length = *length,
                max = *max
            ),
            Self::InvalidStreamHeader(flags) => reason!("moq.stream_header", flags = *flags),
            Self::InvalidObjectStatus {
                code,
                properties,
                payload,
            }
            | Self::InvalidFetchStatus {
                code,
                properties,
                payload,
            } => reason!(
                "moq.object_status",
                status = *code,
                properties = *properties,
                payload = *payload
            ),
            Self::DeltaEncodingOverflow { base, delta } => {
                reason!("moq.delta_overflow", base = *base, delta = *delta)
            }
            Self::KeyValueFormatting(_) => reason!("moq.key_value"),
            Self::ProtocolViolation(_) => reason!("moq.protocol_violation"),
            Self::MalformedPath(_) => reason!("moq.path"),
            Self::MalformedAuthority(_) => reason!("moq.authority"),
            Self::PathEncoding(e) => reason!("moq.path", offset = e.valid_up_to()),
            Self::AuthorityEncoding(e) => reason!("moq.authority", offset = e.valid_up_to()),
            Self::MalformedAuthToken(_) => reason!("moq.malformed_token"),
            Self::InvalidLocProperty { property_id, .. } => {
                reason!("moq.invalid_property", property_id = *property_id)
            }
            Self::InvalidCatalogJson(e) => {
                reason!("moq.catalog_json", line = e.line(), column = e.column())
            }
            Self::CatalogVersion(version) => reason!("moq.catalog_version", version = *version),
            Self::UnsupportedSFrameCipherSuite(id) => {
                reason!("moq.sframe_cipher_suite", cipher_suite = *id)
            }
            Self::NotDelta => reason!("moq.not_delta"),
            Self::MissingTrack { action, index } => {
                reason!("moq.missing_track", action = *action, index = *index)
            }
            Self::InvalidBase64(_) => reason!("moq.init_base64"),
            Self::WebTransportFraming(_) => reason!("moq.webtransport"),
        })
    }
}

impl MoqFormatError {
    pub(crate) fn wire_field(field: &'static str, source: WireCodecError) -> Self {
        match source {
            WireCodecError::UnexpectedEof { .. } => Self::UnexpectedEof { field, source },
            other => Self::Wire(other),
        }
    }

    pub(crate) fn at_field(self, field: &'static str) -> Self {
        match self {
            Self::Wire(source) => Self::wire_field(field, source),
            other => other,
        }
    }
    /// Map wire-format decoding failures to the normative MOQT [`SessionErrorCode`].
    pub fn session_error_code(&self) -> SessionErrorCode {
        match self {
            Self::KeyValueFormatting(_)
            | Self::TruncatedDeltaKey { .. }
            | Self::TruncatedKeyValue { .. } => SessionErrorCode::KeyValueFormattingError,
            Self::MalformedPath(_) | Self::PathEncoding(_) => SessionErrorCode::MalformedPath,
            Self::MalformedAuthority(_) | Self::AuthorityEncoding(_) => {
                SessionErrorCode::MalformedAuthority
            }
            Self::MalformedAuthToken(_) => SessionErrorCode::MalformedAuthToken,
            Self::InvalidNamespaceLength(_) | Self::EmptyNamespaceField(_) => {
                SessionErrorCode::InvalidTrackNamespace
            }
            Self::DeltaEncodingOverflow { .. } => SessionErrorCode::DeltaEncodingOverflow,
            Self::FieldLengthExceeded { .. } => SessionErrorCode::FieldLengthExceeded,
            Self::InvalidObjectStatus { .. } => SessionErrorCode::InvalidObjectStatus,
            Self::InvalidStreamHeader(_) => SessionErrorCode::InvalidStreamHeader,
            Self::ProtocolViolation(_)
            | Self::InvalidFetchStatus { .. }
            | Self::MessageTooLarge(_)
            | Self::VarIntOverflow(_)
            | Self::Wire(_)
            | Self::InvalidUtf8 { .. } => SessionErrorCode::ProtocolViolation,
            _ => SessionErrorCode::InternalError,
        }
    }
}

pub type MoqFormatResult<T> = Result<T, MoqFormatError>;
