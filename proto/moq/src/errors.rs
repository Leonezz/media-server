use thiserror::Error;

#[derive(Debug, Error)]
pub enum MoqProtoError {
    #[error("MoQ {0} timeout is not representable")]
    TimeoutOverflow(&'static str),
    #[error("moq format error: {0}")]
    Format(#[from] moq_formats::errors::MoqFormatError),
    #[error("tls configuration error: {0}")]
    Tls(String),
    #[error("quic configuration error: {0}")]
    QuicConfig(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("session closed: {0}")]
    SessionClosed(String),
}

pub type MoqProtoResult<T> = Result<T, MoqProtoError>;
