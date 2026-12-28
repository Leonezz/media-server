use std::io;

use thiserror::Error;

use turn_formats::errors::TurnMessageError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

pub use turn_proto::errors::TurnFailure;

#[with_context]
#[derive(Debug, Error)]
pub enum TurnClientError {
    #[context(from = io::Error, diagnostic)]
    #[error("TURN transport I/O failed")]
    Io,
    #[context(from = TurnMessageError, diagnostic)]
    #[error("TURN encoding failed")]
    Encoding,
    #[error("TURN transaction failed: {0}")]
    Protocol(#[from] TurnFailure),
    #[error("TURN timeout must be positive and within representable clock range")]
    InvalidTimeout,
    #[error("TURN TLS error")]
    Tls(#[from] client_utils::errors::NetworkError),
    #[error("TURN session closed")]
    Closed,
}

impl Diagnostic for TurnClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Io(e) | Self::Encoding(e) => return e.diagnostic(),
            Self::Tls(e) => e.reason(),
            Self::Protocol(error) => return error.diagnostic(),
            Self::InvalidTimeout => reason!("turn.invalid_timeout"),
            Self::Closed => reason!("turn.closed"),
        })
    }
}

pub type TurnClientResult<T> = Result<T, TurnClientError>;
