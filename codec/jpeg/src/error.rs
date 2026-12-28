use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

use crate::Marker;

pub type JpegResult<T> = Result<T, JpegError>;

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum JpegError {
    #[context(from = WireCodecError, diagnostic)]
    #[error("JPEG wire data")]
    Wire,
    #[context]
    #[error("JPEG marker segment")]
    Segment,
    #[context]
    #[error("JPEG segment shorter than its syntax")]
    ShortSegment,
    #[error("invalid JPEG {field} value {value}")]
    Invalid { field: &'static str, value: u64 },
    #[error("JPEG {resource} exceeds the limit of {limit}")]
    Limit {
        resource: &'static str,
        limit: usize,
    },
    #[error("unexpected JPEG marker {0:?}")]
    Unexpected(Marker),
    #[error("unsupported JPEG marker {0:?}")]
    Unsupported(Marker),
}

impl Diagnostic for JpegError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Wire(err) | Self::Segment(err) | Self::ShortSegment(err) => {
                return err.diagnostic();
            }
            Self::Invalid { field, value } => {
                reason!("jpeg.invalid", field = *field, value = *value)
            }
            Self::Limit { resource, limit } => {
                reason!("jpeg.limit", resource = *resource, limit = *limit)
            }
            Self::Unexpected(marker) => {
                reason!("jpeg.unexpected_marker", marker = u8::from(*marker))
            }
            Self::Unsupported(marker) => {
                reason!("jpeg.unsupported_marker", marker = u8::from(*marker))
            }
        })
    }
}

pub(crate) fn invalid(field: &'static str, value: impl Into<u64>) -> JpegError {
    JpegError::Invalid {
        field,
        value: value.into(),
    }
}

impl JpegError {
    pub(super) fn is_eof(&self) -> bool {
        matches!(
            yams_diagnostics::find_source::<WireCodecError>(self),
            Some(WireCodecError::UnexpectedEof { .. })
        )
    }

    pub(super) fn needs_more_input(&self) -> bool {
        self.is_eof()
            && !yams_diagnostics::typed_causes::<Self>(self)
                .any(|cause| matches!(cause, Self::ShortSegment(_)))
    }
}
