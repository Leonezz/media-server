//! RTSP wire status codes. The status line's version selects their assignments.
use std::fmt;

use wire_codec::{
    InspectLabel, InspectValues, RefRole, SpecRef, ValueInfo, ValueKey, ValueStatus, ValueTable,
};

use super::version::RtspVersion;
use crate::errors::RtspMessageError;

pub(crate) struct StatusV1;
pub(crate) struct StatusV2;
const V2_CODES: &[SpecRef] =
    &[media_standards::RFC7826.reference(RefRole::ValueTable, Some("Table 4"))];

// One list drives the accepted business codes, their default phrases and both
// inspection tables. Some RTSP 1.0 codes are defined but not accepted by this
// decoder. A complete rejected token can still be inspected.
macro_rules! status_codes {
    (
        both { $($code:literal $variant:ident $name:ident $label:literal;)+ }
        v2_only { $($extra:literal $other:ident $other_name:ident $other_label:literal;)+ }
    ) => {
        pub mod status_description {
            $(pub const $name: &str = $label;)+
            $(pub const $other_name: &str = $other_label;)+
        }

        /// Accepted numeric codes. Variant names follow RTSP 2.0 and do not
        /// determine a response's meaning without its protocol version.
        #[repr(u16)]
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum RtspStatus {
            $($variant = $code,)+
            $($other = $extra,)+
        }

        impl TryFrom<u16> for RtspStatus {
            type Error = RtspMessageError;

            fn try_from(value: u16) -> Result<Self, Self::Error> {
                match value {
                    $($code => Ok(Self::$variant),)+
                    $($extra => Ok(Self::$other),)+
                    _ => Err(RtspMessageError::UnknownStatusCode(value)),
                }
            }
        }

        impl RtspStatus {
            pub(crate) const fn reason_phrase(self, version: &RtspVersion) -> Option<&'static str> {
                match (version, self) {
                    (RtspVersion::V1, $(Self::$variant)|+) => Some(self.v1_phrase()),
                    (RtspVersion::V2, _) => Some(self.default_phrase()),
                    _ => None,
                }
            }

            const fn default_phrase(self) -> &'static str {
                match self {
                    $(Self::$variant => status_description::$name,)+
                    $(Self::$other => status_description::$other_name,)+
                }
            }

            const fn decimal(self) -> &'static str {
                match self {
                    $(Self::$variant => stringify!($code),)+
                    $(Self::$other => stringify!($extra),)+
                }
            }
        }

        impl InspectValues for StatusV1 {
            const TABLE: &'static ValueTable = &ValueTable::new(
                "rtsp.status.v1",
                &[],
                &ValueTable::sorted([
                    $(RtspStatus::$variant.v1_assignment(),)+
                    v1_code(201, "Created"),
                    v1_code(250, "Low on Storage Space"),
                    v1_code(300, "Multiple Choices"),
                    v1_code(411, "Length Required"),
                ]),
            );
        }

        impl InspectValues for StatusV2 {
            const TABLE: &'static ValueTable = &ValueTable::new(
                "rtsp.status.v2",
                V2_CODES,
                &ValueTable::sorted([
                    $(RtspStatus::$variant.v2_assignment(),)+
                    $(RtspStatus::$other.v2_assignment(),)+
                ]),
            );
        }
    };
}

