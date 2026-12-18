use thiserror::Error;

#[derive(Debug, Error)]
pub enum LiveCaptureError {
    #[error("invalid stream URL: {0}")]
    InvalidUrl(String),

    #[error("Strip transport requires HTTP-FLV, HTTP-fMP4, HLS or DASH")]
    StripTransportUnsupported,

    #[error("timed out waiting for capture to stop")]
    StopTimeout,

    #[error(
        "unsupported protocol scheme `{0}` (supported: http/https FLV, rtmp/rtmps, rtsp/rtsps, moq/moqt)"
    )]
    UnsupportedScheme(String),

    #[error("client session error: {0}")]
    ClientFailed(String),
}

pub type LiveCaptureResult<T> = Result<T, LiveCaptureError>;
