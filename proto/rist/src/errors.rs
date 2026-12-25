use rist_formats::RistFormatError;
use rtp_formats::errors::RtpError;
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum RistProtoError {
    #[error("RIST format error: {0}")]
    Format(#[from] RistFormatError),

    #[error("RTP format error: {0}")]
    Rtp(#[from] RtpError),

    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("invalid RIST URL: {0}")]
    InvalidUrl(&'static str),

    #[error("RIST encryption (aes-type/secret) is not supported")]
    UnsupportedEncryption,

    #[error("invalid RIST packet: {0}")]
    InvalidPacket(&'static str),

    #[error("RIST session timed out")]
    Timeout,

    #[error("RIST session closed")]
    Closed,

    #[context]
    #[error("RIST operation failed")]
    Context,
}

pub type RistProtoResult<T> = Result<T, RistProtoError>;

impl Diagnostic for RistProtoError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Format(ref e) => return e.diagnostic(),
            Self::Rtp(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::InvalidUrl(detail) => reason!("rist.invalid_url", detail),
            Self::UnsupportedEncryption => reason!("rist.unsupported_encryption"),
            Self::InvalidPacket(detail) => reason!("rist.invalid_packet", detail),
            Self::Timeout => reason!("rist.timeout"),
            Self::Closed => reason!("rist.closed"),
            Self::Context(ref ctx) => return ctx.diagnostic(),
        })
    }
}