status_codes! {
    both {
        100 Continue CONTINUE "Continue";
        200 OK OK "OK";
        301 MovedPermanently MOVED_PERMANENTLY "Moved Permanently";
        302 Found FOUND "Found";
        303 SeeOther SEE_OTHER "See Other";
        304 NotModified NOT_MODIFIED "Not Modified";
        305 UseProxy USE_PROXY "Use Proxy";
        400 BadRequest BAD_REQUEST "Bad Request";
        401 Unauthorized UNAUTHORIZED "Unauthorized";
        402 PaymentRequired PAYMENT_REQUIRED "Payment Required";
        403 Forbidden FORBIDDEN "Forbidden";
        404 NotFound NOT_FOUND "Not Found";
        405 MethodNotAllowed METHOD_NOT_ALLOWED "Method Not Allowed";
        406 NotAcceptable NOT_ACCEPTABLE "Not Acceptable";
        407 ProxyAuthenticationRequired PROXY_AUTHENTICATION_REQUIRED "Proxy Authentication Required";
        408 RequestTimeout REQUEST_TIMEOUT "Request Timeout";
        410 Gone GONE "Gone";
        412 PreconditionFailed PRECONDITION_FAILED "Precondition Failed";
        413 RequestMessageBodyTooLarge REQUEST_MESSAGE_BODY_TOO_LARGE "Request Message Body Too Large";
        414 RequestUriTooLong REQUEST_URI_TOO_LONG "Request-URI Too Long";
        415 UnsupportedMediaType UNSUPPORTED_MEDIA_TYPE "Unsupported Media Type";
        451 ParameterNotUnderstood PARAMETER_NOT_UNDERSTOOD "Parameter Not Understood";
        452 Reserved RESERVED "reserved";
        453 NotEnoughBandwidth NOT_ENOUGH_BANDWIDTH "Not Enough Bandwidth";
        454 SessionNotFound SESSION_NOT_FOUND "Session Not Found";
        455 MethodNotValidInThisState METHOD_NOT_VALID_IN_THIS_STATE "Method Not Valid in This State";
        456 HeaderFieldNotValidForResource HEADER_FIELD_NOT_VALID_FOR_RESOURCE "Header Field Not Valid for Resource";
        457 InvalidRange INVALID_RANGE "Invalid Range";
        458 ParameterIsReadOnly PARAMETER_IS_READ_ONLY "Parameter Is Read-Only";
        459 AggregateOperationNotAllowed AGGREGATE_OPERATION_NOT_ALLOWED "Aggregate Operation Not Allowed";
        460 OnlyAggregateOperationAllowed ONLY_AGGREGATE_OPERATION_ALLOWED "Only Aggregate Operation Allowed";
        461 UnsupportedTransport UNSUPPORTED_TRANSPORT "Unsupported Transport";
        462 DestinationUnreachable DESTINATION_UNREACHABLE "Destination Unreachable";
        463 DestinationProhibited DESTINATION_PROHIBITED "Destination Prohibited";
        500 InternalServerError INTERNAL_SERVER_ERROR "Internal Server Error";
        501 NotImplemented NOT_IMPLEMENTED "Not Implemented";
        502 BadGateWay BAD_GATEWAY "Bad Gateway";
        503 ServiceUnavailable SERVICE_UNAVAILABLE "Service Unavailable";
        504 GatewayTimeout GATEWAY_TIMEOUT "Gateway Timeout";
        505 RtspVersionNotSupported RTSP_VERSION_NOT_SUPPORTED "RTSP Version Not Supported";
        551 OptionNotSupported OPTION_NOT_SUPPORTED "Option Not Supported";
    }
    v2_only {
        464 DataTransportNotReadyYet DATA_TRANSPORT_NOT_READY_YET "Data Transport Not Ready Yet";
        465 NotificationReasonUnknown NOTIFICATION_REASON_UNKNOWN "Notification Reason Unknown";
        466 KeyManagementError KEY_MANAGEMENT_ERROR "Key Management Error";
        470 ConnectionAuthorizationRequired CONNECTION_AUTHORIZATION_REQUIRED "Connection Authorization Required";
        471 ConnectionCredentialsNotAccepted CONNECTION_CREDENTIALS_NOT_ACCEPTED "Connection Credentials Not Accepted";
        472 FailureToEstablishSecureConnection FAILURE_TO_ESTABLISH_SECURE_CONNECTION "Failure to Establish Secure Connection";
        553 ProxyUnavailable PROXY_UNAVAILABLE "Proxy Unavailable";
    }
}

