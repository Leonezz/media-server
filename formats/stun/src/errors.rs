use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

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

impl Diagnostic for StunMessageError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::IoError(error) => return error.diagnostic(),
            Self::Wire(error) => return error.diagnostic(),
            Self::SyntaxError(_) => reason!("stun.syntax"),
            Self::InvalidAttribute(_) => reason!("stun.invalid_attribute"),
            Self::InvalidMessage(_) => reason!("stun.invalid_message"),
            Self::MessageTooLong => reason!("stun.message_too_long"),
            Self::ProtectedAttribute(kind) => reason!("stun.protected_attribute", kind = *kind),
            Self::InvalidMethod(method) => reason!("stun.invalid_method", method = *method),
            Self::InvalidUtf8(error) => reason!(
                "stun.invalid_utf8",
                offset = error.utf8_error().valid_up_to()
            ),
        })
    }
}

pub type StunMessageResult<T> = Result<T, StunMessageError>;
