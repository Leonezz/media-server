use std::io;

use thiserror::Error;
use yams_diagnostics::with_context;

use mp4_adapter::errors::Mp4AdapterError;
use stream_center::errors::StreamCenterError;

#[with_context]
#[derive(Debug, Error)]
pub enum CmafIngestSessionError {
    #[error("authorization expired or out of scope")]
    Forbidden,
    #[error("invalid CMAF ingest stream: {0}")]
    InvalidStream(&'static str),
    #[error("CMAF ingest initialization timed out waiting for moov")]
    InitTimeout,
    #[error("CMAF ingest read idle timeout")]
    ReadIdleTimeout,
    #[context]
    #[error("timed out waiting for stream center response")]
    ControlTimeout,
    #[context]
    #[error("CMAF ingest request body read failed")]
    BodyRead,
    #[error("CMAF media frame ({0} bytes) exceeds publication budget")]
    FrameTooLarge(usize),
    #[error("CMAF publish channel closed")]
    PublishClosed,
    #[error("CMAF publish queue full")]
    PublishFull,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("stream center error: {0}")]
    StreamCenterError(#[from] StreamCenterError),
    #[context(from = Mp4AdapterError, diagnostic)]
    #[error("invalid CMAF media input")]
    Mp4AdapterError,
}

pub type CmafIngestSessionResult<T> = Result<T, CmafIngestSessionError>;
