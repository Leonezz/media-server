use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum StunClientError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("stun message error: {0}")]
    Message(#[from] stun_formats::errors::StunMessageError),
    #[error("stun request timed out")]
    Timeout,
}

pub type StunClientResult<T> = Result<T, StunClientError>;
