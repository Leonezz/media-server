//! Distinct draft-23 registries. The same numeric value can have different meanings
//! in a connection close, request rejection, publication completion and stream reset.

use std::fmt;

use serde::{Deserialize, Serialize};
use wire_codec::InspectLabel;

// Keep each registered value in one place, including the inspection label.
macro_rules! registry {
    ($(#[$attr:meta])* $name:ident, $table:tt, $clause:tt, {$($variant:ident = $code:tt,)*}) => {
        $(#[$attr])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, InspectLabel)]
        #[inspect(rename_all = "SCREAMING_SNAKE_CASE", table = $table,
                  spec = media_standards::MOQT_23, clause = $clause)]
        pub enum $name {
            $(#[inspect(value = $code)]
            $variant,)*
            /// Preserve unrecognized and grease values when forwarding reports.
            #[inspect(none)]
            Extension(u64),
        }

        impl $name {
            pub const fn to_code(self) -> u64 {
                match self {
                    $(Self::$variant => $code,)*
                    Self::Extension(code) => code,
                }
            }

            /// Use §13 semantics locally without losing an unknown wire code.
            pub const fn effective(self) -> Self {
                match self {
                    Self::Extension(_) => Self::InternalError,
                    known => known,
                }
            }

            pub const fn from_code(code: u64) -> Self {
                match code {
                    $($code => Self::$variant,)*
                    other => Self::Extension(other),
                }
            }
        }

        impl From<$name> for u64 {
            fn from(value: $name) -> Self {
                value.to_code()
            }
        }

        impl From<u64> for $name {
            fn from(value: u64) -> Self {
                Self::from_code(value)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{self:?}({:#x})", self.to_code())
            }
        }
    };
}

registry! {
    /// MOQT session errors, §12.2.
    SessionErrorCode, "moqt.session_error", "16.12.1", {
        NoError = 0x0,
        InternalError = 0x1,
        Unauthorized = 0x2,
        ProtocolViolation = 0x3,
        InvalidRequestId = 0x4,
        DuplicateTrackAlias = 0x5,
        MalformedKeyValue = 0x6,
        InvalidPath = 0x8,
        MalformedPath = 0x9,
        GoawayTimeout = 0x10,
        ControlMessageTimeout = 0x11,
        DataStreamTimeout = 0x12,
        AuthTokenCacheOverflow = 0x13,
        DuplicateAuthTokenAlias = 0x14,
        MalformedAuthToken = 0x16,
        UnknownAuthTokenAlias = 0x17,
        ExpiredAuthToken = 0x18,
        InvalidAuthority = 0x19,
        MalformedAuthority = 0x1A,
        TooManyRequestUpdates = 0x1B,
        InvalidStreamHeader = 0x200,
        MalformedObject = 0x201,
        InvalidObjectStatus = 0x202,
        TruncatedObject = 0x203,
        MalformedMessage = 0x300,
        InvalidField = 0x301,
        InvalidTrackNamespace = 0x302,
        UnexpectedMessage = 0x303,
        RoleViolation = 0x304,
        InvalidParameter = 0x305,
        ClosedControlStream = 0x306,
        DeltaEncodingOverflow = 0x400,
        FieldLengthExceeded = 0x401,
    }
}

registry! {
    /// REQUEST_ERROR codes, §12.3.
    RequestErrorCode, "moqt.request_error", "16.12.2", {
        InternalError = 0x0,
        Unauthorized = 0x1,
        Timeout = 0x2,
        NotSupported = 0x3,
        MalformedAuthToken = 0x4,
        ExpiredAuthToken = 0x5,
        GoingAway = 0x6,
        ExcessiveLoad = 0x9,
        Unavailable = 0xA,
        DoesNotExist = 0x10,
        InvalidRange = 0x11,
        MalformedTrack = 0x12,
        Uninterested = 0x20,
        NamespaceTooLarge = 0x31,
        UnsupportedExtension = 0x33,
        Redirect = 0x34,
        ConflictingFilters = 0x35,
        InvalidFilter = 0x36,
    }
}

registry! {
    /// PUBLISH_DONE status codes, §12.4.
    PublishDoneCode, "moqt.publish_done", "16.12.3", {
        InternalError = 0x0,
        Unauthorized = 0x1,
        TrackEnded = 0x2,
        GoingAway = 0x4,
        TooFarBehind = 0x5,
        Expired = 0x6,
        ExpiredAuthToken = 0x7,
        UpdateFailed = 0x8,
        ExcessiveLoad = 0x9,
        MalformedTrack = 0x12,
    }
}

registry! {
    /// RESET_STREAM and STOP_SENDING codes, §12.5.
    StreamResetErrorCode, "moqt.stream_reset", "16.12.4", {
        InternalError = 0x0,
        Cancelled = 0x1,
        DeliveryTimeout = 0x2,
        SessionClosed = 0x3,
        GoingAway = 0x4,
        TooFarBehind = 0x5,
        ExpiredAuthToken = 0x7,
        ExcessiveLoad = 0x9,
        MalformedTrack = 0x12,
    }
}
