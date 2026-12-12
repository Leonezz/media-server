use thiserror::Error;

#[derive(Debug, Error)]
pub enum LiveCaptureError {
    #[error("invalid URL `{0}`: {1}")]
    InvalidUrl(String, String),

    #[error(
        "unsupported protocol scheme `{0}` (supported: http/https FLV, rtmp/rtmps, rtsp/rtsps, moq/moqt)"
    )]
    UnsupportedScheme(String),

    #[error("client session error: {0}")]
    ClientFailed(String),
}

pub type LiveCaptureResult<T> = Result<T, LiveCaptureError>;
