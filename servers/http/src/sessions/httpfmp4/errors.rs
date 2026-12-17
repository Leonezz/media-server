use std::io;

use thiserror::Error;

use mp4_adapter::errors::Mp4AdapterError;
use stream_center::errors::StreamCenterError;

#[derive(Debug, Error)]
pub enum HttpFmp4SessionError {
    #[error("authorization expired or out of scope")]
    Forbidden,
    #[error("no compatible tracks for HTTP-fMP4 playback")]
    NoCompatibleTracks,
    #[error("initial codec lookahead buffer exceeded budget")]
    LookaheadOverflow,
    #[error("timed out waiting for initial media track configuration")]
    InitTimeout,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("stream center error: {0}")]
    StreamCenterError(#[from] StreamCenterError),
    #[error("mp4 adapter error: {0}")]
    Mp4AdapterError(#[from] Mp4AdapterError),
}

pub type HttpFmp4SessionResult<T> = Result<T, HttpFmp4SessionError>;
