//! Error types for RFC 6455 WebSocket framing, handshake, and reassembly.

use thiserror::Error;
use wire_codec::WireCodecError;

pub type WsFormatResult<T> = Result<T, WsFormatError>;

#[derive(Debug, Error)]
pub enum WsFormatError {
    #[error("wire error: {0}")]
    Wire(#[from] WireCodecError),
    #[error("reserved WebSocket RSV bits must be zero")]
    NonZeroRsvBits,
    #[error("invalid WebSocket opcode: {0}")]
    InvalidOpcode(u8),
    #[error("invalid WebSocket payload length encoding: {0}")]
    InvalidLength(&'static str),
    #[error("control frame violation: {0}")]
    InvalidControlFrame(&'static str),
    #[error("invalid WebSocket UTF-8 payload")]
    InvalidUtf8,
    #[error("masking requirement violated")]
    MaskingViolation,
    #[error("WebSocket message exceeds budget ({limit} bytes)")]
    MessageTooLarge { limit: usize },
    #[error("WebSocket fragment count exceeds limit ({limit})")]
    TooManyFragments { limit: usize },
    #[error("unexpected WebSocket continuation frame")]
    UnexpectedContinuation,
    #[error("expected continuation frame inside fragmented message")]
    ExpectedContinuation,
    #[error("invalid Sec-WebSocket-Key header")]
    InvalidHandshakeKey,
}
