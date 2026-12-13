use std::io;

use mp4_adapter::errors::Mp4AdapterError;
use stream_center::errors::StreamCenterError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HttpFmp4SessionError {
    #[error("authorization expired or out of scope")]
    Forbidden,
    #[error("no compatible tracks for HTTP-fMP4 playback")]
    NoCompatibleTracks,
    #[error("invalid fMP4/CMAF stream: {0}")]
    InvalidStream(String),
    #[error("CMAF ingest initialization timed out waiting for moov")]
    InitTimeout,
    #[error("CMAF ingest read idle timeout")]
    ReadIdleTimeout,
    #[error("CMAF ingest request body read failed: {0}")]
    BodyRead(String),
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("stream center error: {0:?}")]
    StreamCenterError(#[from] StreamCenterError),
    #[error("mp4 adapter error: {0}")]
    Mp4AdapterError(#[from] Mp4AdapterError),
}

pub type HttpFmp4SessionResult<T> = Result<T, HttpFmp4SessionError>;
