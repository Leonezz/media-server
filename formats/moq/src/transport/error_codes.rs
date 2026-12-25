use std::fmt;

use serde::{Deserialize, Serialize};

/// Normative MOQT session termination error codes (`draft-ietf-moq-transport` main branch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionErrorCode {
    NoError,
    InternalError,
    Unauthorized,
    ProtocolViolation,
    InvalidRequestId,
    DuplicateTrackAlias,
    KeyValueFormattingError,
    TooManyRequests,
    InvalidPath,
    MalformedPath,
    GoawayTimeout,
    ControlMessageTimeout,
    DataStreamTimeout,
    AuthTokenCacheOverflow,
    DuplicateAuthTokenAlias,
    VersionNegotiationFailed,
    MalformedAuthToken,
    UnknownAuthTokenAlias,
    ExpiredAuthToken,
    InvalidAuthority,
    MalformedAuthority,
    InvalidStreamHeader,
    InvalidObjectStatus,
    InvalidTrackNamespace,
    DeltaEncodingOverflow,
    FieldLengthExceeded,
    Extension(u64),
}

impl SessionErrorCode {
    pub const fn to_code(self) -> u64 {
        match self {
            Self::NoError => 0x0,
            Self::InternalError => 0x1,
            Self::Unauthorized => 0x2,
            Self::ProtocolViolation => 0x3,
            Self::InvalidRequestId => 0x4,
            Self::DuplicateTrackAlias => 0x5,
            Self::KeyValueFormattingError => 0x6,
            Self::TooManyRequests => 0x7,
            Self::InvalidPath => 0x8,
            Self::MalformedPath => 0x9,
            Self::GoawayTimeout => 0x10,
            Self::ControlMessageTimeout => 0x11,
            Self::DataStreamTimeout => 0x12,
            Self::AuthTokenCacheOverflow => 0x13,
            Self::DuplicateAuthTokenAlias => 0x14,
            Self::VersionNegotiationFailed => 0x15,
            Self::MalformedAuthToken => 0x16,
            Self::UnknownAuthTokenAlias => 0x17,
            Self::ExpiredAuthToken => 0x18,
            Self::InvalidAuthority => 0x19,
            Self::MalformedAuthority => 0x1A,
            Self::InvalidStreamHeader => 0x200,
            Self::InvalidObjectStatus => 0x202,
            Self::InvalidTrackNamespace => 0x302,
            Self::DeltaEncodingOverflow => 0x400,
            Self::FieldLengthExceeded => 0x401,
            Self::Extension(c) => c,
        }
    }

    pub const fn from_code(code: u64) -> Self {
        match code {
            0x0 => Self::NoError,
            0x1 => Self::InternalError,
            0x2 => Self::Unauthorized,
            0x3 => Self::ProtocolViolation,
            0x4 => Self::InvalidRequestId,
            0x5 => Self::DuplicateTrackAlias,
            0x6 => Self::KeyValueFormattingError,
            0x7 => Self::TooManyRequests,
            0x8 => Self::InvalidPath,
            0x9 => Self::MalformedPath,
            0x10 => Self::GoawayTimeout,
            0x11 => Self::ControlMessageTimeout,
            0x12 => Self::DataStreamTimeout,
            0x13 => Self::AuthTokenCacheOverflow,
            0x14 => Self::DuplicateAuthTokenAlias,
            0x15 => Self::VersionNegotiationFailed,
            0x16 => Self::MalformedAuthToken,
            0x17 => Self::UnknownAuthTokenAlias,
            0x18 => Self::ExpiredAuthToken,
            0x19 => Self::InvalidAuthority,
            0x1A => Self::MalformedAuthority,
            0x200 => Self::InvalidStreamHeader,
            0x202 => Self::InvalidObjectStatus,
            0x302 => Self::InvalidTrackNamespace,
            0x400 => Self::DeltaEncodingOverflow,
            0x401 => Self::FieldLengthExceeded,
            c => Self::Extension(c),
        }
    }
}

