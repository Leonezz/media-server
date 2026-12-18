use std::io;

use thiserror::Error;
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, reason, with_context};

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
    #[context]
    #[error("certificate or TLS configuration error")]
    Tls,
    #[context]
    #[error("QUIC configuration error")]
    QuicConfig,
}

impl Diagnostic for MoqServerError {
    fn diagnostic(&self) -> Option<Reason> {
        let (cause, code) = match self {
            Self::Cancelled => return Some(reason!("moq.cancelled")),
            Self::Bind(cause) => (cause, "moq.bind"),
            Self::Receive(cause) => (cause, "moq.receive"),
            Self::Tls(cause) => (cause, "moq.tls"),
            Self::QuicConfig(cause) => (cause, "moq.quic_config"),
        };
        Some(
            cause
                .context()
                .reason()
                .cloned()
                .unwrap_or_else(|| Reason::new(code)),
        )
    }
}

pub type MoqServerResult<T> = Result<T, MoqServerError>;

#[derive(Debug, Clone, Copy, Error)]
pub(crate) enum CertificateIssue {
    #[error("PEM exceeds size limit")]
    Oversized { role: &'static str, limit: u64 },
    #[error("empty PEM certificate chain")]
    EmptyChain,
    #[error("certificate is not yet valid")]
    NotYetValid,
    #[error("certificate has expired")]
    Expired,
}

impl From<CertificateIssue> for MoqServerError {
    #[track_caller]
    fn from(issue: CertificateIssue) -> Self {
        let reason = match issue {
            CertificateIssue::Oversized { role, limit } => {
                reason!("moq.pem_too_large", role, limit)
            }
            CertificateIssue::EmptyChain => reason!("moq.empty_chain"),
            CertificateIssue::NotYetValid => reason!("moq.certificate_not_yet_valid"),
            CertificateIssue::Expired => reason!("moq.certificate_expired"),
        };
        ContextError::with_frame(issue, frame!("moq.certificate").with_reason(reason))
            .into_variant(Self::Tls)
    }
}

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
