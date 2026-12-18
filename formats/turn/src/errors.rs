use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum TurnMessageError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wire error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("stun message error: {0}")]
    Stun(#[from] stun_formats::errors::StunMessageError),
    #[error("not a channel data message, first byte: {0}")]
    NotChannelData(u8),
    #[error("unknown turn first byte: {0}")]
    UnknownFirstByte(u8),
}

impl Diagnostic for TurnMessageError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Io(error) => error.diagnostic(),
            Self::Wire(error) => error.diagnostic(),
            Self::Stun(error) => error.diagnostic(),
            Self::NotChannelData(_) => Some(reason!("turn.not_channel_data")),
            Self::UnknownFirstByte(_) => Some(reason!("turn.unknown_frame")),
        }
    }
}

pub type TurnMessageResult<T> = Result<T, TurnMessageError>;