impl From<SessionErrorCode> for u64 {
    fn from(value: SessionErrorCode) -> Self {
        value.to_code()
    }
}

impl From<u64> for SessionErrorCode {
    fn from(value: u64) -> Self {
        Self::from_code(value)
    }
}

impl fmt::Display for SessionErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}({:#x})", self, self.to_code())
    }
}

/// Normative MOQT request-level error codes carried in `REQUEST_ERROR` (`0x05`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RequestErrorCode {
    InternalError,
    Unauthorized,
    Timeout,
    NotSupported,
    TrackDoesNotExist,
    InvalidRange,
    Uninterested,
    GoingAway,
    MalformedAuthToken,
    ExpiredAuthToken,
    TooFarBehind,
    InvalidJoiningRequestId,
    UnknownAuthTokenAlias,
    Extension(u64),
}

impl RequestErrorCode {
    pub const fn to_code(self) -> u64 {
        match self {
            Self::InternalError => 0x0,
            Self::Unauthorized => 0x1,
            Self::Timeout => 0x2,
            Self::NotSupported => 0x3,
            Self::TrackDoesNotExist => 0x4,
            Self::InvalidRange => 0x5,
            Self::Uninterested => 0x6,
            Self::GoingAway => 0x10,
            Self::MalformedAuthToken => 0x11,
            Self::ExpiredAuthToken => 0x12,
            Self::TooFarBehind => 0x13,
            Self::InvalidJoiningRequestId => 0x14,
            Self::UnknownAuthTokenAlias => 0x17,
            Self::Extension(c) => c,
        }
    }

    pub const fn from_code(code: u64) -> Self {
        match code {
            0x0 => Self::InternalError,
            0x1 => Self::Unauthorized,
            0x2 => Self::Timeout,
            0x3 => Self::NotSupported,
            0x4 => Self::TrackDoesNotExist,
            0x5 => Self::InvalidRange,
            0x6 => Self::Uninterested,
            0x10 => Self::GoingAway,
            0x11 => Self::MalformedAuthToken,
            0x12 => Self::ExpiredAuthToken,
            0x13 => Self::TooFarBehind,
            0x14 => Self::InvalidJoiningRequestId,
            0x17 => Self::UnknownAuthTokenAlias,
            c => Self::Extension(c),
        }
    }
}

impl From<RequestErrorCode> for u64 {
    fn from(value: RequestErrorCode) -> Self {
        value.to_code()
    }
}

impl From<u64> for RequestErrorCode {
    fn from(value: u64) -> Self {
        Self::from_code(value)
    }
}

/// Normative MOQT QUIC stream `RESET_STREAM` / `STOP_SENDING` application error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StreamResetErrorCode {
    InternalError,
    Cancelled,
    DeliveryTimeout,
    SessionClosed,
    TooFarBehind,
    Extension(u64),
}

impl StreamResetErrorCode {
    pub const fn to_code(self) -> u64 {
        match self {
            Self::InternalError => 0x0,
            Self::Cancelled => 0x1,
            Self::DeliveryTimeout => 0x2,
            Self::SessionClosed => 0x3,
            Self::TooFarBehind => 0x4,
            Self::Extension(c) => c,
        }
    }

    pub const fn from_code(code: u64) -> Self {
        match code {
            0x0 => Self::InternalError,
            0x1 => Self::Cancelled,
            0x2 => Self::DeliveryTimeout,
            0x3 => Self::SessionClosed,
            0x4 => Self::TooFarBehind,
            c => Self::Extension(c),
        }
    }
}

impl From<StreamResetErrorCode> for u64 {
    fn from(value: StreamResetErrorCode) -> Self {
        value.to_code()
    }
}

impl From<u64> for StreamResetErrorCode {
    fn from(value: u64) -> Self {
        Self::from_code(value)
    }
}
