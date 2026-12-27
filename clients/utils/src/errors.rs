use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

use crate::dial::DialStage;

/// Keep the public protocol classification identical across HTTP backends.
/// Only a reviewed local explanation can be used for a direct violation.
#[with_context]
#[derive(Debug, Error)]
pub enum HttpProtocolError {
    #[error("{0}")]
    Violation(&'static str),
    #[error("HTTP response ended before the complete header block")]
    TruncatedHeaders,
    #[error("HTTP response ended with {remaining} body bytes still expected")]
    TruncatedBody { remaining: u64 },
    #[error("HTTP response ended before chunked framing was complete")]
    TruncatedChunk,
    #[error("ambiguous Location")]
    AmbiguousLocation,
    #[error("HTTP body exceeds {limit} bytes")]
    BodyLimit { limit: usize },
    #[error("HTTP {status} body has {actual} bytes for requested range [{start}, {end})")]
    RangeLength {
        status: u16,
        actual: usize,
        start: usize,
        end: usize,
    },
    #[context]
    #[error("HTTP handshake failed")]
    Handshake,
    #[context]
    #[error("HTTP connection failed")]
    Connection,
    #[context]
    #[error("HTTP request construction failed")]
    Request,
    #[context]
    #[error("invalid HTTP header")]
    Header,
    #[context]
    #[error("invalid HTTP status")]
    Status,
    #[context]
    #[error("HTTP response failed")]
    Response,
    #[context]
    #[error("HTTP body failed")]
    Body,
}

impl HttpProtocolError {
    /// Report transient connection loss independently of the HTTP backend.
    /// Syntax, framing policy and header validation errors are not outages.
    pub fn is_transport_interruption(&self) -> bool {
        if matches!(
            self,
            Self::TruncatedHeaders | Self::TruncatedBody { .. } | Self::TruncatedChunk
        ) {
            return true;
        }
        if !matches!(
            self,
            Self::Handshake(_) | Self::Connection(_) | Self::Response(_) | Self::Body(_)
        ) {
            return false;
        }
        #[cfg(feature = "hyper-client")]
        if let Some(error) = yams_diagnostics::find_source::<hyper::Error>(self) {
            if error.is_parse() || error.is_user() {
                return false;
            }
            if error.is_incomplete_message()
                || error.is_timeout()
                || error.is_closed()
                || error.is_canceled()
            {
                return true;
            }
        }
        interrupted_transport(self)
    }
}

/// Classify transient I/O interruptions inside a scoped transport operation.
/// Do not apply this to an arbitrary protocol error with a nested I/O cause.
pub fn interrupted_transport(error: &(dyn std::error::Error + 'static)) -> bool {
    use std::io::{Error, ErrorKind};
    yams_diagnostics::find_source::<Error>(error).is_some_and(|e| {
        matches!(
            e.kind(),
            ErrorKind::ConnectionRefused
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::WriteZero
                | ErrorKind::NetworkUnreachable
                | ErrorKind::HostUnreachable
                | ErrorKind::NotConnected
                | ErrorKind::NetworkDown
                | ErrorKind::Interrupted
                | ErrorKind::TimedOut
                | ErrorKind::UnexpectedEof
        )
    })
}

impl From<&'static str> for HttpProtocolError {
    fn from(message: &'static str) -> Self {
        Self::Violation(message)
    }
}

/// Shared HTTP and RTSP challenge syntax. Peer-provided values do not
/// belong in the error, even when an algorithm is not supported.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum AuthChallengeError {
    #[error("unsupported WWW-Authenticate scheme")]
    UnsupportedScheme,
    #[error("unsupported Digest algorithm")]
    UnsupportedAlgorithm,
    #[error("Digest challenge missing realm")]
    MissingRealm,
    #[error("Digest challenge missing nonce")]
    MissingNonce,
}

