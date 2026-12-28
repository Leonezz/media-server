use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

use crate::{HuffmanClass, JpegError, TableId};

pub type DecodeResult<T> = Result<T, DecodeError>;

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[context(from = JpegError, diagnostic)]
    #[error("JPEG image syntax")]
    Syntax,
    #[context(from = WireCodecError, diagnostic)]
    #[error("JPEG coded bits")]
    Wire,
    #[context(from = wire_codec::GraftError, diagnostic)]
    #[error("JPEG entropy inspection")]
    Inspect,
    #[context]
    #[error("JPEG scan")]
    Scan,
    #[context]
    #[error("JPEG entropy interval")]
    Interval,
    #[error("JPEG component {component} needs quantizer {id:?}")]
    MissingQuantizer { component: u8, id: TableId },
    #[error("JPEG scan needs {class:?} Huffman table {id:?}")]
    MissingHuffman { class: HuffmanClass, id: TableId },
    #[error("invalid JPEG {field} value {value}")]
    Invalid { field: &'static str, value: i64 },
    #[error("JPEG {resource} exceeds the limit of {limit}")]
    Limit {
        resource: &'static str,
        limit: usize,
    },
    #[error("JPEG decode cancelled")]
    Cancelled,
}

impl Diagnostic for DecodeError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Inspect(err)
            | Self::Syntax(err)
            | Self::Wire(err)
            | Self::Scan(err)
            | Self::Interval(err) => {
                return err.diagnostic();
            }
            Self::Invalid { field, value } => {
                reason!("jpeg.decode.invalid", field = *field, value = *value)
            }
            Self::Limit { resource, limit } => {
                reason!("jpeg.decode.limit", resource = *resource, limit = *limit)
            }
            Self::MissingQuantizer { component, id } => reason!(
                "jpeg.decode.missing_quantizer",
                component = *component,
                id = u8::from(*id)
            ),
            Self::MissingHuffman { class, id } => reason!(
                "jpeg.decode.missing_huffman",
                class = *class as u8,
                id = u8::from(*id)
            ),
            Self::Cancelled => reason!("jpeg.decode.cancelled"),
        })
    }
}

pub(super) fn invalid(field: &'static str, value: impl Into<i64>) -> DecodeError {
    DecodeError::Invalid {
        field,
        value: value.into(),
    }
}

pub(super) fn bounded(resource: &'static str, size: usize, limit: usize) -> DecodeResult<()> {
    if size > limit {
        Err(DecodeError::Limit { resource, limit })
    } else {
        Ok(())
    }
}
