//! RFC 8489 STUN Message with extensible `RawAttribute` storage, Tokio codec,
//! and RFC-compliant `MESSAGE-INTEGRITY` / `FINGERPRINT` verification.

use std::{
    fmt,
    io::{self, Cursor, Read},
};

use tokio_util::{
    bytes::{Buf, BufMut, BytesMut},
    codec::{Decoder, Encoder},
};
use utils::traits::{
    dynamic_sized_packet::DynamicSizedPacket,
    fixed_packet::FixedPacket,
    protocol_message::ProtocolMessage,
    reader::{ReadFrom, ReadRemainingFrom, TryReadFrom, TryReadRemainingFrom},
    writer::WriteTo,
};

use crate::{
    attributes::{
        RawAttribute, StunAttributeExt, padded_len,
        rfc8489::{FINGERPRINT_XOR_MASK, Fingerprint, MessageIntegrity, MessageIntegritySha256},
    },
    builder::MessageBuilder,
    errors::{StunMessageError, StunMessageResult},
    header::{MessageClass, MessageHeader, TransactionId},
    methods::StunMethod,
};

#[derive(Clone, PartialEq, Eq)]
pub struct Message {
    header: MessageHeader,
    attributes: Vec<RawAttribute>,
}

impl ProtocolMessage for Message {
    type Codec = MessageFramed;
    type Error = StunMessageError;
    type In = Message;
    type Out = Message;
    fn codec() -> Self::Codec {
        MessageFramed
    }
}

impl fmt::Display for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.header)?;
        for attr in &self.attributes {
            write!(f, " {}", attr)?;
        }
        Ok(())
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StunMessage")
            .field("header", &self.header)
            .field("attributes", &self.attributes)
            .finish()
    }
}

impl DynamicSizedPacket for Message {
    fn get_packet_bytes_count(&self) -> usize {
        MessageHeader::bytes_count()
            + self
                .attributes
                .iter()
                .map(|a| a.get_packet_bytes_count())
                .sum::<usize>()
    }
}

impl Message {
    pub fn builder() -> MessageBuilder {
        MessageBuilder::new()
    }

    pub fn new(mut header: MessageHeader, attributes: Vec<RawAttribute>) -> Self {
        let body_len: usize = attributes.iter().map(|a| a.get_packet_bytes_count()).sum();
        header.message_length = body_len as u16;
        Self { header, attributes }
    }

    pub fn header(&self) -> &MessageHeader {
        &self.header
    }

    pub fn transaction_id(&self) -> &TransactionId {
        &self.header.transaction_id
    }

    pub fn message_class(&self) -> MessageClass {
        self.header.stun_message_type.message_class
    }

    pub fn message_method(&self) -> StunMethod {
        self.header.stun_message_type.method
    }

    pub fn attributes(&self) -> &[RawAttribute] {
        &self.attributes
    }

    pub fn get_raw_attr(&self, attr_type: u16) -> Option<&RawAttribute> {
        self.attributes.iter().find(|a| a.attr_type == attr_type)
    }

    /// Decode the first matching typed attribute implementing [`StunAttributeExt`].
    pub fn get_attr<A: StunAttributeExt>(&self) -> Option<StunMessageResult<A>> {
        self.attributes
            .iter()
            .find(|a| a.attr_type == A::ATTR_TYPE)
            .map(|raw| A::from_raw_attr(raw, self.transaction_id()))
    }

    /// Decode all matching typed attributes implementing [`StunAttributeExt`].
    pub fn get_all_attrs<A: StunAttributeExt>(&self) -> Vec<StunMessageResult<A>> {
        self.attributes
            .iter()
            .filter(|a| a.attr_type == A::ATTR_TYPE)
            .map(|raw| A::from_raw_attr(raw, self.transaction_id()))
            .collect()
    }

    pub fn has_attr<A: StunAttributeExt>(&self) -> bool {
        self.attributes.iter().any(|a| a.attr_type == A::ATTR_TYPE)
    }

    pub fn has_authentication(&self) -> bool {
        self.has_attr::<MessageIntegrity>() || self.has_attr::<MessageIntegritySha256>()
    }

    pub fn encode(&self) -> StunMessageResult<Vec<u8>> {
        let mut buf = Vec::with_capacity(self.get_packet_bytes_count());
        self.write_to(&mut buf)?;
        Ok(buf)
    }

    pub fn decode(raw: &[u8]) -> StunMessageResult<Self> {
        let mut cursor = Cursor::new(raw);
        Self::read_from(&mut cursor)
    }

    /// Verify RFC 8489 §14.7 `FINGERPRINT` on raw STUN bytes.
    pub fn verify_fingerprint(raw: &[u8]) -> bool {
        if raw.len() < MessageHeader::bytes_count() + 8 {
            return false;
        }
        let msg_len = u16::from_be_bytes([raw[2], raw[3]]) as usize;
        let total_len = MessageHeader::bytes_count() + msg_len;
        if raw.len() < total_len || total_len < MessageHeader::bytes_count() + 8 {
            return false;
        }
        let fp_offset = total_len - 8;
        if u16::from_be_bytes([raw[fp_offset], raw[fp_offset + 1]]) != Fingerprint::ATTR_TYPE {
            return false;
        }
        let expected = u32::from_be_bytes([
            raw[fp_offset + 4],
            raw[fp_offset + 5],
            raw[fp_offset + 6],
            raw[fp_offset + 7],
        ]);
        let computed = utils::crypto::crc::crc32(&raw[..fp_offset]) ^ FINGERPRINT_XOR_MASK;
        computed == expected
    }

