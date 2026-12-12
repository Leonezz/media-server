use std::io;

use flv_adapter::errors::FlvAdapterError;
use flv_formats::errors::FLVError;
use stream_center::errors::StreamCenterError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HttpFlvSessionError {
    #[error("authorization expired or out of scope")]
    Forbidden,
    #[error("no compatible tracks for this FLV mode")]
    NoCompatibleTracks,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("stream center process event failed: {0:?}")]
    StreamCenterError(#[from] StreamCenterError),
    #[error("process flv tag bytes failed: {0:?}")]
    FlvError(#[from] FLVError),
    #[error("flv adapter error: {0}")]
    FlvAdapterError(#[from] FlvAdapterError),
}

pub type HttpFlvSessionResult<T> = Result<T, HttpFlvSessionError>;
