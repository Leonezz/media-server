use thiserror::Error;

#[derive(Debug, Error)]
pub enum STUNMessageError {
    #[error("io error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("syntax error: {0}")]
    SyntaxError(String),
    #[error("invalid attribute: {0}")]
    InvalidAttribute(String),
    #[error("invalid utf8 in stun attribute: {0}")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),
}

pub type StunResult<T> = Result<T, STUNMessageError>;