const fn v1_code(code: u16, label: &'static str) -> ValueInfo {
    const CODES: &[SpecRef] =
        &[media_standards::RFC2326.reference(RefRole::ValueTable, Some("7.1.1"))];
    ValueInfo {
        key: ValueKey::Exact(code as u64),
        label,
        summary: None,
        status: ValueStatus::Assigned,
        refs: CODES,
    }
}

impl RtspStatus {
    // A bare status can supply a phrase only if both editions agree.
    fn shared_phrase(self) -> Option<&'static str> {
        self.reason_phrase(&RtspVersion::V1)
            .filter(|phrase| *phrase == self.default_phrase())
    }

    const fn v1_phrase(self) -> &'static str {
        match self {
            Self::Found => "Moved Temporarily",
            Self::RequestTimeout => "Request Time-out",
            Self::RequestMessageBodyTooLarge => "Request Entity Too Large",
            Self::RequestUriTooLong => "Request-URI Too Large",
            Self::Reserved => "Conference Not Found",
            Self::DestinationProhibited => "Key Management Failure",
            Self::GatewayTimeout => "Gateway Time-out",
            _ => self.default_phrase(),
        }
    }

    const fn v1_assignment(self) -> ValueInfo {
        // RFC 2326 §11 reuses HTTP/1.1 (RFC 2068) status definitions.
        const PAYMENT: &[SpecRef] = &[
            media_standards::RFC2326.reference(RefRole::ValueTable, Some("7.1.1")),
            media_standards::RFC2068.reference(RefRole::Semantics, Some("10.4.3")),
        ];
        const CONFERENCE: &[SpecRef] =
            &[media_standards::RFC2326.reference(RefRole::ValueTable, Some("11.3.3"))];
        const KEY_MANAGEMENT: &[SpecRef] =
            &[media_standards::RFC4567.reference(RefRole::ValueTable, Some("3.2"))];
        let mut row = v1_code(self as u16, self.v1_phrase());
        match self {
            Self::PaymentRequired => {
                row.status = ValueStatus::Reserved;
                row.refs = PAYMENT;
            }
            Self::Reserved => row.refs = CONFERENCE,
            Self::DestinationProhibited => row.refs = KEY_MANAGEMENT,
            _ => {}
        }
        row
    }

    const fn v2_assignment(self) -> ValueInfo {
        const SEE_OTHER: &[SpecRef] =
            &[media_standards::RFC7826.reference(RefRole::Constraint, Some("17.3.4"))];
        const PAYMENT: &[SpecRef] =
            &[media_standards::RFC7826.reference(RefRole::Semantics, Some("17.4.3"))];
        const RESERVED: &[SpecRef] =
            &[media_standards::RFC7826.reference(RefRole::Constraint, Some("17.4.16"))];
        let (status, refs): (_, &[SpecRef]) = match self {
            Self::SeeOther => (ValueStatus::Forbidden, SEE_OTHER),
            Self::PaymentRequired => (ValueStatus::Reserved, PAYMENT),
            Self::Reserved => (ValueStatus::Reserved, RESERVED),
            _ => (ValueStatus::Assigned, &[]),
        };
        ValueInfo {
            key: ValueKey::Exact(self as u64),
            label: self.default_phrase(),
            summary: None,
            status,
            refs,
        }
    }
}

// An unbound status is just a number. The response reader supplies its version.
impl InspectLabel for RtspStatus {}

impl fmt::Debug for RtspStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&u16::from(*self), f)
    }
}

impl From<RtspStatus> for u16 {
    fn from(value: RtspStatus) -> Self {
        value as u16
    }
}

impl From<RtspStatus> for &'static str {
    fn from(value: RtspStatus) -> Self {
        value.shared_phrase().unwrap_or_else(|| value.decimal())
    }
}

impl fmt::Display for RtspStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.decimal())?;
        if let Some(phrase) = self.shared_phrase() {
            write!(f, " {phrase}")?;
        }
        Ok(())
    }
}
