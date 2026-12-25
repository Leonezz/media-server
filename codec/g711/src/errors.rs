use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum G711Error {
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid G.711 sample rate {rate} Hz (expected 8000..=48000)")]
    InvalidSampleRate { rate: u32 },
    #[error("invalid G.711 channel count {channels} (expected 1..=2)")]
    InvalidChannels { channels: u8 },
    #[error("G.711 payload is empty")]
    EmptyPayload,
    #[error("G.711 payload length {bytes} is not aligned to {channels} channels")]
    UnalignedPayload { bytes: usize, channels: u8 },
}

impl Diagnostic for G711Error {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref err) => return err.diagnostic(),
            Self::InvalidSampleRate { rate } => reason!("g711.sample_rate", rate),
            Self::InvalidChannels { channels } => reason!("g711.channels", channels),
            Self::EmptyPayload => reason!("g711.empty_payload"),
            Self::UnalignedPayload { bytes, channels } => {
                reason!("g711.unaligned_payload", bytes, channels)
            }
        })
    }
}

pub type G711Result<T> = Result<T, G711Error>;
