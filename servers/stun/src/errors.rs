use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, find_source, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum STUNSessionError {
    #[context(from = std::io::Error)]
    #[error("STUN transport I/O failed")]
    Io,
    #[context(from = stun_formats::errors::StunMessageError)]
    #[error("invalid STUN message")]
    MessageError,
    #[context]
    #[error("STUN connection deadline exceeded")]
    Timeout,
}

impl Diagnostic for STUNSessionError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Io(_) => find_source::<std::io::Error>(self)?.diagnostic(),
            Self::MessageError(_) => {
                find_source::<stun_formats::errors::StunMessageError>(self)?.diagnostic()
            }
            Self::Timeout(_) => Some(reason!("stun.timeout")),
        }
    }
}

pub type STUNSessionResult<T> = Result<T, STUNSessionError>;
