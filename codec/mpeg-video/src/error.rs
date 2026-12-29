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
    #[error("MPEG video macroblock")]
    Macroblock,
    #[context]
    #[error("MPEG video block reconstruction")]
    Block,
    #[cfg(feature = "decode")]
    #[error("MPEG video decode cancelled")]
    Cancelled,
    #[cfg(feature = "decode")]
    #[error("MPEG-2 picture coverage expected macroblock {expected}, found {actual}")]
    Coverage { expected: usize, actual: usize },
    #[cfg(feature = "decode")]
    #[error("MPEG video motion component {value} outside [{low}, {high}]")]
    MotionRange { value: i32, low: i32, high: i32 },
    #[cfg(feature = "decode")]
    #[error("MPEG-2 motion prediction at ({x}, {y}) exceeds the coded reference grid")]
    MotionBounds { x: i32, y: i32 },
    #[cfg(feature = "decode")]
    #[error("missing MPEG video {direction} reference picture")]
    MissingReference { direction: crate::motion::Direction },
    #[error("MPEG-2 intra DC {value} exceeds the range for intra_dc_precision {precision}")]
    DcPrediction { value: i16, precision: u8 },
    #[error("MPEG-4 Visual layer unavailable for macroblock parsing ({})", reason.as_str())]
    DeferredLayer {
        reason: crate::visual::DeferredReason,
    },
    #[error("unsupported MPEG video {field} value {value}")]
    Unsupported { field: &'static str, value: u64 },
    #[error("invalid MPEG video {field} value {value}")]
    Invalid { field: &'static str, value: u64 },
    #[error("MPEG video {resource} exceeds the limit of {limit}")]
    Limit {
        resource: &'static str,
        limit: usize,
    },
    /// No sequence was supplied by this sample or its decoding context.
    #[error("missing active MPEG-2 sequence")]
    MissingSequence,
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
            #[cfg(feature = "decode")]
            Self::MotionRange { value, low, high } => reason!(
                "mpeg_video.motion_range",
                value = *value,
                low = *low,
                high = *high
            ),
            #[cfg(feature = "decode")]
            Self::MotionBounds { x, y } => reason!("mpeg_video.motion_bounds", x = *x, y = *y),
            #[cfg(feature = "decode")]
            Self::MissingReference { direction } => reason!(
                "mpeg_video.missing_reference",
                direction = direction.as_str()
            ),
            Self::DcPrediction { value, precision } => reason!(
                "mpeg_video.dc_prediction",
                value = *value,
                precision = *precision
            ),
            Self::DeferredLayer { reason: why } => {
                reason!("mpeg_video.deferred_layer", reason = why.as_str())
            }
            Self::Unsupported { field, value } => {
                reason!("mpeg_video.unsupported", field = *field, value = *value)
            }
            Self::Invalid { field, value } => {
                reason!("mpeg_video.invalid", field = *field, value = *value)
            }
            Self::Limit { resource, limit } => {
                reason!("mpeg_video.limit", resource = *resource, limit = *limit)
            }
            Self::MissingSequence => reason!("mpeg_video.missing_sequence"),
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