    /// Verify RFC 8489 §14.5 `MESSAGE-INTEGRITY` (HMAC-SHA1) on raw STUN bytes.
    pub fn verify_integrity(raw: &[u8], key: &[u8]) -> bool {
        if raw.len() < MessageHeader::bytes_count() + 24 {
            return false;
        }
        let msg_len = u16::from_be_bytes([raw[2], raw[3]]) as usize;
        let total_len = MessageHeader::bytes_count() + msg_len;
        if raw.len() < total_len {
            return false;
        }

        let mut offset = MessageHeader::bytes_count();
        let mut mi_offset = None;
        while offset + 4 <= total_len {
            let attr_type = u16::from_be_bytes([raw[offset], raw[offset + 1]]);
            let attr_len = u16::from_be_bytes([raw[offset + 2], raw[offset + 3]]) as usize;
            let padded = 4 + padded_len(attr_len);
            if attr_type == MessageIntegrity::ATTR_TYPE {
                if attr_len != 20 || offset + 24 > total_len {
                    return false;
                }
                mi_offset = Some(offset);
                break;
            }
            offset += padded;
        }

        let Some(mi_pos) = mi_offset else {
            return false;
        };

        let adjusted_len = (mi_pos + 24 - MessageHeader::bytes_count()) as u16;
        let mut signed = raw[..mi_pos].to_vec();
        signed[2..4].copy_from_slice(&adjusted_len.to_be_bytes());
        let computed = utils::crypto::hmac::sha1_hmac(key, &signed);
        computed.as_slice() == &raw[mi_pos + 4..mi_pos + 24]
    }

    /// Verify `MESSAGE-INTEGRITY` on an already-decoded `Message` by serializing it.
    pub fn check_integrity(&self, key: &[u8]) -> bool {
        self.encode()
            .map(|raw| Self::verify_integrity(&raw, key))
            .unwrap_or(false)
    }

    /// Verify `FINGERPRINT` on an already-decoded `Message` by serializing it.
    pub fn check_fingerprint(&self) -> bool {
        self.encode()
            .map(|raw| Self::verify_fingerprint(&raw))
            .unwrap_or(false)
    }
}

impl<R: Read> ReadRemainingFrom<u8, R> for Message {
    type Error = StunMessageError;
    fn read_remaining_from(first_byte: u8, reader: &mut R) -> Result<Self, Self::Error> {
        let header = MessageHeader::read_remaining_from(first_byte, reader)?;
        let mut body = vec![0u8; header.message_length as usize];
        reader.read_exact(&mut body)?;

        let mut cursor = Cursor::new(&body);
        let mut attributes = Vec::new();
        while cursor.has_remaining() {
            attributes.push(RawAttribute::read_from(&mut cursor)?);
        }
        Ok(Self { header, attributes })
    }
}

impl<R: Read> ReadFrom<R> for Message {
    type Error = StunMessageError;
    fn read_from(reader: &mut R) -> Result<Self, Self::Error> {
        let mut first = [0u8; 1];
        reader.read_exact(&mut first)?;
        Self::read_remaining_from(first[0], reader)
    }
}

impl<R: AsRef<[u8]>> TryReadRemainingFrom<u8, R> for Message {
    type Error = StunMessageError;
    fn try_read_remaining_from(
        first_byte: u8,
        reader: &mut Cursor<R>,
    ) -> Result<Option<Self>, Self::Error> {
        let Some(header) = MessageHeader::try_read_remaining_from(first_byte, reader)? else {
            return Ok(None);
        };
        if reader.remaining() < header.message_length as usize {
            return Ok(None);
        }
        let mut body = vec![0u8; header.message_length as usize];
        reader.read_exact(&mut body)?;

        let mut cursor = Cursor::new(&body);
        let mut attributes = Vec::new();
        while cursor.has_remaining() {
            attributes.push(RawAttribute::read_from(&mut cursor)?);
        }
        Ok(Some(Self { header, attributes }))
    }
}

impl<R: AsRef<[u8]>> TryReadFrom<R> for Message {
    type Error = StunMessageError;
    fn try_read_from(reader: &mut Cursor<R>) -> Result<Option<Self>, Self::Error> {
        if !reader.has_remaining() {
            return Ok(None);
        }
        let mut first = [0u8; 1];
        reader.read_exact(&mut first)?;
        Self::try_read_remaining_from(first[0], reader)
    }
}

impl<W: io::Write> WriteTo<W> for Message {
    type Error = StunMessageError;
    fn write_to(&self, writer: &mut W) -> Result<(), Self::Error> {
        let mut body = Vec::new();
        for attr in &self.attributes {
            attr.write_to(&mut body)?;
        }
        let mut hdr = self.header;
        hdr.message_length = u16::try_from(body.len()).map_err(|_| {
            StunMessageError::InvalidMessage(format!("stun body too large: {}", body.len()))
        })?;
        hdr.write_to(writer)?;
        writer.write_all(&body)?;
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct MessageFramed;

impl Encoder<Message> for MessageFramed {
    type Error = StunMessageError;
    fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), Self::Error> {
        item.write_to(&mut dst.writer())
    }
}

impl Decoder for MessageFramed {
    type Error = StunMessageError;
    type Item = Message;
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if src.len() < MessageHeader::bytes_count() {
            return Ok(None);
        }
        let mut cursor = Cursor::new(&src[..]);
        let Some(msg) = Message::try_read_from(&mut cursor)? else {
            return Ok(None);
        };
        let consumed = cursor.position() as usize;
        src.advance(consumed);
        Ok(Some(msg))
    }
}
