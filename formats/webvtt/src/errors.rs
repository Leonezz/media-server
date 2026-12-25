use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason};

pub type WebVttResult<T> = Result<T, WebVttError>;

#[derive(Debug, Error)]
pub enum WebVttError {
    #[error("wire codec error: {0}")]
    Wire(#[from] wire_codec::WireCodecError),
    #[error("missing WEBVTT signature at start of document")]
    MissingHeader,
    #[error("invalid WebVTT timestamp at byte {byte_offset:?}: {detail}")]
    InvalidTimestamp {
        detail: &'static str,
        byte_offset: Option<usize>,
    },
    #[error("invalid WebVTT cue timing line at byte {byte_offset:?}: {detail}")]
    InvalidTimingLine {
        detail: &'static str,
        byte_offset: Option<usize>,
    },
    #[error("WebVTT cue end {end_ms}ms precedes start {start_ms}ms")]
    ReversedCueTimes { start_ms: u64, end_ms: u64 },
    #[error("invalid WebVTT field `{field}`: {detail}")]
    InvalidField {
        field: &'static str,
        detail: &'static str,
    },
}

impl Diagnostic for WebVttError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Wire(e) => return e.diagnostic(),
            Self::MissingHeader => reason!("webvtt.missing_header"),
            Self::InvalidTimestamp { byte_offset, .. } => {
                let r = reason!("webvtt.invalid_timestamp");
                match byte_offset {
                    Some(off) => r.field("byte_offset", *off),
                    None => r,
                }
            }
            Self::InvalidTimingLine { byte_offset, .. } => {
                let r = reason!("webvtt.invalid_timing");
                match byte_offset {
                    Some(off) => r.field("byte_offset", *off),
                    None => r,
                }
            }
            Self::ReversedCueTimes { .. } => reason!("webvtt.reversed_cue_times"),
            Self::InvalidField { field, .. } => reason!("webvtt.invalid_field", field = *field),
        })
    }
}
