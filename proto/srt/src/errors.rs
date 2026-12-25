use srt_formats::{SrtFormatError, SrtRejectReason};
use wire_codec::WireCodecError;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum SrtProtoError {
    #[error("SRT wire format error: {0}")]
    Format(#[from] SrtFormatError),

    #[error("wire codec error: {0}")]
    Wire(#[from] WireCodecError),

    #[error("invalid SRT URL: {0}")]
    InvalidUrl(&'static str),

    #[error("invalid SRT passphrase length (expected 10..=79 bytes)")]
    InvalidPassphraseLength,

    #[error("invalid SRT handshake: {0}")]
    InvalidHandshake(&'static str),

    #[error("invalid SRT SYN cookie")]
    InvalidSynCookie,

    #[error("SRT cryptographic error: {0}")]
    Crypto(&'static str),

    #[error("SRT secret mismatch or decryption failed")]
    BadSecret,

    #[error("SRT peer did not negotiate required encryption")]
    Unsecure,

    #[error("SRT handshake rejected by peer: {reason:?}")]
    Rejected { reason: SrtRejectReason },

    #[error("SRT send buffer full (capacity {capacity})")]
    BufferFull { capacity: usize },

    #[error("SRT payload length {len} exceeds limit {limit}")]
    PayloadTooLarge { len: usize, limit: usize },

    #[error("SRT session closed")]
    Closed,

    #[error("SRT session timed out")]
    Timeout,
}

pub type SrtProtoResult<T> = Result<T, SrtProtoError>;

impl Diagnostic for SrtProtoError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Format(ref e) => return e.diagnostic(),
            Self::Wire(ref e) => return e.diagnostic(),
            Self::InvalidUrl(detail) => reason!("srt.invalid_url", detail),
            Self::InvalidPassphraseLength => reason!("srt.invalid_passphrase_length"),
            Self::InvalidHandshake(detail) => reason!("srt.invalid_handshake", detail),
            Self::InvalidSynCookie => reason!("srt.invalid_syn_cookie"),
            Self::Crypto(detail) => reason!("srt.crypto", detail),
            Self::BadSecret => reason!("srt.bad_secret"),
            Self::Unsecure => reason!("srt.unsecure"),
            Self::Rejected { reason: r } => reason!("srt.rejected", code = r.to_wire()),
            Self::BufferFull { capacity } => reason!("srt.buffer_full", capacity),
            Self::PayloadTooLarge { len, limit } => reason!("srt.payload_too_large", len, limit),
            Self::Closed => reason!("srt.closed"),
            Self::Timeout => reason!("srt.timeout"),
        })
    }
}
