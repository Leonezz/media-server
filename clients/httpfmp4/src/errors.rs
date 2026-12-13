//! Error types and result alias for `httpfmp4-client`.

use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum HttpFmp4ClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[error("mp4 format error: {0}")]
    Mp4Format(#[from] mp4_formats::errors::Mp4FormatError),
    #[error("mp4 adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),
    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },
    #[error("HTTP-fMP4 stream read idle timeout after {0:?}")]
    ReadIdleTimeout(Duration),
    #[error("CMAF ingest write stall timeout after {0:?}")]
    WriteStallTimeout(Duration),
    #[error("unexpected EOF in HTTP-fMP4 stream: {0}")]
    UnexpectedEof(&'static str),
}

pub type HttpFmp4ClientResult<T> = Result<T, HttpFmp4ClientError>;
