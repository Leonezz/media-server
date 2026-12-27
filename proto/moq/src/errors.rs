use moq_formats::errors::MoqFormatError;
use thiserror::Error;
use yams_diagnostics::{ContextError, ContextFrame, Diagnostic, Reason, reason, with_context};

/// QUIC capabilities checked before either endpoint starts the application handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuicExtension {
    Datagram,
    ResetStreamAt,
}

impl QuicExtension {
    /// Only local, fixed text is safe to put in a QUIC close or a session event.
    pub const fn missing_reason(self) -> &'static str {
        match self {
            Self::Datagram => "QUIC DATAGRAM not negotiated",
            Self::ResetStreamAt => "QUIC RESET_STREAM_AT not negotiated",
        }
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum MoqProtoError {
    #[context]
    #[error("could not encode MoQ request")]
    EncodeRequest,
    #[error("MoQ request capacity exhausted")]
    RequestUnavailable,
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
    #[error("{}", .0.missing_reason())]
    MissingQuicExtension(QuicExtension),
    #[error("protocol error: {0}")]
    Protocol(&'static str),
    #[context]
    #[error("malformed MoQ message")]
    Decode,
    #[error("WebTransport CONNECT rejected with HTTP {0}")]
    ConnectRejected(u16),
    #[context]
    #[error("could not frame the outbound MoQ datagram")]
    WrapDatagram,
    #[context]
    #[error("QUIC rejected the outbound MoQ datagram")]
    SendDatagram,
}

impl MoqProtoError {
    #[track_caller]
    pub(crate) fn decode(error: MoqFormatError, operation: &'static str) -> Self {
        let frame = ContextFrame::new(operation).with_reason(error.diagnostic());
        ContextError::with_frame(error, frame).into_variant(Self::Decode)
    }
}

impl Diagnostic for MoqProtoError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::EncodeRequest(cause) => cause.diagnostic_or("moq.encode_request"),
            Self::RequestUnavailable => reason!("moq.request_unavailable"),
            Self::EncodeSubgroupHeader(_) => reason!("moq.encode_subgroup_header"),
            Self::EncodeObject(_) => reason!("moq.encode_object"),
            Self::EncodeDatagram(_) => reason!("moq.encode_datagram"),
            Self::TimeoutOverflow(stage) => reason!("moq.timeout_overflow", stage = *stage),
            Self::Format(error) => return error.diagnostic(),
            Self::EmptyPins => reason!("moq.empty_pins"),
            Self::Tls(_) => reason!("moq.tls"),
            Self::QuicConfig(_) => reason!("moq.quic_config"),
            Self::Connect(_) => reason!("moq.connect"),
            Self::MissingQuicExtension(QuicExtension::Datagram) => {
                reason!("moq.quic_datagram_required")
            }
            Self::MissingQuicExtension(QuicExtension::ResetStreamAt) => {
                reason!("moq.reset_stream_at_required")
            }
            Self::Protocol(_) => reason!("moq.protocol"),
            Self::Decode(cause) => cause.diagnostic_or("moq.decode"),
            Self::ConnectRejected(status) => reason!("moq.connect_rejected", status = *status),
            Self::WrapDatagram(cause) => cause.diagnostic_or("moq.wrap_datagram"),
            Self::SendDatagram(cause) => cause.diagnostic_or("moq.send_datagram"),
        })
    }
}

pub type MoqProtoResult<T> = Result<T, MoqProtoError>;
