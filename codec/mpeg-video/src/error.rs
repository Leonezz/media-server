use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

pub type VideoResult<T> = Result<T, VideoError>;

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[context(from = WireCodecError, diagnostic)]
    #[error("MPEG video wire data")]
    Wire,
    #[context]
    #[error("MPEG video start-code unit")]
    Unit,
    #[context]
    #[error("MPEG-2 video macroblock")]
    Macroblock,
    #[context]
    #[error("MPEG-2 video block reconstruction")]
    Block,
    #[cfg(feature = "decode")]
    #[error("MPEG-2 video decode cancelled")]
    Cancelled,
    #[cfg(feature = "decode")]
    #[error("MPEG-2 picture coverage expected macroblock {expected}, found {actual}")]
    Coverage { expected: usize, actual: usize },
    #[error("MPEG-2 intra DC {value} exceeds the range for intra_dc_precision {precision}")]
    DcPrediction { value: i16, precision: u8 },
    #[error("unsupported MPEG video {field} value {value}")]
    Unsupported { field: &'static str, value: u64 },
    #[error("invalid MPEG video {field} value {value}")]
    Invalid { field: &'static str, value: u64 },
    #[error("MPEG video {resource} exceeds the limit of {limit}")]
    Limit {
        resource: &'static str,
        limit: usize,
    },
    #[error("missing MPEG video {syntax}")]
    Missing { syntax: &'static str },
}

impl Diagnostic for VideoError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Wire(err) | Self::Unit(err) | Self::Macroblock(err) | Self::Block(err) => {
                return err.diagnostic();
            }
            #[cfg(feature = "decode")]
            Self::Cancelled => reason!("mpeg_video.cancelled"),
            #[cfg(feature = "decode")]
            Self::Coverage { expected, actual } => reason!(
                "mpeg_video.coverage",
                expected = *expected,
                actual = *actual
            ),
            Self::DcPrediction { value, precision } => reason!(
                "mpeg_video.dc_prediction",
                value = *value,
                precision = *precision
            ),
            Self::Unsupported { field, value } => {
                reason!("mpeg_video.unsupported", field = *field, value = *value)
            }
            Self::Invalid { field, value } => {
                reason!("mpeg_video.invalid", field = *field, value = *value)
            }
            Self::Limit { resource, limit } => {
                reason!("mpeg_video.limit", resource = *resource, limit = *limit)
            }
            Self::Missing { syntax } => reason!("mpeg_video.missing", syntax = *syntax),
        })
    }
}

pub(crate) fn invalid(field: &'static str, value: impl Into<u64>) -> VideoError {
    VideoError::Invalid {
        field,
        value: value.into(),
    }
}

pub(crate) fn unsupported(field: &'static str, value: impl Into<u64>) -> VideoError {
    VideoError::Unsupported {
        field,
        value: value.into(),
    }
}
