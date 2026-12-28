//! Bounded Sans-I/O RFC 6455 §5.4 frame decoder and message reassembler.

use std::io::Cursor;

use bytes::{Bytes, BytesMut};
use wire_codec::{ByteReader, WireDecode};

use crate::{
    errors::{WsFormatError, WsFormatResult},
    frame::{WsFrame, WsFrameHeader, WsOpcode, is_valid_close_code},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Bytes),
    Ping(Bytes),
    Pong(Bytes),
    Close { code: Option<u16>, reason: String },
}

#[derive(Debug, Clone, Copy)]
pub struct WsAssemblerConfig {
    pub require_masked: bool,
    pub max_frame_bytes: usize,
    pub max_message_bytes: usize,
    pub max_fragments: usize,
}

impl WsAssemblerConfig {
    pub const fn server_default() -> Self {
        Self {
            require_masked: true,
            max_frame_bytes: 1024 * 1024,
            max_message_bytes: 4 * 1024 * 1024,
            max_fragments: 256,
        }
    }

    pub const fn client_default() -> Self {
        Self {
            require_masked: false,
            max_frame_bytes: 4 * 1024 * 1024,
            max_message_bytes: 8 * 1024 * 1024,
            max_fragments: 256,
        }
    }
}

pub struct WsMessageAssembler {
    cfg: WsAssemblerConfig,
    buf: BytesMut,
    frag_opcode: Option<WsOpcode>,
    frag_buf: BytesMut,
    frag_count: usize,
}

impl WsMessageAssembler {
    pub fn new(cfg: WsAssemblerConfig) -> Self {
        Self {
            cfg,
            buf: BytesMut::new(),
            frag_opcode: None,
            frag_buf: BytesMut::new(),
            frag_count: 0,
        }
    }

    pub fn push_bytes(&mut self, chunk: &[u8]) -> WsFormatResult<()> {
        // Reserve room for one full buffered frame plus coalesced next frame header/payload
        // bytes (e.g., trailing close/ping or next frame header in the same TCP read).
        let max_buf = self
            .cfg
            .max_message_bytes
            .saturating_add(self.cfg.max_frame_bytes)
            .saturating_add(14);
        if self.buf.len().saturating_add(chunk.len()) > max_buf {
            return Err(WsFormatError::MessageTooLarge {
                limit: self.cfg.max_message_bytes,
            });
        }
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    fn peek_complete_frame_len(&self) -> WsFormatResult<Option<(WsFrameHeader, usize)>> {
        if self.buf.len() < 2 {
            return Ok(None);
        }
        // RFC 6455 header is at most 14 bytes (2 base + 8 ext64 + 4 mask).
        // Decode directly from a borrowed slice with zero heap allocation.
        let peek = &self.buf[..self.buf.len().min(14)];
        let mut reader = ByteReader::new(Cursor::new(peek));
        let header = match WsFrameHeader::decode_wire(&mut reader) {
            Ok(h) => h,
            Err(WsFormatError::Wire(wire_codec::WireCodecError::UnexpectedEof { .. })) => {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        if header.masking_key.is_some() != self.cfg.require_masked {
            return Err(WsFormatError::MaskingViolation);
        }
        let payload_len =
            usize::try_from(header.payload_len()).map_err(|_| WsFormatError::MessageTooLarge {
                limit: self.cfg.max_frame_bytes,
            })?;
        if payload_len > self.cfg.max_frame_bytes {
            return Err(WsFormatError::MessageTooLarge {
                limit: self.cfg.max_frame_bytes,
            });
        }
        let total = header.encoded_len().saturating_add(payload_len);
        Ok((self.buf.len() >= total).then_some((header, total)))
    }

    /// Try to decode the next complete WebSocket message from buffered bytes.
    /// Returns `Ok(None)` when more network bytes are required.
    pub fn poll_message(&mut self) -> WsFormatResult<Option<WsMessage>> {
        loop {
            let Some((_header, total)) = self.peek_complete_frame_len()? else {
                return Ok(None);
            };
            let raw = self.buf.split_to(total).freeze();
            let frame = WsFrame::decode_exact(raw)?;
            let payload = frame.unmasked_payload();
            match frame.header.opcode {
                WsOpcode::Ping => return Ok(Some(WsMessage::Ping(payload))),
                WsOpcode::Pong => return Ok(Some(WsMessage::Pong(payload))),
                WsOpcode::Close => {
                    let (code, reason) = if payload.is_empty() {
                        (None, String::new())
                    } else {
                        let c = u16::from_be_bytes([payload[0], payload[1]]);
                        if !is_valid_close_code(c) {
                            return Err(WsFormatError::InvalidControlFrame("invalid close code"));
                        }
                        let r = std::str::from_utf8(&payload[2..])
                            .map_err(|_| WsFormatError::InvalidUtf8)?
                            .to_owned();
                        (Some(c), r)
                    };
                    return Ok(Some(WsMessage::Close { code, reason }));
                }
                op @ (WsOpcode::Text | WsOpcode::Binary) => {
                    if self.frag_opcode.is_some() {
                        return Err(WsFormatError::ExpectedContinuation);
                    }
                    if frame.header.fin {
                        return Ok(Some(Self::finalize_message(op, payload)?));
                    }
                    if payload.len() > self.cfg.max_message_bytes {
                        return Err(WsFormatError::MessageTooLarge {
                            limit: self.cfg.max_message_bytes,
                        });
                    }
                    self.frag_opcode = Some(op);
                    self.frag_buf.clear();
                    self.frag_buf.extend_from_slice(&payload);
                    self.frag_count = 1;
                }
                WsOpcode::Continuation => {
                    let Some(op) = self.frag_opcode else {
                        return Err(WsFormatError::UnexpectedContinuation);
                    };
                    self.frag_count += 1;
                    if self.frag_count > self.cfg.max_fragments {
                        return Err(WsFormatError::TooManyFragments {
                            limit: self.cfg.max_fragments,
                        });
                    }
                    if self.frag_buf.len().saturating_add(payload.len())
                        > self.cfg.max_message_bytes
                    {
                        return Err(WsFormatError::MessageTooLarge {
                            limit: self.cfg.max_message_bytes,
                        });
                    }
                    self.frag_buf.extend_from_slice(&payload);
                    if frame.header.fin {
                        self.frag_opcode = None;
                        self.frag_count = 0;
                        let assembled = self.frag_buf.split().freeze();
                        return Ok(Some(Self::finalize_message(op, assembled)?));
                    }
                }
            }
        }
    }

    fn finalize_message(op: WsOpcode, payload: Bytes) -> WsFormatResult<WsMessage> {
        match op {
            WsOpcode::Text => {
                let s =
                    String::from_utf8(payload.to_vec()).map_err(|_| WsFormatError::InvalidUtf8)?;
                Ok(WsMessage::Text(s))
            }
            WsOpcode::Binary => Ok(WsMessage::Binary(payload)),
            _ => unreachable!(),
        }
    }
}
