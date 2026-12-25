//! RFC 8489 §5 STUN Message Header.

use std::{borrow::Cow, fmt, ops::Deref};

use tokio_util::bytes::Buf;
use utils::random::random_fill;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{errors::StunMessageError, methods::StunMethod};

pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
pub const STUN_HEADER_LEN: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MessageClass {
    #[default]
    Request,
    Indication,
    SuccessResponse,
    ErrorResponse,
}

impl fmt::Display for MessageClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request => f.write_str("request"),
            Self::Indication => f.write_str("indication"),
            Self::SuccessResponse => f.write_str("success_response"),
            Self::ErrorResponse => f.write_str("error_response"),
        }
    }
}

impl From<u8> for MessageClass {
    fn from(value: u8) -> Self {
        match value & 0b11 {
            0b00 => Self::Request,
            0b01 => Self::Indication,
            0b10 => Self::SuccessResponse,
            0b11 => Self::ErrorResponse,
            _ => unreachable!(),
        }
    }
}

impl From<MessageClass> for u8 {
    fn from(value: MessageClass) -> Self {
        match value {
            MessageClass::Request => 0b00,
            MessageClass::Indication => 0b01,
            MessageClass::SuccessResponse => 0b10,
            MessageClass::ErrorResponse => 0b11,
        }
    }
}

impl MessageClass {
    pub fn c1c0(self) -> u8 {
        u8::from(self)
    }

    pub fn c0(self) -> bool {
        (self.c1c0() & 0b1) == 0b1
    }

    pub fn c1(self) -> bool {
        ((self.c1c0() >> 1) & 0b1) == 0b1
    }

    pub fn new(c1: bool, c0: bool) -> Self {
        Self::from(((c1 as u8) << 1) | (c0 as u8))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MessageType {
    pub method: StunMethod,
    pub message_class: MessageClass,
}

impl MessageType {
    pub const fn new(method: StunMethod, message_class: MessageClass) -> Self {
        Self {
            method,
            message_class,
        }
    }
}

impl From<u16> for MessageType {
    fn from(value: u16) -> Self {
        let c0 = ((value >> 4) & 0b1) == 0b1;
        let c1 = ((value >> 8) & 0b1) == 0b1;
        let m0_3 = value & 0b1111;
        let m4_6 = (value >> 5) & 0b111;
        let m7_11 = (value >> 9) & 0b11111;
        Self {
            method: StunMethod::from_wire(m0_3 | (m4_6 << 4) | (m7_11 << 7)),
            message_class: MessageClass::new(c1, c0),
        }
    }
}

impl From<MessageType> for u16 {
    fn from(value: MessageType) -> Self {
        let m = value.method.as_u16();
        let m0_3 = m & 0b1111;
        let m4_6 = (m >> 4) & 0b111;
        let m7_11 = (m >> 7) & 0b11111;
        let c0 = value.message_class.c0() as u16;
        let c1 = value.message_class.c1() as u16;
        m0_3 | (c0 << 4) | (m4_6 << 5) | (c1 << 8) | (m7_11 << 9)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TransactionId(pub [u8; 12]);

impl TransactionId {
    pub fn new(bytes: [u8; 12]) -> Self {
        Self(bytes)
    }

    pub fn new_random() -> Self {
        let mut bytes = [0u8; 12];
        random_fill(&mut bytes);
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 12] {
        &self.0
    }
}

impl Deref for TransactionId {
    type Target = [u8; 12];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<[u8; 12]> for TransactionId {
    fn from(value: [u8; 12]) -> Self {
        Self(value)
    }
}

impl fmt::Debug for TransactionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TransactionId(")?;
        for b in &self.0 {
            write!(f, "{:02x}", b)?;
        }
        write!(f, ")")
    }
}

impl fmt::Display for TransactionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in &self.0 {
            write!(f, "{:02x}", b)?;
        }
        Ok(())
    }
}

impl InspectLabel for MessageType {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!(
            "{} {}",
            self.method, self.message_class
        )))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "stun_header", spec = media_standards::RFC8489, syntax = "5")]
