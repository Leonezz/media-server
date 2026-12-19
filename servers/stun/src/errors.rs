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
    #[context]
    #[error("STUN connection deadline exceeded")]
    Timeout,
}

impl Diagnostic for STUNSessionError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Io(e) | Self::MessageError(e) => e.diagnostic(),
            Self::Timeout(_) => Some(reason!("stun.timeout")),
        }
    }
}

pub type STUNSessionResult<T> = Result<T, STUNSessionError>;
