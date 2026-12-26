//! Structural and semantic errors for the AV2 elementary stream.

use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum Av2CodecError {
    #[error("AV2 wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("invalid AV2 num_bytes_in_obu {0}, expected a nonzero 32-bit length")]
    InvalidObuSize(u64),
    #[error("invalid AV2 {field} value {value}")]
    InvalidField { field: &'static str, value: u64 },
    #[error("AV2 stream exceeds the limit of {max} OBUs")]
    ObuLimit { max: u32 },
    #[context]
    #[error("invalid OBU in AV2 stream")]
    StreamObu,
}

impl Av2CodecError {
    pub(crate) fn invalid(field: &'static str, value: impl Into<u64>) -> Self {
        Self::InvalidField {
            field,
            value: value.into(),
        }
    }
}

impl Diagnostic for Av2CodecError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref error) => return error.diagnostic(),
            Self::InvalidObuSize(bytes) => reason!("av2.obu_size", bytes),
            Self::InvalidField { field, value } => reason!("av2.invalid_field", field, value),
            Self::ObuLimit { max } => reason!("av2.obu_limit", max),
            Self::StreamObu(ref error) => return error.diagnostic(),
        })
    }
}

pub type Av2CodecResult<T> = Result<T, Av2CodecError>;
