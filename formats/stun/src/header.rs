//! RFC 8489 §5 STUN Message Header.

use std::{borrow::Cow, fmt, ops::Deref};

use bytes::Buf;
use utils::random::random_fill;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::StunMessageError,
    methods::{StunMethod, turn},
};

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
        value.c1c0()
    }
}

impl MessageClass {
    pub const fn c1c0(self) -> u8 {
        match self {
            MessageClass::Request => 0b00,
            MessageClass::Indication => 0b01,
            MessageClass::SuccessResponse => 0b10,
            MessageClass::ErrorResponse => 0b11,
        }
    }

    pub const fn c0(self) -> bool {
        (self.c1c0() & 0b1) == 0b1
    }

    pub const fn c1(self) -> bool {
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
        value.wire_code()
    }
}

impl MessageType {
    // Project the registry through the same interleaving used by the encoder.
    const fn wire_code(self) -> u16 {
        let m = self.method.as_u16();
        let m0_3 = m & 0b1111;
        let m4_6 = (m >> 4) & 0b111;
        let m7_11 = (m >> 7) & 0b11111;
        let c0 = self.message_class.c0() as u16;
        let c1 = self.message_class.c1() as u16;
        m0_3 | (c0 << 4) | (m4_6 << 5) | (c1 << 8) | (m7_11 << 9)
    }
}

const GOOG_PING: StunMethod = StunMethod::from_code::<0x080>();

const fn raw_type(method: StunMethod, class: MessageClass) -> u64 {
    MessageType::new(method, class).wire_code() as u64
}

