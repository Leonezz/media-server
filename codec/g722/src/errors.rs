use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum G722Error {
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("G.722 payload is empty")]
    EmptyPayload,
}

impl Diagnostic for G722Error {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref err) => return err.diagnostic(),
            Self::EmptyPayload => reason!("g722.empty_payload"),
        })
    }
}

pub type G722Result<T> = Result<T, G722Error>;
