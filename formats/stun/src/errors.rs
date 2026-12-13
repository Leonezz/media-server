use thiserror::Error;

#[derive(Debug, Error)]
pub enum StunMessageError {
    #[error("io error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("syntax error: {0}")]
    SyntaxError(String),
    #[error("invalid attribute: {0}")]
    InvalidAttribute(String),
    #[error("STUN body exceeds the aligned 16-bit length limit")]
    MessageTooLong,
    #[error("STUN attribute {0:#06x} is managed by message signing")]
    ProtectedAttribute(u16),
    #[error("STUN method exceeds 12 bits: {0:#06x}")]
    InvalidMethod(u16),
    #[error("invalid message: {0}")]
    InvalidMessage(String),
    #[error("invalid utf8 in stun attribute: {0}")]
    InvalidUtf8(#[from] std::string::FromUtf8Error),
}

pub type StunMessageResult<T> = Result<T, StunMessageError>;
