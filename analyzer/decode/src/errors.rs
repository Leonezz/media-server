use thiserror::Error;

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("frame not found: #{0}")]
    FrameNotFound(u32),

    #[error("unsupported track kind for operation: {0}")]
    UnsupportedTrack(String),

    #[error("decoder failed: {0}")]
    DecoderFailed(String),
}

pub type DecodeResult<T> = Result<T, DecodeError>;
