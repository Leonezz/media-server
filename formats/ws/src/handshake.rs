//! RFC 6455 §1.3 opening handshake key verification and `Sec-WebSocket-Accept` derivation.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha1::{Digest, Sha1};

use crate::errors::{WsFormatError, WsFormatResult};

const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Validate a 16-byte base64-encoded `Sec-WebSocket-Key` and compute `Sec-WebSocket-Accept`.
pub fn compute_websocket_accept(sec_websocket_key: &str) -> WsFormatResult<String> {
    let trimmed = sec_websocket_key.trim();
    let decoded = STANDARD
        .decode(trimmed)
        .map_err(|_| WsFormatError::InvalidHandshakeKey)?;
    if decoded.len() != 16 {
        return Err(WsFormatError::InvalidHandshakeKey);
    }
    let mut hasher = Sha1::new();
    hasher.update(trimmed.as_bytes());
    hasher.update(WS_GUID);
    let digest = hasher.finalize();
    Ok(STANDARD.encode(digest))
}