pub struct MessageHeader {
    /// Interleaved method and class bits, with the two most significant bits clear.
    #[wire(hex, constraint = "5", note = "The method code is not the raw message type.",
        reference(spec = media_standards::IANA_STUN_PARAMETERS, role = informative))]
    pub stun_message_type: MessageType,
    /// Size of the message body in bytes (excluding the 20-byte header), always multiple of 4.
    #[wire(unit = "bytes", constraint = "5", note = "Must be a multiple of four.")]
    pub message_length: u16,
    /// Fixed cookie distinguishing this message format from classic STUN.
    #[wire(hex, constraint = "5", note = "Must be 0x2112A442.")]
    pub magic_cookie: u32,
    /// 96-bit transaction identifier used to associate responses with requests.
    pub transaction_id: TransactionId,
}

impl Default for MessageHeader {
    fn default() -> Self {
        Self {
            stun_message_type: MessageType::default(),
            message_length: 0,
            magic_cookie: STUN_MAGIC_COOKIE,
            transaction_id: TransactionId::default(),
        }
    }
}

impl MessageHeader {
    pub const LEN: usize = STUN_HEADER_LEN;

    pub fn new(
        stun_message_type: MessageType,
        message_length: u16,
        transaction_id: TransactionId,
    ) -> Self {
        Self {
            stun_message_type,
            message_length,
            magic_cookie: STUN_MAGIC_COOKIE,
            transaction_id,
        }
    }

    /// Inspect `src` without consuming bytes and return the full STUN frame length
    /// (`20 + message_length`) once at least 20 header bytes are buffered.
    pub fn peek_total_len(src: &[u8]) -> Result<Option<usize>, StunMessageError> {
        if src.len() < Self::LEN {
            return Ok(None);
        }
        let message_type = u16::from_be_bytes([src[0], src[1]]);
        if (message_type >> 14) != 0 {
            return Err(StunMessageError::SyntaxError(format!(
                "first two bits must be 0: 0x{:04x}",
                message_type
            )));
        }
        let message_length = u16::from_be_bytes([src[2], src[3]]);
        if (message_length & 0b11) != 0 {
            return Err(StunMessageError::SyntaxError(format!(
                "message length is not multiple of 4: {}",
                message_length
            )));
        }
        let magic_cookie = u32::from_be_bytes([src[4], src[5], src[6], src[7]]);
        if magic_cookie != STUN_MAGIC_COOKIE {
            return Err(StunMessageError::SyntaxError(format!(
                "wrong magic cookie: 0x{:08x}",
                magic_cookie
            )));
        }
        Ok(Some(Self::LEN + message_length as usize))
    }
}

impl fmt::Display for MessageHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "STUN({}, {}, len={}, tx={})",
            self.stun_message_type.method,
            self.stun_message_type.message_class,
            self.message_length,
            self.transaction_id
        )
    }
}

impl WireInspect for MessageHeader {
    type Error = StunMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let stun_message_type = c.try_map_u16_be(f.stun_message_type, |message_type| {
            if (message_type >> 14) != 0 {
                return Err(StunMessageError::SyntaxError(format!(
                    "first two bits must be 0: 0x{:04x}",
                    message_type
                )));
            }
            Ok(MessageType::from(message_type))
        })?;
        let message_length = c.try_map_u16_be(f.message_length, |len| {
            if (len & 0b11) != 0 {
                return Err(StunMessageError::SyntaxError(format!(
                    "message length is not multiple of 4: {}",
                    len
                )));
            }
            Ok(len)
        })?;
        let magic_cookie = c.try_map_u32_be(f.magic_cookie, |cookie| {
            if cookie != STUN_MAGIC_COOKIE {
                return Err(StunMessageError::SyntaxError(format!(
                    "wrong magic cookie: 0x{:08x}",
                    cookie
                )));
            }
            Ok(cookie)
        })?;
        let tx = c.array::<12>(f.transaction_id)?;
        Ok(Self {
            stun_message_type,
            message_length,
            magic_cookie,
            transaction_id: TransactionId(tx),
        })
    }
}

impl WireDecode for MessageHeader {
    type Error = StunMessageError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MessageHeader {
    type Error = StunMessageError;

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u16_be(u16::from(self.stun_message_type));
        writer.write_u16_be(self.message_length);
        writer.write_u32_be(self.magic_cookie);
        writer.write_slice(&self.transaction_id.0);
        Ok(())
    }
}
