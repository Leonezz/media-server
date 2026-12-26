use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum SipProtoError {
    #[error("SIP format error: {0}")]
    Format(#[from] sip_formats::SipFormatError),
    #[error("authentication failed: {reason}")]
    AuthFailed { reason: &'static str },
    #[error("digest nonce expired")]
    NonceExpired,
    #[error("GB 35114 signature verification unavailable or rejected")]
    Gb35114Rejected,
    #[error("unknown registered device")]
    UnknownDevice,
    #[error("unknown active dialog")]
    UnknownDialog,
    #[error("invalid engine state for {action}")]
    InvalidState { action: &'static str },
    #[error("device limit reached ({limit})")]
    DeviceLimitReached { limit: usize },
}

impl Diagnostic for SipProtoError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Format(ref e) => return e.diagnostic(),
            Self::AuthFailed { reason: r } => reason!("sip.auth_failed", detail = r),
            Self::NonceExpired => reason!("sip.nonce_expired"),
            Self::Gb35114Rejected => reason!("sip.gb35114_rejected"),
            Self::UnknownDevice => reason!("sip.unknown_device"),
            Self::UnknownDialog => reason!("sip.unknown_dialog"),
            Self::InvalidState { action } => reason!("sip.invalid_state", action),
            Self::DeviceLimitReached { limit } => reason!("sip.device_limit", limit),
        })
    }
}

pub type SipProtoResult<T> = Result<T, SipProtoError>;
