//! Error types for RFC 9605 SFrame syntax and optional cryptographic operations.

use thiserror::Error;
use wire_codec::WireCodecError;

pub type SFrameResult<T> = Result<T, SFrameError>;

#[derive(Debug, Error)]
pub enum SFrameError {
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("unsupported SFrame cipher suite: 0x{0:04x}")]
    UnsupportedCipherSuite(u16),
    #[error("invalid SFrame header: {0}")]
    InvalidHeader(&'static str),
    #[error("invalid SFrame key length: expected {expected} bytes, got {actual}")]
    InvalidKeyLength { expected: usize, actual: usize },
    #[error("SFrame payload truncated (minimum {min} bytes, got {actual})")]
    Truncated { min: usize, actual: usize },
    #[error("SFrame authentication failed")]
    AuthenticationFailed,
    #[error("SFrame replay or stale counter rejected")]
    ReplayRejected,
    #[error("SFrame crypto failure: {0}")]
    Crypto(&'static str),
}
