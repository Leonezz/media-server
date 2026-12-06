//! Ergonomic RFC 8489 STUN MessageBuilder with accurate `MESSAGE-INTEGRITY` and `FINGERPRINT` signing.

use utils::traits::{fixed_packet::FixedPacket, writer::WriteTo};

use crate::{
    attributes::{
        RawAttribute, StunAttributeExt,
        rfc8489::{FINGERPRINT_XOR_MASK, Fingerprint, MessageIntegrity, MessageIntegritySha256},
    },
    errors::StunMessageResult,
    header::{MessageClass, MessageHeader, MessageType, TransactionId},
    message::Message,
    methods::StunMethod,
};

#[derive(Debug, Default)]
pub struct MessageBuilder {
    method: StunMethod,
    message_class: MessageClass,
    transaction_id: Option<TransactionId>,
    attributes: Vec<RawAttribute>,
    integrity_key: Option<Vec<u8>>,
    integrity_sha256_key: Option<Vec<u8>>,
    fingerprint: bool,
}

impl MessageBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn method(mut self, method: StunMethod) -> Self {
        self.method = method;
        self
    }

    pub fn binding(mut self) -> Self {
        self.method = StunMethod::BINDING;
        self
    }

    pub fn request(mut self) -> Self {
        self.message_class = MessageClass::Request;
        self
    }

    pub fn indication(mut self) -> Self {
        self.message_class = MessageClass::Indication;
        self
    }

    pub fn success(mut self) -> Self {
        self.message_class = MessageClass::SuccessResponse;
        self
    }

    pub fn error(mut self) -> Self {
        self.message_class = MessageClass::ErrorResponse;
        self
    }

    pub fn transaction_id(mut self, tx_id: TransactionId) -> Self {
        self.transaction_id = Some(tx_id);
        self
    }

    pub fn raw_attr(mut self, attr: RawAttribute) -> Self {
        self.attributes.push(attr);
        self
    }

    pub fn attr<A: StunAttributeExt>(mut self, attr: &A) -> StunMessageResult<Self> {
        let tx_id = *self
            .transaction_id
            .get_or_insert_with(TransactionId::new_random);
        self.attributes.push(attr.to_raw_attr(&tx_id)?);
        Ok(self)
    }

    /// Sign the message with RFC 8489 §14.5 `MESSAGE-INTEGRITY` (HMAC-SHA1) using a raw key.
    pub fn with_integrity_key(mut self, key: Vec<u8>) -> Self {
        self.integrity_key = Some(key);
        self
    }

    /// Sign the message with RFC 8489 §14.5 `MESSAGE-INTEGRITY` (HMAC-SHA1) using a short-term key.
    pub fn with_short_term_integrity(mut self, password: &str) -> Self {
        self.integrity_key = Some(password.as_bytes().to_vec());
        self
    }

    /// Sign the message with RFC 8489 §14.5 `MESSAGE-INTEGRITY` (HMAC-SHA1) using a long-term key
    /// `MD5(username:realm:password)`.
    pub fn with_long_term_integrity(mut self, username: &str, realm: &str, password: &str) -> Self {
        let input = format!("{}:{}:{}", username, realm, password);
        self.integrity_key = Some(utils::crypto::hash::md5_hash(input.as_bytes()).to_vec());
        self
    }

    /// Sign the message with RFC 8489 §14.6 `MESSAGE-INTEGRITY-SHA256` using a raw key.
    pub fn with_integrity_sha256(mut self, key: Vec<u8>) -> Self {
        self.integrity_sha256_key = Some(key);
        self
    }

    /// Append RFC 8489 §14.7 `FINGERPRINT` as the final attribute.
    pub fn with_fingerprint(mut self) -> Self {
        self.fingerprint = true;
        self
    }

    pub fn build(self) -> StunMessageResult<Message> {
        let tx_id = self
            .transaction_id
            .unwrap_or_else(TransactionId::new_random);
        let msg_type = MessageType::new(self.method, self.message_class);
        let mut attrs = self.attributes;

        if let Some(key) = self.integrity_key {
            let mut body = Vec::new();
            for attr in &attrs {
                attr.write_to(&mut body)?;
            }
            let len_with_mi = (body.len() + 24) as u16;
            let hdr = MessageHeader::new(msg_type, len_with_mi, tx_id);
            let mut signed = Vec::with_capacity(MessageHeader::bytes_count() + body.len());
            hdr.write_to(&mut signed)?;
            signed.extend_from_slice(&body);
            let digest = utils::crypto::hmac::sha1_hmac(&key, &signed);
            attrs.push(MessageIntegrity(digest).to_raw_attr(&tx_id)?);
        }

        if let Some(key) = self.integrity_sha256_key {
            let mut body = Vec::new();
            for attr in &attrs {
                attr.write_to(&mut body)?;
            }
            let len_with_mi = (body.len() + 36) as u16;
            let hdr = MessageHeader::new(msg_type, len_with_mi, tx_id);
            let mut signed = Vec::with_capacity(MessageHeader::bytes_count() + body.len());
            hdr.write_to(&mut signed)?;
            signed.extend_from_slice(&body);
            let digest = utils::crypto::hmac::sha256_hmac(&key, &signed);
            attrs.push(MessageIntegritySha256(digest.to_vec()).to_raw_attr(&tx_id)?);
        }

        if self.fingerprint {
            let mut body = Vec::new();
            for attr in &attrs {
                attr.write_to(&mut body)?;
            }
            let final_len = (body.len() + 8) as u16;
            let hdr = MessageHeader::new(msg_type, final_len, tx_id);
            let mut buf = Vec::with_capacity(MessageHeader::bytes_count() + body.len());
            hdr.write_to(&mut buf)?;
            buf.extend_from_slice(&body);
            let fp = utils::crypto::crc::crc32(&buf) ^ FINGERPRINT_XOR_MASK;
            attrs.push(Fingerprint(fp).to_raw_attr(&tx_id)?);
        }

        Ok(Message::new(MessageHeader::new(msg_type, 0, tx_id), attrs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::{
        rfc8445::{IceControlling, Priority, UseCandidate},
        rfc8489::{Username, XorMappedAddress},
    };
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    #[test]
    fn test_binding_success_integrity_and_fingerprint() {
        let tx_id = TransactionId::new([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let pwd = "ice-short-term-password";

        for addr in [
            SocketAddr::from((Ipv4Addr::new(192, 168, 1, 42), 54321)),
            SocketAddr::from((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 12345)),
        ] {
            let msg = Message::builder()
                .success()
                .binding()
                .transaction_id(tx_id)
                .attr(&XorMappedAddress(addr))
                .unwrap()
                .with_short_term_integrity(pwd)
                .with_fingerprint()
                .build()
                .unwrap();

            let raw = msg.encode().unwrap();
            assert!(Message::verify_fingerprint(&raw));
            assert!(Message::verify_integrity(&raw, pwd.as_bytes()));
            assert!(!Message::verify_integrity(&raw, b"wrong"));

            let decoded = Message::decode(&raw).unwrap();
            assert_eq!(decoded.message_class(), MessageClass::SuccessResponse);
            assert_eq!(decoded.message_method(), StunMethod::BINDING);
            assert_eq!(
                decoded.get_attr::<XorMappedAddress>().unwrap().unwrap(),
                XorMappedAddress(addr)
            );
            assert!(decoded.check_integrity(pwd.as_bytes()));
            assert!(decoded.check_fingerprint());
        }
    }

    #[test]
    fn test_ice_binding_request_with_ext_attrs() {
        let tx_id = TransactionId::new([0xAA; 12]);
        let msg = Message::builder()
            .request()
            .binding()
            .transaction_id(tx_id)
            .attr(&Username("local:remote".to_string()))
            .unwrap()
            .attr(&Priority(1862270975))
            .unwrap()
            .attr(&IceControlling(0x0102_0304_0506_0708))
            .unwrap()
            .attr(&UseCandidate)
            .unwrap()
            .with_short_term_integrity("pwd")
            .with_fingerprint()
            .build()
            .unwrap();

        let raw = msg.encode().unwrap();
        let decoded = Message::decode(&raw).unwrap();
        assert_eq!(
            decoded.get_attr::<Username>().unwrap().unwrap(),
            Username("local:remote".to_string())
        );
        assert_eq!(
            decoded.get_attr::<Priority>().unwrap().unwrap(),
            Priority(1862270975)
        );
        assert!(decoded.has_attr::<UseCandidate>());
        assert!(Message::verify_integrity(&raw, b"pwd"));
        assert!(Message::verify_fingerprint(&raw));
    }
}
