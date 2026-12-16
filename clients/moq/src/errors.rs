use std::io;

use moq_formats::transport::error_codes::RequestErrorCode;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MoqClientError {
    #[error("expected a non-empty native MOQT USE_VALUE credential")]
    InvalidCredential,

    #[error("invalid MoQ URL: {0}")]
    InvalidUrl(String),

    #[error("DNS resolution failed for '{0}'")]
    DnsResolution(String),

    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),

    #[error("moq wire format error: {0}")]
    Format(#[from] moq_formats::errors::MoqFormatError),

    #[error("moq media adapter error: {0}")]
    Adapter(#[from] moq_adapter::errors::MoqAdapterError),

    #[error("moq protocol error: {0}")]
    Proto(#[from] moq_proto::errors::MoqProtoError),

    #[error("MOQT request rejected ({code:?})")]
    RequestRejected { code: RequestErrorCode },

    #[error("MoQ operation timed out during {0}")]
    Timeout(&'static str),

    #[error("MoQ outbound publish queue full")]
    PublishQueueFull,

    #[error("MoQ connection closed")]
    ConnectionClosed,
}

pub type MoqClientResult<T> = Result<T, MoqClientError>;
