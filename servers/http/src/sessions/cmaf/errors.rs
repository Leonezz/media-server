use std::io;

use thiserror::Error;

use mp4_adapter::errors::Mp4AdapterError;
use stream_center::errors::StreamCenterError;

#[derive(Debug, Error)]
pub enum CmafIngestSessionError {
    #[error("authorization expired or out of scope")]
    Forbidden,
    #[error("invalid CMAF ingest stream: {0}")]
    InvalidStream(String),
    #[error("CMAF ingest initialization timed out waiting for moov")]
    InitTimeout,
    #[error("CMAF ingest read idle timeout")]
    ReadIdleTimeout,
    #[error("CMAF ingest request body read failed: {0}")]
    BodyRead(String),
    #[error("CMAF media frame ({0} bytes) exceeds publication budget")]
    FrameTooLarge(usize),
    #[error("CMAF publish channel closed: {0}")]
    PublishClosed(String),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("stream center error: {0}")]
    StreamCenterError(#[from] StreamCenterError),
    #[error("mp4 adapter error: {0}")]
    Mp4AdapterError(#[from] Mp4AdapterError),
}

pub type CmafIngestSessionResult<T> = Result<T, CmafIngestSessionError>;
