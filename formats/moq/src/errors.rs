use std::io;

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

use crate::{primitives::TrackAlias, transport::error_codes::SessionErrorCode};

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
    #[error("truncated parameter {key:#x} at block byte {block_offset}")]
    TruncatedParameter {
        key: u64,
        block_offset: usize,
        source: WireCodecError,
    },
    #[error("control message payload exceeds size limit: {0} bytes")]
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
    #[error("unexpected end of MOQT object")]
    TruncatedObject,
    #[error("malformed MOQT object: {0}")]
    MalformedObject(&'static str),
    /// A track-local failure (§12.1). A datagram supplies its alias here;
    /// SUBGROUP and FETCH are identified by the enclosing stream header.
    #[error("malformed MOQT object property {key:#x}: {reason}")]
    MalformedObjectProperty {
        key: u64,
        reason: &'static str,
        track_alias: Option<TrackAlias>,
        #[source]
        source: Option<Box<MoqFormatError>>,
    },
    #[error("malformed MOQT message: {0}")]
    MalformedMessage(&'static str),
    #[error("unexpected MOQT message type {0:#x}")]
    UnexpectedMessage(u64),
    #[error("invalid MOQT field {0}")]
    InvalidField(&'static str),
    #[error("invalid MOQT message parameter {0:#x}")]
    InvalidParameter(u64),
    #[error("invalid MOQT range filter")]
    InvalidFilter,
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
    #[error("unsupported MSF catalog version")]
    CatalogVersion,
    #[error("invalid MSF catalog: {0}")]
    InvalidCatalog(&'static str),
    #[error("missing MSF track for {action} at index {index}")]
    MissingTrack { action: &'static str, index: usize },
    #[error("invalid base64 initData")]
    InvalidBase64(#[from] base64::DecodeError),
    #[error("required WebTransport setting {id:#x} was not enabled")]
    RequiredWebTransportSetting { id: u64, advertised: bool },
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
            Self::TruncatedParameter {
                key,
                block_offset,
                source,
            } => source
                .diagnostic_or("moq.parameter")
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
            Self::TruncatedObject => reason!("moq.truncated_object"),
            Self::MalformedObject(field) => reason!("moq.malformed_object", field = *field),
            Self::MalformedObjectProperty { key, reason, .. } => {
                reason!(
                    "moq.malformed_object_property",
                    key = *key,
                    reason = *reason
                )
            }
            Self::MalformedMessage(field) => reason!("moq.malformed_message", field = *field),
            Self::UnexpectedMessage(kind) => reason!("moq.unexpected_message", kind = *kind),
            Self::InvalidField(field) => reason!("moq.invalid_field", field = *field),
            Self::InvalidParameter(key) => reason!("moq.invalid_parameter", key = *key),
            Self::InvalidFilter => reason!("moq.invalid_filter"),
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
            Self::CatalogVersion => reason!("moq.catalog_version"),
            Self::InvalidCatalog(field) => reason!("moq.invalid_catalog", field = *field),
            Self::MissingTrack { action, index } => {
                reason!("moq.missing_track", action = *action, index = *index)
            }
            Self::InvalidBase64(_) => reason!("moq.init_base64"),
            Self::RequiredWebTransportSetting { id, advertised } => reason!(
                "moq.webtransport_setting_required",
                setting = *id,
                advertised = *advertised
            ),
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
    /// Object property violations in §§8.4 and 10 invalidate the affected track
    /// only. Handle these before passing session failures to `session_error_code`.
    pub fn is_malformed_track(&self) -> bool {
        matches!(self, Self::MalformedObjectProperty { .. })
    }

    /// Map session-level wire-format failures to the normative MOQT [`SessionErrorCode`].
    /// This mapping is not applicable to track-local errors (see `is_malformed_track`).
    pub fn session_error_code(&self) -> SessionErrorCode {
        match self {
            Self::KeyValueFormatting(_)
            | Self::TruncatedDeltaKey { .. }
            | Self::TruncatedKeyValue { .. } => SessionErrorCode::MalformedKeyValue,
            Self::MalformedPath(_) | Self::PathEncoding(_) => SessionErrorCode::MalformedPath,
            Self::MalformedAuthority(_) | Self::AuthorityEncoding(_) => {
                SessionErrorCode::MalformedAuthority
            }
            Self::MalformedAuthToken(_) => SessionErrorCode::MalformedAuthToken,
            Self::InvalidNamespaceLength(_) | Self::EmptyNamespaceField(_) => {
                SessionErrorCode::InvalidTrackNamespace
            }
            Self::DeltaEncodingOverflow { .. } => SessionErrorCode::DeltaEncodingOverflow,
            Self::FieldLengthExceeded { .. } | Self::MessageTooLarge(_) => {
                SessionErrorCode::FieldLengthExceeded
            }
            Self::InvalidParameter(_) | Self::InvalidFilter => SessionErrorCode::InvalidParameter,
            Self::InvalidField(_) => SessionErrorCode::InvalidField,
            Self::UnexpectedMessage(_) => SessionErrorCode::UnexpectedMessage,
            Self::MalformedObject(_) => SessionErrorCode::MalformedObject,
            Self::TruncatedObject => SessionErrorCode::TruncatedObject,
            Self::TruncatedParameter { .. }
            | Self::MalformedMessage(_)
            | Self::UnexpectedEof { .. }
            | Self::Wire(WireCodecError::UnexpectedEof { .. }) => {
                SessionErrorCode::MalformedMessage
            }
            Self::InvalidObjectStatus { .. } => SessionErrorCode::InvalidObjectStatus,
            Self::InvalidStreamHeader(_) => SessionErrorCode::InvalidStreamHeader,
            Self::ProtocolViolation(_)
            | Self::VarIntOverflow(_)
            | Self::Wire(_)
            | Self::InvalidUtf8 { .. } => SessionErrorCode::ProtocolViolation,
            _ => SessionErrorCode::InternalError,
        }
    }
}

pub type MoqFormatResult<T> = Result<T, MoqFormatError>;
