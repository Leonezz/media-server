//! RFC 6455 §5.2 WebSocket base frame wire syntax and single-cursor `WireInspect`.

use std::borrow::Cow;

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue,
    WireDecode, WireEncode, WireInspect, WireSchema,
};

use crate::errors::{WsFormatError, WsFormatResult};

pub const MAX_CONTROL_FRAME_PAYLOAD: usize = 125;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
pub enum WsOpcode {
    Continuation = 0x0,
    Text = 0x1,
    Binary = 0x2,
    Close = 0x8,
    Ping = 0x9,
    Pong = 0xA,
}

impl WsOpcode {
    pub const fn from_u8(raw: u8) -> WsFormatResult<Self> {
        match raw {
            0x0 => Ok(Self::Continuation),
            0x1 => Ok(Self::Text),
            0x2 => Ok(Self::Binary),
            0x8 => Ok(Self::Close),
            0x9 => Ok(Self::Ping),
            0xA => Ok(Self::Pong),
            other => Err(WsFormatError::InvalidOpcode(other)),
        }
    }

    pub const fn is_control(self) -> bool {
        (self as u8) & 0x08 != 0
    }
}

/// Redacted wrapper for the 4-byte RFC 6455 masking key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RedactedMaskKey(pub [u8; 4]);

impl std::fmt::Debug for RedactedMaskKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<mask>")
    }
}

impl InspectLabel for RedactedMaskKey {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Borrowed("<mask>"))
    }
}

#[inline]
pub fn apply_mask(data: &mut [u8], key: [u8; 4]) {
    for (i, byte) in data.iter_mut().enumerate() {
        *byte ^= key[i & 3];
    }
}

#[inline]
pub fn is_valid_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1011 | 3000..=4999)
}

/// WebSocket base frame header carrying flags, opcode, payload length, and optional mask.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ws_frame_header", spec = media_standards::RFC6455, syntax = "5.2")]
#[wire_scope(
    byte0,
    doc = "First header byte containing FIN, RSV1..RSV3, and opcode."
)]
#[wire_scope(
    byte1,
    doc = "Second header byte containing MASK flag and 7-bit payload length code."
)]
#[wire_computed(
    payload_len,
    doc = "Resolved payload length in bytes from inline or extended length fields."
)]
pub struct WsFrameHeader {
    /// Final fragment flag indicating whether this frame completes a message.
    pub fin: bool,
    /// Extension reservation bit 1, required to be zero unless negotiated.
    pub rsv1: bool,
    /// Extension reservation bit 2, required to be zero unless negotiated.
    pub rsv2: bool,
    /// Extension reservation bit 3, required to be zero unless negotiated.
    pub rsv3: bool,
    /// Four-bit opcode identifying frame interpretation.
    pub opcode: WsOpcode,
    /// Mask flag indicating whether a 4-byte masking key follows and payload is masked.
    pub masked: bool,
    /// Seven-bit payload length or sentinel selecting 16-bit (126) or 64-bit (127) extended length.
    pub payload_len_code: u8,
    /// Unsigned 16-bit extended payload length present when length code is 126.
    pub ext_payload_len_16: Option<u16>,
    /// Unsigned 64-bit extended payload length present when length code is 127.
    pub ext_payload_len_64: Option<u64>,
    /// Four-byte client masking key present when the MASK bit is set.
    pub masking_key: Option<RedactedMaskKey>,
}

impl WsFrameHeader {
    pub fn payload_len(&self) -> u64 {
        if let Some(n) = self.ext_payload_len_64 {
            n
        } else if let Some(n) = self.ext_payload_len_16 {
            u64::from(n)
        } else {
            u64::from(self.payload_len_code)
        }
    }

