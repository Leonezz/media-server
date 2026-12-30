//! The CONNECT data stream is the concatenation of DATA payloads (RFC 9297
//! §§3.1–3.3). Capsule boundaries are independent of HTTP and QUIC framing.

use bytes::{Buf, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use super::{framing, peek_header};
use crate::{
    errors::{MoqFormatError, MoqFormatResult},
    varint::write_varint_u64,
};

const WT_CLOSE_SESSION: u64 = 0x2843;
const CODE_LEN: usize = size_of::<u32>();
const MAX_REASON_BYTES: usize = 1024;

fn reason_len(length: u64) -> MoqFormatResult<usize> {
    if !(CODE_LEN as u64..=(CODE_LEN + MAX_REASON_BYTES) as u64).contains(&length) {
        return Err(framing("invalid WT_CLOSE_SESSION length"));
    }
    Ok(length as usize - CODE_LEN)
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "wt_close_session",
    spec = media_standards::WEBTRANSPORT_HTTP3_17,
    syntax = "6",
    reference(spec = media_standards::RFC9297, clause = "3.2", role = syntax)
)]
#[wire_transient(capsule_type, domain = Fixed, doc = "WT_CLOSE_SESSION capsule type (0x2843).")]
#[wire_transient(
    length,
    domain = Numeric,
    unit = "bytes",
    doc = "Length of the code and UTF-8 error message."
)]
pub struct WebTransportClose {
    /// The WebTransport application protocol selects the error code space. HTTP/3 stream-error mapping does not apply.
    #[wire(domain = Contextual)]
    pub code: u32,
    /// UTF-8 application error message of at most 1024 bytes.
    #[wire(domain = Text)]
    pub reason: String,
}

impl std::fmt::Debug for WebTransportClose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebTransportClose")
            .field("code", &self.code)
            .field("reason_len", &self.reason.len())
            .finish()
    }
}

impl WebTransportClose {
    /// Truncate a locally supplied reason at a character boundary (§6).
    pub fn new(code: u32, reason: &str) -> Self {
        Self {
            code,
            reason: reason[..reason.floor_char_boundary(MAX_REASON_BYTES)].to_owned(),
        }
    }
}

impl WireInspect for WebTransportClose {
    type Error = MoqFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> MoqFormatResult<Self> {
        let f = &Self::F;
        c.try_map_quic_varint(f.capsule_type, |ty| {
            (ty == WT_CLOSE_SESSION)
                .then_some(())
                .ok_or_else(|| framing("expected WT_CLOSE_SESSION"))
        })?;
        let len = c.try_map_quic_varint(f.length, reason_len)?;
        let code = c.u32_be(f.code)?;
        let reason = c.try_map_bytes(f.reason, len, |bytes| {
            std::str::from_utf8(&bytes)
                .map(str::to_owned)
                .map_err(|source| MoqFormatError::InvalidUtf8 {
                    field: "wt_close_session.reason",
                    source,
                })
        })?;
        Ok(Self { code, reason })
    }
}

impl WireDecode for WebTransportClose {
    type Error = MoqFormatError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> MoqFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for WebTransportClose {
    type Error = MoqFormatError;
    fn encode(&self, writer: &mut ByteWriter<'_>) -> MoqFormatResult<()> {
        let len = (CODE_LEN + self.reason.len()) as u64;
        reason_len(len)?;
        writer.transaction(|w| {
            write_varint_u64(w, WT_CLOSE_SESSION)?;
            write_varint_u64(w, len)?;
            w.write_u32_be(self.code);
            w.write_slice(self.reason.as_bytes());
            Ok(())
        })
    }
}

#[derive(Default)]
enum Value {
    #[default]
    Header,
    Skip(u64),
    Close(usize),
    End,
}

/// Incremental RFC 9297 capsule framing for the single-session WT endpoint.
/// Retain at most two varints and a bounded WT_CLOSE_SESSION value. Unknown
/// capsules are skipped in place, including lengths larger than usize.
#[derive(Default)]
pub struct WebTransportCapsules {
    partial: BytesMut,
    value: Value,
}

impl WebTransportCapsules {
    pub fn receive(&mut self, mut data: &[u8]) -> MoqFormatResult<Option<WebTransportClose>> {
        while !data.is_empty() {
            match &mut self.value {
                Value::Header => {
                    // At most 16 bytes, including non-minimal varints.
                    self.partial.extend_from_slice(&data[..1]);
                    data = &data[1..];
                    if let Some((ty, len, _)) = peek_header(&self.partial) {
                        if ty == WT_CLOSE_SESSION {
                            self.value = Value::Close(CODE_LEN + reason_len(len)?);
                        } else {
                            self.partial.clear();
                            if len != 0 {
                                self.value = Value::Skip(len);
                            }
                        }
                    }
                }
                Value::Skip(remaining) => {
                    let n = (*remaining).min(data.len() as u64);
                    *remaining -= n;
                    data = &data[n as usize..];
                    if *remaining == 0 {
                        self.value = Value::Header;
                    }
                }
                Value::Close(remaining) => {
                    if data.len() > *remaining {
                        return Err(framing("data after WT_CLOSE_SESSION"));
                    }
                    self.partial.extend_from_slice(data);
                    *remaining -= data.len();
                    if *remaining == 0 {
                        self.value = Value::End;
                        return WebTransportClose::decode_exact(self.partial.split().freeze())
                            .map(Some);
                    }
                    break;
                }
                Value::End => return Err(framing("data after WT_CLOSE_SESSION")),
            }
        }
        Ok(None)
    }

    pub fn finish(&self) -> MoqFormatResult<()> {
        if matches!(self.value, Value::Header | Value::End) && self.partial.is_empty() {
            Ok(())
        } else {
            Err(framing("truncated WebTransport capsule"))
        }
    }
}
