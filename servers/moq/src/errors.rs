use std::io;

use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, Error)]
pub enum MoqServerError {
    #[error("MoQ preparation cancelled")]
    Cancelled,
    #[context]
    #[error("MoQ UDP bind failed")]
    Bind,
    #[context]
    #[error("MoQ UDP receive failed")]
    Receive,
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

#[derive(Debug, Error)]
pub(crate) enum DatagramError {
    #[error("no socket for the destination address family")]
    MissingSocket,
    #[error("datagram exceeds its transmit buffer")]
    InvalidBuffer,
    #[error("only {0} bytes of a datagram were sent")]
    ShortWrite(usize),
    #[error("UDP send failed")]
    Io(#[from] io::Error),
}

impl DatagramError {
    pub(crate) fn check_size(sent: usize, expected: usize) -> Result<(), Self> {
        if sent != expected {
            return Err(Self::ShortWrite(sent));
        }
        Ok(())
    }

    pub(crate) fn reason(&self) -> Reason {
        match self {
            Self::MissingSocket => reason!("moq.udp.missing_socket"),
            Self::InvalidBuffer => reason!("moq.udp.invalid_buffer"),
            Self::ShortWrite(sent) => reason!("moq.udp.short_write", sent = *sent),
            Self::Io(error) => error.diagnostic_or("moq.udp.send"),
        }
    }
}
