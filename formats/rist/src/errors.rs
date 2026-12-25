use thiserror::Error;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, Error)]
pub enum RistFormatError {
    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("invalid RIST GRE header: {0}")]
    InvalidGre(&'static str),

    #[error("invalid RIST RTCP APP packet: {0}")]
    InvalidRtcpApp(&'static str),

    #[error("RIST Range NACK exceeds maximum range count ({limit})")]
    TooManyRanges { count: usize, limit: usize },
}

pub type RistFormatResult<T> = Result<T, RistFormatError>;

impl Diagnostic for RistFormatError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Wire(ref e) => return e.diagnostic(),
            Self::InvalidGre(detail) => reason!("rist.invalid_gre", detail),
            Self::InvalidRtcpApp(detail) => reason!("rist.invalid_rtcp_app", detail),
            Self::TooManyRanges { count, limit } => {
                reason!("rist.too_many_ranges", count, limit)
            }
        })
    }
}
