use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TurnClientError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("TURN encoding failed: {0}")]
    Encoding(#[from] turn_formats::errors::TurnMessageError),
    #[error("turn allocation failed: {0}")]
    AllocationFailed(String),
    #[error("turn session closed")]
    Closed,
}

pub type TurnClientResult<T> = Result<T, TurnClientError>;
