use std::io;

use thiserror::Error;

use stun_formats::errors::StunMessageError;
use yams_diagnostics::{Diagnostic, Reason, find_source, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum StunClientError {
    #[context(from = io::Error)]
    #[error("STUN transport I/O failed")]
    Io,
    #[context(from = StunMessageError)]
    #[error("invalid STUN message")]
    Message,
    #[context]
    #[error("STUN transport deadline exceeded")]
    Timeout,
    #[error("STUN request timed out after {transmissions} transmissions")]
    Exhausted { transmissions: u32 },
    #[error("STUN connection closed before the response")]
    Closed,
}

impl Diagnostic for StunClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(_) => return find_source::<io::Error>(self)?.diagnostic(),
            Self::Message(_) => return find_source::<StunMessageError>(self)?.diagnostic(),
            Self::Timeout(_) => reason!("stun.timeout"),
            Self::Exhausted { transmissions } => {
                reason!("stun.exhausted", transmissions = *transmissions)
            }
            Self::Closed => reason!("stun.closed"),
        })
    }
}

pub type StunClientResult<T> = Result<T, StunClientError>;
