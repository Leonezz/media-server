use thiserror::Error;

use mp4_adapter::errors::Mp4AdapterError;
use stream_center::errors::StreamCenterError;

#[yams_diagnostics::with_context]
#[derive(Error, Debug)]
pub enum CmafPackagerError {
    /// A single worker failure can wake several waiting playlist and segment readers.
    #[error("CMAF packaging failed")]
    Worker(#[source] std::sync::Arc<yams_diagnostics::ContextError>),
    #[error("CMAF track configuration changed after initialization")]
    ConfigurationChanged(#[source] std::sync::Arc<yams_diagnostics::ContextError>),
    #[context]
    #[error("timed out waiting for stream center response")]
    ControlTimeout,
    #[error("CMAF worker timed out subscribing to stream center")]
    SubscribeTimeout(#[source] std::sync::Arc<yams_diagnostics::ContextError>),
    #[error("forbidden")]
    Forbidden,
    #[error("stream center error: {0}")]
    StreamCenterError(#[from] StreamCenterError),
    #[error("mp4 adapter error: {0}")]
    Mp4AdapterError(#[from] Mp4AdapterError),
    #[error("CMAF initialization budget exhausted")]
    LookaheadOverflow(#[source] std::sync::Arc<yams_diagnostics::ContextError>),
    #[error("CMAF media retention limit: {0}")]
    WindowLimit(#[source] super::window::WindowLimit),
    #[error("stream has no compatible tracks for the requested segment format")]
    NoCompatibleTracks,
    #[error("unsupported audio track {1:?} for {0:?}")]
    UnsupportedAudio(super::SegmentFormat, codec_common::audio::AudioCodecCommon),
    #[error("HLS/CMAF asset not found")]
    NotFound,
    #[error("timed out waiting for CMAF initialization segment")]
    InitTimeout,
    #[error("timed out waiting for LL-HLS playlist or partial segment")]
    BlockTimeout,
    #[error("bad HLS request: {0}")]
    BadRequest(&'static str),
}

impl CmafPackagerError {
    #[track_caller]
    pub(crate) fn describe_timeout(elapsed: tokio::time::error::Elapsed) -> Self {
        yams_diagnostics::ContextError::with_frame(
            elapsed,
            yams_diagnostics::frame!(
                "cmaf.describe",
                timeout_s = crate::sessions::STREAM_CENTER_CONTROL_TIMEOUT.as_secs()
            )
            .with_reason(yams_diagnostics::reason!("cmaf.describe_timeout")),
        )
        .into_variant(Self::ControlTimeout)
    }
}

pub type CmafPackagerResult<T> = Result<T, CmafPackagerError>;