    pub fn encoded_len(&self) -> usize {
        2 + if self.ext_payload_len_64.is_some() {
            8
        } else if self.ext_payload_len_16.is_some() {
            2
        } else {
            0
        } + if self.masking_key.is_some() { 4 } else { 0 }
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> WsFormatResult<Self> {
        let (fin, rsv1, rsv2, rsv3, opcode) =
            cursor.msb_fields::<1, _, _, _, _>(Self::F.byte0, |bc| {
                let fin = bc.bit(Self::F.fin)?;
                let rsv1 = bc.bit(Self::F.rsv1)?;
                let rsv2 = bc.bit(Self::F.rsv2)?;
                let rsv3 = bc.bit(Self::F.rsv3)?;
                if rsv1 || rsv2 || rsv3 {
                    return Err(WsFormatError::NonZeroRsvBits);
                }
                let opcode =
                    bc.try_map_bits(Self::F.opcode, 4, |raw| WsOpcode::from_u8(raw as u8))?;
                Ok::<_, WsFormatError>((fin, rsv1, rsv2, rsv3, opcode))
            })?;
        let (masked, payload_len_code) =
            cursor.msb_fields::<1, _, _, _, _>(Self::F.byte1, |bc| {
                let masked = bc.bit(Self::F.masked)?;
                let len_code = bc.u8_bits(Self::F.payload_len_code, 7)?;
                Ok::<_, WsFormatError>((masked, len_code))
            })?;
        let (ext_payload_len_16, ext_payload_len_64, resolved_len) = match payload_len_code {
            0..=125 => (None, None, u64::from(payload_len_code)),
            126 => {
                let v = cursor.try_map_bytes(Self::F.ext_payload_len_16, 2, |b| {
                    let n = u16::from_be_bytes([b[0], b[1]]);
                    if n < 126 {
                        Err(WsFormatError::InvalidLength("non-minimal 16-bit length"))
                    } else {
                        Ok(n)
                    }
                })?;
                (Some(v), None, u64::from(v))
            }
            127 => {
                let v = cursor.try_map_bytes(Self::F.ext_payload_len_64, 8, |b| {
                    let n = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                    if (n & (1 << 63)) != 0 || n <= 65_535 {
                        Err(WsFormatError::InvalidLength(
                            "invalid or non-minimal 64-bit length",
                        ))
                    } else {
                        Ok(n)
                    }
                })?;
                (None, Some(v), v)
            }
            _ => unreachable!("7-bit length code"),
        };
        if opcode.is_control() && (!fin || resolved_len > MAX_CONTROL_FRAME_PAYLOAD as u64) {
            return Err(WsFormatError::InvalidControlFrame(
                "control frames must be final and <= 125 bytes",
            ));
        }
        let masking_key = if masked {
            let key = cursor.try_map_bytes(Self::F.masking_key, 4, |b| {
                Ok::<_, WsFormatError>(RedactedMaskKey([b[0], b[1], b[2], b[3]]))
            })?;
            Some(key)
        } else {
            None
        };
        cursor.computed(Self::F.payload_len, || {
            (SyntaxValue::UInt(resolved_len), None)
        });
        Ok(Self {
            fin,
            rsv1,
            rsv2,
            rsv3,
            opcode,
            masked,
            payload_len_code,
            ext_payload_len_16,
            ext_payload_len_64,
            masking_key,
        })
    }
}

impl WireInspect for WsFrameHeader {
    type Error = WsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> WsFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for WsFrameHeader {
    type Error = WsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> WsFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for WsFrameHeader {
    type Error = WsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> WsFormatResult<()> {
        if self.rsv1 || self.rsv2 || self.rsv3 {
            return Err(WsFormatError::NonZeroRsvBits);
        }
        let len = self.payload_len();
        if self.opcode.is_control() && (!self.fin || len > MAX_CONTROL_FRAME_PAYLOAD as u64) {
            return Err(WsFormatError::InvalidControlFrame(
                "control frames must be final and <= 125 bytes",
            ));
        }
        let byte0 = (u8::from(self.fin) << 7) | (self.opcode as u8 & 0x0F);
        let byte1 = (u8::from(self.masked) << 7) | (self.payload_len_code & 0x7F);
        writer.write_u8(byte0);
        writer.write_u8(byte1);
        if let Some(n) = self.ext_payload_len_16 {
            writer.write_u16_be(n);
        } else if let Some(n) = self.ext_payload_len_64 {
            writer.write_u64_be(n);
        }
        if let Some(key) = self.masking_key {
            writer.write_slice(&key.0);
        }
        Ok(())
    }
}

/// Complete WebSocket frame consisting of header and payload bytes.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ws_frame", spec = media_standards::RFC6455, syntax = "5.2")]
pub struct WsFrame {
    /// Base frame header specifying framing flags, opcode, length, and optional masking key.
    pub header: WsFrameHeader,
    /// Frame payload bytes as carried on the wire (masked if header.masked is true).
    pub payload: Bytes,
}

impl WsFrame {
    pub fn new(
        fin: bool,
        opcode: WsOpcode,
        payload: Bytes,
        mask: Option<[u8; 4]>,
    ) -> WsFormatResult<Self> {
        let len = payload.len() as u64;
        if opcode.is_control() && (!fin || len > MAX_CONTROL_FRAME_PAYLOAD as u64) {
            return Err(WsFormatError::InvalidControlFrame(
                "control frames must be final and <= 125 bytes",
            ));
        }
        let (code, ext16, ext64) = if len <= 125 {
            (len as u8, None, None)
        } else if len <= u16::MAX as u64 {
            (126, Some(len as u16), None)
        } else {
            (127, None, Some(len))
        };
        let wire_payload = if let Some(key) = mask {
            let mut v = payload.to_vec();
            apply_mask(&mut v, key);
            Bytes::from(v)
        } else {
            payload
        };
        Ok(Self {
            header: WsFrameHeader {
                fin,
                rsv1: false,
                rsv2: false,
                rsv3: false,
                opcode,
                masked: mask.is_some(),
                payload_len_code: code,
                ext_payload_len_16: ext16,
                ext_payload_len_64: ext64,
                masking_key: mask.map(RedactedMaskKey),
            },
            payload: wire_payload,
        })
    }

    pub fn binary(payload: Bytes) -> Self {
        Self::new(true, WsOpcode::Binary, payload, None).expect("valid binary frame")
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self::new(true, WsOpcode::Text, Bytes::from(text.into()), None).expect("valid text frame")
    }

    pub fn ping(payload: Bytes) -> WsFormatResult<Self> {
        Self::new(true, WsOpcode::Ping, payload, None)
    }

    pub fn pong(payload: Bytes) -> WsFormatResult<Self> {
        Self::new(true, WsOpcode::Pong, payload, None)
    }

    pub fn close(code: u16, reason: &str) -> WsFormatResult<Self> {
        let mut buf = BytesMut::with_capacity(2 + reason.len());
        buf.extend_from_slice(&code.to_be_bytes());
        buf.extend_from_slice(reason.as_bytes());
        Self::new(true, WsOpcode::Close, buf.freeze(), None)
    }

    /// Return unmasked payload bytes.
    pub fn unmasked_payload(&self) -> Bytes {
        if let Some(key) = self.header.masking_key {
            let mut v = self.payload.to_vec();
            apply_mask(&mut v, key.0);
            Bytes::from(v)
        } else {
            self.payload.clone()
        }
    }

    pub fn encode_to_bytes(&self) -> WsFormatResult<Bytes> {
        let mut buf = BytesMut::with_capacity(self.header.encoded_len() + self.payload.len());
        self.encode(&mut ByteWriter::new(&mut buf))?;
        Ok(buf.freeze())
    }

    pub fn decode_wire<C: ByteCursor>(cursor: &mut C) -> WsFormatResult<Self> {
        let header = cursor.scope(Self::F.header, WsFrameHeader::decode_wire)?;
        let len = usize::try_from(header.payload_len())
            .map_err(|_| WsFormatError::InvalidLength("payload length exceeds usize"))?;
        let payload = cursor.bytes(Self::F.payload, len)?;
        if header.opcode == WsOpcode::Close {
            let check = if let Some(key) = header.masking_key {
                let mut v = payload.to_vec();
                apply_mask(&mut v, key.0);
                v
            } else {
                payload.to_vec()
            };
            if check.len() == 1 {
                return Err(WsFormatError::InvalidControlFrame(
                    "close payload cannot be 1 byte",
                ));
            }
            if check.len() >= 2 {
                let code = u16::from_be_bytes([check[0], check[1]]);
                if !is_valid_close_code(code) {
                    return Err(WsFormatError::InvalidControlFrame("invalid close code"));
                }
                if std::str::from_utf8(&check[2..]).is_err() {
                    return Err(WsFormatError::InvalidUtf8);
                }
            }
        }
        Ok(Self { header, payload })
    }
}

impl WireInspect for WsFrame {
    type Error = WsFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> WsFormatResult<Self> {
        Self::decode_wire(cursor)
    }
}

impl WireDecode for WsFrame {
    type Error = WsFormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> WsFormatResult<Self> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for WsFrame {
    type Error = WsFormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> WsFormatResult<()> {
        if self.payload.len() as u64 != self.header.payload_len() {
            return Err(WsFormatError::InvalidLength(
                "payload length does not match header",
            ));
        }
        self.header.encode(writer)?;
        writer.write_slice(&self.payload);
        Ok(())
    }
}
