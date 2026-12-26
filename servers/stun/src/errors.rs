use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum STUNSessionError {
    #[context(from = std::io::Error, diagnostic)]
    #[error("STUN transport I/O failed")]
    Io,
    #[context(from = stun_formats::errors::StunMessageError, diagnostic)]
    #[error("invalid STUN message")]
    MessageError,
    #[context(from = server_utils::tls::ServerTlsError, diagnostic)]
    #[error("invalid STUN DTLS configuration")]
    Dtls,
    #[context]
    #[error("STUN connection deadline exceeded")]
    Timeout,
}

impl Diagnostic for STUNSessionError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Io(e) | Self::MessageError(e) | Self::Dtls(e) => e.diagnostic(),
            Self::Timeout(_) => Some(reason!("stun.timeout")),
        }
    }
}

pub type STUNSessionResult<T> = Result<T, STUNSessionError>;

/// A packet rejected before any credential provider is consulted.
#[with_context]
#[derive(Debug, Error)]
pub enum StunRequestError {
    #[context]
    #[error("malformed STUN request")]
    Decode,
    #[context]
    #[error("malformed STUN credential attribute")]
    Credential,
    #[error("invalid STUN fingerprint")]
    BadFingerprint,
    #[error("expected a STUN request")]
    NonRequest,
}

impl StunRequestError {
    pub fn discard_reason(&self) -> stun_proto::validation::StunDiscardReason {
        use stun_proto::validation::StunDiscardReason;
        match self {
            Self::Decode(_) | Self::Credential(_) => StunDiscardReason::Malformed,
            Self::BadFingerprint => StunDiscardReason::BadFingerprint,
            Self::NonRequest => StunDiscardReason::NonRequest,
        }
    }
}

impl Diagnostic for StunRequestError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Decode(e) => e.diagnostic_or("stun.malformed"),
            Self::Credential(e) => e.diagnostic_or("stun.credential"),
            Self::BadFingerprint => reason!("stun.bad_fingerprint"),
            Self::NonRequest => reason!("stun.non_request"),
        })
    }
}

/// Local failures never justify a 401/403 response or a malformed-packet count.
#[with_context]
#[derive(Debug, Error)]
pub enum StunAuthFailure {
    #[context]
    #[error("STUN credential lookup timed out")]
    LookupTimeout,
    #[context]
    #[error("STUN credential provider unavailable")]
    Unavailable,
    #[error("STUN authentication response could not be encoded")]
    Rejection(#[from] stun_proto::validation::StunRejectionError),
}

impl Diagnostic for StunAuthFailure {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::LookupTimeout(_) => reason!("stun.lookup_timeout"),
            Self::Unavailable(_) => reason!("stun.provider_unavailable"),
            Self::Rejection(e) => e.diagnostic_or("stun.rejection_failed"),
        })
    }
}
