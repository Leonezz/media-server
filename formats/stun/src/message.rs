//! RFC 8489 STUN Message with extensible `RawAttribute` storage, Tokio codec,
//! and RFC-compliant `MESSAGE-INTEGRITY` / `FINGERPRINT` verification.

use std::fmt;

use bytes::Buf;
#[cfg(any(test, feature = "framed"))]
use bytes::BytesMut;
#[cfg(feature = "framed")]
use tokio_util::codec::{Decoder, Encoder};
#[cfg(any(test, feature = "framed"))]
use wire_codec::FramedWireCodec;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireFrame,
    WireInspect, WireSchema,
};

use crate::{
    attributes::{
        RawAttribute, StunAttributeExt, padded_len,
        rfc8489::{FINGERPRINT_XOR_MASK, Fingerprint, MessageIntegrity, MessageIntegritySha256},
    },
    errors::{StunMessageError, StunMessageResult},
    header::{MessageClass, MessageHeader, TransactionId},
    methods::StunMethod,
};

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stun_message", spec = media_standards::RFC8489, syntax = "5")]
pub struct Message {
    /// Fixed 20-byte STUN header carrying message type, body length, magic cookie, and transaction ID.
    #[wire(domain = Structure)]
    header: MessageHeader,
    /// Sequence of 4-byte-aligned STUN attribute TLVs indexed by appearance within the header-declared body length.
    #[wire(domain = Structure)]
    attributes: Vec<RawAttribute>,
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

impl Message {
    pub(crate) fn empty(header: MessageHeader) -> Self {
        Self {
            header,
            attributes: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, attr: RawAttribute) -> StunMessageResult<()> {
        self.header.message_length =
            RawAttribute::extend_body_len(self.header.message_length, attr.value.len())?;
        self.attributes.push(attr);
        Ok(())
    }

    #[inline]
    pub fn wire_len(&self) -> usize {
        MessageHeader::LEN + usize::from(self.header.message_length)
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
        Ok(self.encode_to_bytes()?.into())
    }

    pub fn decode(raw: &[u8]) -> StunMessageResult<Self> {
        Self::decode_exact(raw)
    }

    /// Verify RFC 8489 §14.7 `FINGERPRINT` on raw STUN bytes.
    pub fn verify_fingerprint(raw: &[u8]) -> bool {
        if raw.len() < MessageHeader::LEN + 8 {
            return false;
        }
        let msg_len = u16::from_be_bytes([raw[2], raw[3]]) as usize;
        let total_len = MessageHeader::LEN + msg_len;
        if raw.len() < total_len || total_len < MessageHeader::LEN + 8 {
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
        let computed = wire_codec::crc::crc32_ieee(&raw[..fp_offset]) ^ FINGERPRINT_XOR_MASK;
        computed == expected
    }

    /// Verify RFC 8489 §14.5 `MESSAGE-INTEGRITY` (HMAC-SHA1) on raw STUN bytes.
    pub fn verify_integrity(raw: &[u8], key: &[u8]) -> bool {
        if raw.len() < MessageHeader::LEN + 24 {
            return false;
        }
        let msg_len = u16::from_be_bytes([raw[2], raw[3]]) as usize;
        let total_len = MessageHeader::LEN + msg_len;
        if raw.len() < total_len {
            return false;
        }

        let mut offset = MessageHeader::LEN;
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

        let Ok(adjusted_len) = u16::try_from(mi_pos + 24 - MessageHeader::LEN) else {
            return false;
        };
        let mut signed = raw[..mi_pos].to_vec();
        signed[2..4].copy_from_slice(&adjusted_len.to_be_bytes());
        let computed = utils::crypto::hmac::sha1_hmac(key, &signed);
        computed.as_slice() == &raw[mi_pos + 4..mi_pos + 24]
    }

    /// Verify `MESSAGE-INTEGRITY` on an already-decoded `Message` by serializing it.
    pub fn check_integrity(&self, key: &[u8]) -> bool {
        self.encode_to_bytes()
            .map(|raw| Self::verify_integrity(&raw, key))
            .unwrap_or(false)
    }

    /// Verify `FINGERPRINT` on an already-decoded `Message` by serializing it.
    pub fn check_fingerprint(&self) -> bool {
        self.encode_to_bytes()
            .map(|raw| Self::verify_fingerprint(&raw))
            .unwrap_or(false)
    }
}

impl WireInspect for Message {
    type Error = StunMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let header = c.scope(f.header, MessageHeader::decode_wire)?;
        let attributes = c.sub_bytes(f.attributes, header.message_length as usize, |bc| {
            let mut attrs = Vec::new();
            let mut idx = 0u32;
            while bc.has_remaining() {
                attrs.push(bc.scope_indexed(f.attributes, idx, RawAttribute::decode_wire)?);
                idx += 1;
            }
            Ok::<_, StunMessageError>(attrs)
        })?;
        Ok(Self { header, attributes })
    }
}

impl WireDecode for Message {
    type Error = StunMessageError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Message {
    type Error = StunMessageError;

    fn encoded_size_hint(&self) -> usize {
        self.wire_len()
    }

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        // Both decoding and construction maintain this invariant. Validate the full
        // layout before touching a caller-owned destination.
        let len = self.attributes.iter().try_fold(0, |len, attr| {
            RawAttribute::extend_body_len(len, attr.value.len())
        })?;
        if len != self.header.message_length {
            return Err(StunMessageError::InvalidMessage(
                "inconsistent body length".into(),
            ));
        }
        self.header.encode(writer)?;
        for attr in &self.attributes {
            attr.encode(writer)?;
        }
        Ok(())
    }
}

impl WireFrame for Message {
    fn peek_frame_len(src: &[u8]) -> Result<Option<usize>, Self::Error> {
        MessageHeader::peek_total_len(src)
    }
}

#[cfg(feature = "framed")]
/// Stream framing codec for STUN over TCP/TLS, delegating directly to [`FramedWireCodec<Message>`].
#[derive(Debug, Default, Clone, Copy)]
pub struct MessageFramed;

#[cfg(feature = "framed")]
impl Encoder<Message> for MessageFramed {
    type Error = StunMessageError;

    fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), Self::Error> {
        FramedWireCodec::<Message>::new().encode(item, dst)
    }
}

#[cfg(feature = "framed")]
impl Decoder for MessageFramed {
    type Error = StunMessageError;
    type Item = Message;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        FramedWireCodec::<Message>::new().decode(src)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_constraints_have_sources_even_when_validation_fails() {
        let mut bytes = [0u8; 20];
        bytes[1] = 1;
        bytes[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
        let valid = MessageHeader::inspect_slice(&bytes);
        assert_eq!(
            valid.parsed.unwrap(),
            MessageHeader::decode_exact(&bytes[..]).unwrap()
        );
        let kind = valid.tree.find_by_path("stun_message_type").unwrap();
        assert_eq!(kind.value, wire_codec::SyntaxValue::UInt(1));
        assert_eq!(kind.value_info().unwrap().label, "Binding Request");
        assert!(
            kind.semantics()
                .refs()
                .any(|r| r.citation() == "RFC 8489 §5")
        );
        assert!(
            kind.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::IANA_STUN_PARAMETERS
                    && r.role == wire_codec::RefRole::ValueTable)
        );
        bytes[7] ^= 1;
        let invalid = MessageHeader::inspect_slice(&bytes);
        assert!(invalid.parsed.is_err());
        assert!(MessageHeader::decode_exact(&bytes[..]).is_err());
        let cookie = invalid.tree.find_by_path("magic_cookie").unwrap();
        assert_eq!(cookie.span.byte_range(), 4..8);
        assert_eq!(cookie.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(
            cookie.semantics().refs().next().unwrap().role,
            wire_codec::RefRole::Constraint
        );
    }

    #[test]
    fn type_tables_use_complete_interleaved_types_and_raw_attribute_codes() {
        use wire_codec::ValueStatus;

        for (raw, label) in [
            (0x0016u16, "Send Indication"),
            (0x0101, "Binding Success Response"),
            (0x011b, "ConnectionBind Error Response"),
            (0x0200, "GOOG-PING Request"),
        ] {
            let mut bytes = [0; 20];
            bytes[..2].copy_from_slice(&raw.to_be_bytes());
            bytes[4..8].copy_from_slice(&[0x21, 0x12, 0xa4, 0x42]);
            let report = MessageHeader::inspect_slice(&bytes);
            assert_eq!(u16::from(report.parsed.unwrap().stun_message_type), raw);
            let node = report.tree.find_by_path("stun_message_type").unwrap();
            assert_eq!(node.span.byte_range(), 0..2);
            assert_eq!(node.value_info().unwrap().label, label);
        }
        let short = MessageHeader::inspect_slice(&[1]);
        assert!(short.parsed.is_err());
        assert!(
            short
                .tree
                .find_by_path("stun_message_type")
                .unwrap()
                .value_info()
                .is_none()
        );

        for (code, label, status) in [
            (0x0016u16, "XOR-RELAYED-ADDRESS", ValueStatus::Assigned),
            (0x0024, "PRIORITY", ValueStatus::Assigned),
            (0x002a, "CONNECTION-ID", ValueStatus::Assigned),
            (0x8024, "Reserved", ValueStatus::Reserved),
            (
                0xc071,
                "META-DTLS-IN-STUN-ACKNOWLEDGEMENT",
                ValueStatus::Assigned,
            ),
            (0xc072, "Unassigned", ValueStatus::Unassigned),
        ] {
            let [high, low] = code.to_be_bytes();
            let report = RawAttribute::inspect_slice(&[high, low, 0, 0]);
            assert_eq!(report.parsed.unwrap().attr_type, code);
            let info = report
                .tree
                .find_by_path("attr_type")
                .unwrap()
                .value_info()
                .unwrap();
            assert_eq!((info.label, info.status), (label, status));
        }
    }

    #[test]
    fn signed_attributes_survive_stream_framing_with_nonzero_padding() {
        use crate::attributes::rfc8489::Username;
        let mut msg = Message::request(StunMethod::BINDING, TransactionId::new([0; 12]))
            .attr(&Username("abc".into()))
            .unwrap()
            .finish(crate::builder::Signing::fingerprint().with_integrity_key(b"key"))
            .unwrap();
        msg.attributes[0].wire_padding[0] = 0x20;
        let mut raw = msg.encode().unwrap();
        let mi = raw.len() - 32;
        let mut prefix = raw[..mi].to_vec();
        prefix[2..4].copy_from_slice(&((mi + 24 - MessageHeader::LEN) as u16).to_be_bytes());
        raw[mi + 4..mi + 24].copy_from_slice(&utils::crypto::hmac::sha1_hmac(b"key", &prefix));
        let crc = wire_codec::crc::crc32_ieee(&raw[..mi + 24]) ^ FINGERPRINT_XOR_MASK;
        raw[mi + 28..].copy_from_slice(&crc.to_be_bytes());
        let decoded = FramedWireCodec::<Message>::new()
            .decode_frame(&mut BytesMut::from(&raw[..]))
            .unwrap()
            .unwrap();
        assert_eq!(decoded.encode().unwrap(), raw);
        assert!(decoded.check_integrity(b"key") && decoded.check_fingerprint());
    }

    #[test]
    fn inconsistent_length_is_rejected_before_writing() {
        let mut msg = Message::request(StunMethod::BINDING, TransactionId::new([0; 12]))
            .finish(crate::builder::Signing::default())
            .unwrap();
        msg.attributes.push(RawAttribute {
            attr_type: 1,
            value: vec![0; 65532],
            wire_padding: [0; 3],
        });
        let mut buf = BytesMut::from(&b"prefix"[..]);
        assert!(matches!(
            WireEncode::encode(&msg, &mut ByteWriter::new(&mut buf)),
            Err(StunMessageError::MessageTooLong)
        ));
        assert_eq!(buf.as_ref(), b"prefix");
        msg.attributes[0].value.clear();
        assert!(matches!(
            WireEncode::encode(&msg, &mut ByteWriter::new(&mut buf)),
            Err(StunMessageError::InvalidMessage(_))
        ));
        assert_eq!(buf.as_ref(), b"prefix");
    }
}
