use std::{io, sync::Arc};

use moq_formats::transport::error_codes::{RequestErrorCode, StreamResetErrorCode};
use moq_proto::{connection_driver::ConnectionClose, moqt_engine::OutboundSubgroupKey};
use thiserror::Error;

#[derive(Debug, Clone, Error)]
pub enum PublishFailure {
    #[error("MoQ publication input has already ended")]
    InputClosed,
    #[error("MoQ outbound publish queue full")]
    QueueFull,
    #[error("MoQ publish request could not be queued")]
    RequestUnavailable,
    #[error("MoQ object could not be queued for transmission")]
    ObjectUnavailable,
    // Both the terminal event and subsequent push attempts observe the first
    // error. Share the actual source without copying the object payload.
    #[error("MoQ object encoding failed")]
    Encoding(#[source] Arc<moq_proto::errors::MoqProtoError>),
    #[error("MoQ publication subgroup {key:?} stopped ({code:?})")]
    StreamStopped {
        key: OutboundSubgroupKey,
        code: StreamResetErrorCode,
    },
}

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
    Proto(#[source] Arc<moq_proto::errors::MoqProtoError>),

    #[error("too many pending MoQ FETCH controls")]
    ControlQueueFull,

    #[error("MOQT request rejected ({code:?})")]
    RequestRejected { code: RequestErrorCode },

    #[error("MoQ media stream reset before FIN ({0:?})")]
    MediaInterrupted(StreamResetErrorCode),

    #[error("MoQ operation timed out during {0}")]
    Timeout(&'static str),

    #[error("MoQ publish failed: {0}")]
    PublishFailed(#[from] PublishFailure),

    #[error("MoQ connection closed ({0:?})")]
    ConnectionClosed(ConnectionClose),
}

impl From<moq_proto::errors::MoqProtoError> for MoqClientError {
    fn from(error: moq_proto::errors::MoqProtoError) -> Self {
        Self::Proto(Arc::new(error))
    }
}

pub type MoqClientResult<T> = Result<T, MoqClientError>;
