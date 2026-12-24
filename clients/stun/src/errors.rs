use std::io;

use thiserror::Error;

use stun_formats::errors::StunMessageError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum StunClientError {
    #[context(from = io::Error, diagnostic)]
    #[error("STUN transport I/O failed")]
    Io,
    #[context(from = StunMessageError, diagnostic)]
    #[error("invalid STUN message")]
    Message,
    #[error("STUN timeout must be positive and within representable clock range")]
    InvalidTimeout,
    #[context]
    #[error("STUN transport deadline exceeded")]
    Timeout,
    #[error("STUN request timed out after {transmissions} transmissions")]
    Exhausted { transmissions: u32 },
    #[error("STUN server rejected request with error code {code}")]
    Rejected { code: u16 },
    #[error("STUN response did not contain a mapped address")]
    MissingMappedAddress,
    #[error("unexpected STUN response message class")]
    UnexpectedResponse,
    #[error("STUN TLS error")]
    Tls(#[from] client_utils::errors::ClientUtilsError),
    #[error("STUN connection closed before the response")]
    Closed,
}

impl Diagnostic for StunClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(e) | Self::Message(e) => return e.diagnostic(),
            Self::Tls(e) => e.reason(),
            Self::InvalidTimeout => reason!("stun.invalid_timeout"),
            Self::Timeout(_) => reason!("stun.timeout"),
            Self::Exhausted { transmissions } => {
                reason!("stun.exhausted", transmissions = *transmissions)
            }
            Self::Rejected { code } => reason!("stun.rejected", code = *code),
            Self::MissingMappedAddress => reason!("stun.missing_mapped_address"),
            Self::UnexpectedResponse => reason!("stun.unexpected_response"),
            Self::Closed => reason!("stun.closed"),
        })
    }
}

pub type StunClientResult<T> = Result<T, StunClientError>;
