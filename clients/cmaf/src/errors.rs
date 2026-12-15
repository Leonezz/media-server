//! Error types and result alias for `cmaf-client`.

use std::time::Duration;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CmafClientError {
    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),
    #[error("mp4 format error: {0}")]
    Mp4Format(#[from] mp4_formats::errors::Mp4FormatError),
    #[error("mp4 adapter error: {0}")]
    Mp4Adapter(#[from] mp4_adapter::errors::Mp4AdapterError),
    #[error("unexpected HTTP status {status}")]
    UnexpectedHttpStatus { status: u16 },
    #[error(
        "HTTP server responded early with status {status} before CMAF upload body completed ({bytes_sent} bytes sent)"
    )]
    EarlyServerResponse { status: u16, bytes_sent: u64 },
    #[error("CMAF ingest write stall timeout after {0:?}")]
    WriteStallTimeout(Duration),
}

pub type CmafClientResult<T> = Result<T, CmafClientError>;
