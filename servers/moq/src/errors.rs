use std::io;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum MoqServerError {
    #[error("MoQ preparation cancelled")]
    Cancelled,
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("moq format error: {0}")]
    Format(#[from] moq_formats::errors::MoqFormatError),
    #[error("moq adapter error: {0}")]
    Adapter(#[from] moq_adapter::errors::MoqAdapterError),
    #[error("stream center error: {0}")]
    StreamCenter(#[from] stream_center::errors::StreamCenterError),
    #[error("certificate or TLS configuration error: {0}")]
    Tls(String),
    #[error("quic configuration error: {0}")]
    QuicConfig(String),
    #[error("session closed: {0}")]
    SessionClosed(String),
}

pub type MoqServerResult<T> = Result<T, MoqServerError>;
