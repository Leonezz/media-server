use moq_formats::errors::MoqFormatError;
use thiserror::Error;
use yams_diagnostics::{ContextError, ContextFrame, Diagnostic, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum MoqProtoError {
    #[context]
    #[error("could not encode MoQ subgroup header")]
    EncodeSubgroupHeader,
    #[context]
    #[error("could not encode MoQ subgroup object")]
    EncodeObject,
    #[context]
    #[error("could not encode MoQ datagram")]
    EncodeDatagram,
    #[error("MoQ {0} timeout is not representable")]
    TimeoutOverflow(&'static str),
    #[error("moq format error: {0}")]
    Format(#[from] moq_formats::errors::MoqFormatError),
    #[error("at least one certificate digest is required")]
    EmptyPins,
    #[context]
    #[error("TLS configuration failed")]
    Tls,
    #[context]
    #[error("QUIC configuration failed")]
    QuicConfig,
    #[context]
    #[error("QUIC connection failed")]
    Connect,
    #[error("protocol error: {0}")]
    Protocol(&'static str),
    #[context]
    #[error("malformed MoQ message")]
    Decode,
    #[error("WebTransport CONNECT rejected with HTTP {0}")]
    ConnectRejected(u16),
}

impl MoqProtoError {
    #[track_caller]
    pub(crate) fn decode(error: MoqFormatError, operation: &'static str) -> Self {
        let frame = ContextFrame::new(operation).with_reason(error.diagnostic());
        ContextError::with_frame(error, frame).into_variant(Self::Decode)
    }
}

pub type MoqProtoResult<T> = Result<T, MoqProtoError>;
