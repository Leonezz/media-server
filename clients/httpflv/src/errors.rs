//! Error types and result alias for `httpflv-client`.

use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum HttpFlvClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[error("flv format error: {0}")]
    FlvFormat(#[from] flv_formats::errors::FLVError),
    #[error("flv adapter error: {0}")]
    FlvAdapter(#[from] flv_adapter::errors::FlvAdapterError),
    #[error("wire codec error: {0}")]
    WireCodec(#[from] wire_codec::WireCodecError),
    #[error("invalid FLV header data_offset {actual} (expected 9..={max})")]
    InvalidHeaderDataOffset { actual: u32, max: u32 },
    #[error("invalid FLV PreviousTagSize: expected {expected}, got {actual}")]
    InvalidPreviousTagSize { expected: u32, actual: u32 },
    #[error("FLV tag data_size {data_size} exceeds configured limit {max}")]
    TagTooLarge { data_size: u32, max: u32 },
    #[error("unexpected HTTP status {status} {reason}: {body_preview}")]
    UnexpectedHttpStatus {
        status: u16,
        reason: String,
        body_preview: String,
    },
    #[error("HTTP-FLV stream read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),
    #[error("unexpected EOF in HTTP-FLV stream: {0}")]
    UnexpectedEof(&'static str),
}

pub type HttpFlvClientResult<T> = Result<T, HttpFlvClientError>;
