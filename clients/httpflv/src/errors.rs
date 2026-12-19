//! Error types and result alias for `httpflv-client`.

use std::time::Duration;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum HttpFlvClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[context(from = flv_formats::errors::FLVError, diagnostic)]
    #[error("invalid FLV stream")]
    FlvFormat,
    #[context(from = flv_adapter::errors::FlvAdapterError, diagnostic)]
    #[error("FLV tag conversion failed")]
    FlvAdapter,
    #[error("wire codec error: {0}")]
    WireCodec(#[from] wire_codec::WireCodecError),
    #[error("invalid FLV header data_offset {actual} (expected 9..={max})")]
    InvalidHeaderDataOffset { actual: u32, max: u32 },
    #[error("invalid FLV PreviousTagSize: expected {expected}, got {actual}")]
    InvalidPreviousTagSize { expected: u32, actual: u32 },
    #[error("FLV tag data_size {data_size} exceeds configured limit {max}")]
    TagTooLarge { data_size: u32, max: u32 },
    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },
    #[error("HTTP-FLV stream read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),
    #[error("unexpected EOF in FLV {stage} at byte {offset} ({buffered} bytes buffered)")]
    UnexpectedEof {
        stage: &'static str,
        offset: u64,
        buffered: usize,
    },
}

impl Diagnostic for HttpFlvClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::ClientUtils(error) => error.reason(),
            Self::FlvFormat(e) => e.diagnostic_or("flv.invalid_format"),
            Self::FlvAdapter(e) => e.diagnostic_or("flv.demux"),
            Self::WireCodec(error) => return error.diagnostic(),
            Self::InvalidHeaderDataOffset { actual, max } => {
                reason!("flv.header_offset", actual = *actual, max = *max)
            }
            Self::InvalidPreviousTagSize { expected, actual } => reason!(
                "flv.previous_tag_size",
                expected = *expected,
                actual = *actual
            ),
            Self::TagTooLarge { data_size, max } => {
                reason!("flv.tag_too_large", data_size = *data_size, max = *max)
            }
            Self::UnexpectedHttpStatus { status } => reason!("http.status", status = *status),
            Self::ReadIdleTimeout(_) => reason!("client.read_timeout"),
            Self::UnexpectedEof {
                stage,
                offset,
                buffered,
            } => reason!(
                "flv.unexpected_eof",
                stage = *stage,
                offset = *offset,
                buffered = *buffered
            ),
        })
    }
}

pub type HttpFlvClientResult<T> = Result<T, HttpFlvClientError>;