// The field carries the complete type. A method registration alone does not
// imply that every class is valid for that method in a particular usage.
wire_codec::value_table! {
    EncodedMessageType, "stun.message_type", media_standards::IANA_STUN_PARAMETERS, None,
    [
        (Exact(0x0000), Reserved, "Reserved", "Reserved STUN method zero."),
        (Exact(raw_type(StunMethod::BINDING, MessageClass::Request)), Assigned, "Binding Request", "Discovers the mapped transport address."),
        (Exact(0x0002), Reserved, "Reserved", "Former SharedSecret method."),
        (Exact(raw_type(turn::ALLOCATE, MessageClass::Request)), Assigned, "Allocate Request", "Creates a TURN allocation."),
        (Exact(raw_type(turn::REFRESH, MessageClass::Request)), Assigned, "Refresh Request", "Updates the lifetime of a TURN allocation."),
        (Exact(0x0005), Unassigned, "Unassigned", "No STUN method is registered for this code."),
        (Exact(raw_type(turn::CREATE_PERMISSION, MessageClass::Request)), Assigned, "CreatePermission Request", "Installs or refreshes TURN permissions."),
        (Exact(raw_type(turn::CHANNEL_BIND, MessageClass::Request)), Assigned, "ChannelBind Request", "Associates a channel number with a peer address."),
        (Exact(raw_type(turn::CONNECT, MessageClass::Request)), Assigned, "Connect Request", "Requests an outgoing TCP connection to a peer."),
        (Exact(raw_type(turn::CONNECTION_BIND, MessageClass::Request)), Assigned, "ConnectionBind Request", "Associates a TCP data connection with a connection identifier."),
        (Range(0x000d, 0x000f), Unassigned, "Unassigned", "No STUN method is registered for these codes."),
        (Exact(0x0010), Reserved, "Reserved", "Reserved STUN method zero."),
        (Exact(raw_type(StunMethod::BINDING, MessageClass::Indication)), Assigned, "Binding Indication", "Refreshes a binding without requesting a response."),
        (Exact(0x0012), Reserved, "Reserved", "Former SharedSecret method."),
        (Exact(0x0015), Unassigned, "Unassigned", "No STUN method is registered for this code."),
        (Exact(raw_type(turn::SEND, MessageClass::Indication)), Assigned, "Send Indication", "Carries a datagram to a TURN peer."),
        (Exact(raw_type(turn::DATA, MessageClass::Indication)), Assigned, "Data Indication", "Carries a datagram from a TURN peer."),
        (Exact(raw_type(turn::CONNECTION_ATTEMPT, MessageClass::Indication)), Assigned, "ConnectionAttempt Indication", "Reports an incoming TCP connection from a peer."),
        (Range(0x001d, 0x00ff), Unassigned, "Unassigned", "No STUN method is registered for these codes."),
        (Exact(0x0100), Reserved, "Reserved", "Reserved STUN method zero."),
        (Exact(raw_type(StunMethod::BINDING, MessageClass::SuccessResponse)), Assigned, "Binding Success Response", "Confirms that the Binding request succeeded."),
        (Exact(0x0102), Reserved, "Reserved", "Former SharedSecret method."),
        (Exact(raw_type(turn::ALLOCATE, MessageClass::SuccessResponse)), Assigned, "Allocate Success Response", "Confirms that the Allocate request succeeded."),
        (Exact(raw_type(turn::REFRESH, MessageClass::SuccessResponse)), Assigned, "Refresh Success Response", "Confirms that the Refresh request succeeded."),
        (Exact(0x0105), Unassigned, "Unassigned", "No STUN method is registered for this code."),
        (Exact(raw_type(turn::CREATE_PERMISSION, MessageClass::SuccessResponse)), Assigned, "CreatePermission Success Response", "Confirms that the CreatePermission request succeeded."),
        (Exact(raw_type(turn::CHANNEL_BIND, MessageClass::SuccessResponse)), Assigned, "ChannelBind Success Response", "Confirms that the ChannelBind request succeeded."),
        (Exact(raw_type(turn::CONNECT, MessageClass::SuccessResponse)), Assigned, "Connect Success Response", "Confirms that the Connect request succeeded."),
        (Exact(raw_type(turn::CONNECTION_BIND, MessageClass::SuccessResponse)), Assigned, "ConnectionBind Success Response", "Confirms that the ConnectionBind request succeeded."),
        (Range(0x010d, 0x010f), Unassigned, "Unassigned", "No STUN method is registered for these codes."),
        (Exact(0x0110), Reserved, "Reserved", "Reserved STUN method zero."),
        (Exact(raw_type(StunMethod::BINDING, MessageClass::ErrorResponse)), Assigned, "Binding Error Response", "Reports why the Binding request failed."),
        (Exact(0x0112), Reserved, "Reserved", "Former SharedSecret method."),
        (Exact(raw_type(turn::ALLOCATE, MessageClass::ErrorResponse)), Assigned, "Allocate Error Response", "Reports why the Allocate request failed."),
        (Exact(raw_type(turn::REFRESH, MessageClass::ErrorResponse)), Assigned, "Refresh Error Response", "Reports why the Refresh request failed."),
        (Exact(0x0115), Unassigned, "Unassigned", "No STUN method is registered for this code."),
        (Exact(raw_type(turn::CREATE_PERMISSION, MessageClass::ErrorResponse)), Assigned, "CreatePermission Error Response", "Reports why the CreatePermission request failed."),
        (Exact(raw_type(turn::CHANNEL_BIND, MessageClass::ErrorResponse)), Assigned, "ChannelBind Error Response", "Reports why the ChannelBind request failed."),
        (Exact(raw_type(turn::CONNECT, MessageClass::ErrorResponse)), Assigned, "Connect Error Response", "Reports why the Connect request failed."),
        (Exact(raw_type(turn::CONNECTION_BIND, MessageClass::ErrorResponse)), Assigned, "ConnectionBind Error Response", "Reports why the ConnectionBind request failed."),
        (Range(0x011d, 0x01ff), Unassigned, "Unassigned", "No STUN method is registered for these codes."),
        (Exact(raw_type(GOOG_PING, MessageClass::Request)), Assigned, "GOOG-PING Request", "Registered GOOG-PING method with the indicated STUN class."),
        (Range(0x0201, 0x020f), Unassigned, "Unassigned", "No STUN method is registered for these codes."),
        (Exact(raw_type(GOOG_PING, MessageClass::Indication)), Assigned, "GOOG-PING Indication", "Registered GOOG-PING method with the indicated STUN class."),
        (Range(0x0211, 0x02ff), Unassigned, "Unassigned", "No STUN method is registered for these codes."),
        (Exact(raw_type(GOOG_PING, MessageClass::SuccessResponse)), Assigned, "GOOG-PING Success Response", "Registered GOOG-PING method with the indicated STUN class."),
        (Range(0x0301, 0x030f), Unassigned, "Unassigned", "No STUN method is registered for these codes."),
        (Exact(raw_type(GOOG_PING, MessageClass::ErrorResponse)), Assigned, "GOOG-PING Error Response", "Registered GOOG-PING method with the indicated STUN class."),
        (Range(0x0311, 0x03ff), Unassigned, "Unassigned", "No STUN method is registered for these codes."),
        (Range(0x0400, 0x3fff), Reserved, "Reserved", "Methods 0x100 through 0xfff are reserved to avoid multiplexing collisions."),
    ]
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
    #[wire(values = EncodedMessageType, hex, constraint = "5", note = "The raw type interleaves the method code and class bits.",
        reference(spec = media_standards::IANA_STUN_PARAMETERS, role = informative))]
    pub stun_message_type: MessageType,
    /// Size of the message body in bytes (excluding the 20-byte header), always multiple of 4.
    #[wire(domain = Numeric, unit = "bytes", constraint = "5", note = "Must be a multiple of four.")]
    pub message_length: u16,
    /// Fixed cookie distinguishing this message format from classic STUN.
    #[wire(domain = Fixed, hex, constraint = "5", note = "Must be 0x2112A442.")]
    pub magic_cookie: u32,
    /// 96-bit transaction identifier used to associate responses with requests.
    #[wire(domain = Identifier)]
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
