use thiserror::Error;

use mp4_adapter::errors::Mp4AdapterError;
use stream_center::errors::StreamCenterError;

#[derive(Error, Debug)]
pub enum CmafPackagerError {
    /// A single worker failure can wake several waiting playlist and segment readers.
    #[error("CMAF packaging failed")]
    Worker(#[source] std::sync::Arc<yams_diagnostics::ContextError>),
    #[error("forbidden")]
    Forbidden,
    #[error("stream center error: {0}")]
    StreamCenterError(#[from] StreamCenterError),
    #[error("mp4 adapter error: {0}")]
    Mp4AdapterError(#[from] Mp4AdapterError),
    #[error("CMAF initialization budget exhausted")]
    LookaheadOverflow(#[source] std::sync::Arc<yams_diagnostics::ContextError>),
    #[error("stream has no compatible tracks for HLS/CMAF playback")]
    NoCompatibleTracks,
    #[error("HLS/CMAF asset not found")]
    NotFound,
    #[error("timed out waiting for CMAF initialization segment")]
    InitTimeout,
    #[error("timed out waiting for LL-HLS playlist or partial segment")]
    BlockTimeout,
    #[error("bad HLS request: {0}")]
    BadRequest(&'static str),
}

pub type CmafPackagerResult<T> = Result<T, CmafPackagerError>;