impl Diagnostic for AuthChallengeError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::UnsupportedScheme => reason!("auth.unsupported_scheme"),
            Self::UnsupportedAlgorithm => reason!("auth.digest_algorithm"),
            Self::MissingRealm => reason!("auth.digest_missing_realm"),
            Self::MissingNonce => reason!("auth.digest_missing_nonce"),
        })
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum ClientUtilsError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid url: {0}")]
    InvalidUrl(String),
    #[error("url parse error: {0}")]
    UrlParse(#[from] url::ParseError),
    #[context]
    #[error("invalid TLS server name")]
    ServerName,
    #[context]
    #[error("TLS initialization failed")]
    TlsInit,
    #[error(
        "system TLS root certificate store is empty (load_errors={load_errors}, rejected={rejected})"
    )]
    EmptySystemRootStore { load_errors: usize, rejected: usize },
    #[context]
    #[error("TLS handshake failed")]
    TlsHandshake,
    #[error("http protocol error: {0}")]
    HttpProtocol(#[from] HttpProtocolError),
    #[error("unexpected http status {status}: {reason}")]
    HttpStatus { status: u16, reason: String },
    #[error("http redirect limit ({0}) exceeded")]
    RedirectLimitExceeded(usize),
    #[context]
    #[error("datagram peer name resolution failed")]
    DatagramResolve,
    #[context]
    #[error("HTTP authentication challenge failed")]
    AuthChallenge,
    #[cfg(feature = "media-sink")]
    #[error("media delivery failed: {0}")]
    Delivery(#[from] media_core::delivery::DeliveryError),
    #[cfg(feature = "media-sink")]
    #[error("invalid media budget: {0}")]
    Limits(#[from] media_core::delivery::InvalidLimits),
    #[cfg(feature = "ws-client")]
    #[error("websocket protocol error: {0}")]
    Ws(#[from] ws_formats::WsFormatError),
    #[error("client session cancelled")]
    Cancelled,
    #[error("media sink stalled")]
    DeliveryTimeout,
    #[error("media sink closed")]
    SinkClosed,
    #[error("timeout must be positive and within representable clock range")]
    InvalidTimeout,
    #[error("dial timed out during {0:?}")]
    DialTimeout(crate::dial::DialStage),
    #[error("dial failed during {stage:?}: {source}")]
    Dial {
        stage: crate::dial::DialStage,
        #[source]
        source: Box<Self>,
    },
}

impl ClientUtilsError {
    pub fn reason(&self) -> Reason {
        let stage = |value: &DialStage| match value {
            DialStage::Resolve => "resolve",
            DialStage::Connect => "connect",
            DialStage::Configure => "configure",
            DialStage::Tls => "tls",
            DialStage::Protocol => "protocol",
        };
        match self {
            Self::Io(error) => error.diagnostic_or("client.io"),
            Self::InvalidUrl(_) | Self::UrlParse(_) => reason!("client.invalid_url"),
            Self::TlsInit(_) | Self::TlsHandshake(_) | Self::ServerName(_) => {
                reason!("client.tls")
            }
            Self::EmptySystemRootStore {
                load_errors,
                rejected,
            } => reason!(
                "client.system_roots_empty",
                load_errors = *load_errors,
                rejected = *rejected
            ),
            Self::HttpProtocol(err) => match err {
                HttpProtocolError::AmbiguousLocation => reason!("http.ambiguous_location"),
                HttpProtocolError::BodyLimit { limit } => {
                    reason!("http.body_limit", limit = *limit)
                }
                HttpProtocolError::RangeLength {
                    status,
                    actual,
                    start,
                    end,
                } => reason!(
                    "http.range_length",
                    status = *status,
                    actual = *actual,
                    start = *start,
                    end = *end
                ),
                HttpProtocolError::Violation(_) => reason!("http.protocol"),
                HttpProtocolError::TruncatedHeaders => reason!("http.truncated_headers"),
                HttpProtocolError::TruncatedBody { remaining } => {
                    reason!("http.truncated_body", remaining = *remaining)
                }
                HttpProtocolError::TruncatedChunk => reason!("http.truncated_chunk"),
                HttpProtocolError::Handshake(_) => reason!("http.handshake"),
                HttpProtocolError::Connection(_) => reason!("http.connection"),
                HttpProtocolError::Request(_) => reason!("http.request"),
                HttpProtocolError::Header(_) => reason!("http.header"),
                HttpProtocolError::Status(_) => reason!("http.invalid_status"),
                HttpProtocolError::Response(_) => reason!("http.response"),
                HttpProtocolError::Body(_) => reason!("http.body"),
            },
            Self::HttpStatus { status, .. } => reason!("http.status", status = *status),
            Self::RedirectLimitExceeded(limit) => reason!("http.redirect_limit", limit = *limit),
            Self::DatagramResolve(e) => e.diagnostic_or("client.resolve"),
            Self::AuthChallenge(e) => e.diagnostic_or("http.auth_challenge"),
            #[cfg(feature = "media-sink")]
            Self::Delivery(error) => {
                use media_core::delivery::DeliveryError;
                match error {
                    DeliveryError::FrameTooLarge => reason!("client.frame_too_large"),
                    DeliveryError::RecoveryTimeout => reason!("client.recovery_timeout"),
                    DeliveryError::Overloaded => reason!("client.delivery_overloaded"),
                    DeliveryError::MissingVideoDependency => {
                        reason!("client.missing_video_dependency")
                    }
                }
            }
            #[cfg(feature = "media-sink")]
            Self::Limits(_) => reason!("client.invalid_budget"),
            #[cfg(feature = "ws-client")]
            Self::Ws(_) => reason!("client.ws_protocol"),
            Self::Cancelled => reason!("client.cancelled"),
            Self::DeliveryTimeout => reason!("client.delivery_timeout"),
            Self::SinkClosed => reason!("client.sink_closed"),
            Self::InvalidTimeout => reason!("client.invalid_timeout"),
            Self::DialTimeout(at) => reason!("client.dial_timeout", stage = stage(at)),
            Self::Dial { stage: at, .. } => reason!("client.dial", stage = stage(at)),
        }
    }
}

pub type ClientUtilsResult<T> = Result<T, ClientUtilsError>;
