//! STUN construction fixes the transaction context before encoding any attributes.

use std::borrow::Cow;

use bytes::BytesMut;
use wire_codec::{ByteWriter, WireEncode};

use crate::{
    attributes::{
        RawAttribute, StunAttributeExt,
        rfc8489::{FINGERPRINT_XOR_MASK, Fingerprint, MessageIntegrity, MessageIntegritySha256},
    },
    errors::{StunMessageError, StunMessageResult},
    header::{MessageClass, MessageHeader, MessageType, TransactionId},
    message::Message,
    methods::StunMethod,
};

/// Signing keys only live until finalization. Deliberately has no Debug implementation.
#[derive(Default)]
pub struct Signing<'a> {
    sha1: Option<Cow<'a, [u8]>>,
    sha256: Option<&'a [u8]>,
    fingerprint: bool,
}

impl<'a> Signing<'a> {
    pub fn fingerprint() -> Self {
        Self {
            fingerprint: true,
            ..Self::default()
        }
    }

    pub fn with_integrity_key(self, key: &'a [u8]) -> Self {
        self.with_optional_integrity_key(Some(key))
    }

    pub fn with_optional_integrity_key(mut self, key: Option<&'a [u8]>) -> Self {
        self.sha1 = key.map(Cow::Borrowed);
        self
    }

    pub fn with_short_term_integrity(self, password: &'a str) -> Self {
        self.with_integrity_key(password.as_bytes())
    }

    pub fn with_long_term_integrity(mut self, username: &str, realm: &str, password: &str) -> Self {
        self.sha1 = Some(Cow::Owned(
            Self::long_term_key(username, realm, password).to_vec(),
        ));
        self
    }

    /// RFC 8489 §9.2.2. Derive the legacy long-term key for signing and verifying a response.
    pub fn long_term_key(username: &str, realm: &str, password: &str) -> [u8; 16] {
        let input = format!("{username}:{realm}:{password}");
        utils::crypto::hash::md5_hash(input.as_bytes())
    }

    pub fn with_integrity_sha256(mut self, key: &'a [u8]) -> Self {
        self.sha256 = Some(key);
        self
    }
}

#[must_use]
#[derive(Debug)]
pub struct MessageBuilder {
    message: Message,
}

impl Message {
    pub fn request(method: StunMethod, transaction_id: TransactionId) -> MessageBuilder {
        MessageBuilder::new(method, MessageClass::Request, transaction_id)
    }

    pub fn indication(method: StunMethod, transaction_id: TransactionId) -> MessageBuilder {
        MessageBuilder::new(method, MessageClass::Indication, transaction_id)
    }

    pub fn success_response(request: &Self) -> MessageBuilder {
        MessageBuilder::new(
            request.message_method(),
            MessageClass::SuccessResponse,
            *request.transaction_id(),
        )
    }

    pub fn error_response(request: &Self) -> MessageBuilder {
        MessageBuilder::new(
            request.message_method(),
            MessageClass::ErrorResponse,
            *request.transaction_id(),
        )
    }
}

impl MessageBuilder {
    fn new(method: StunMethod, class: MessageClass, transaction_id: TransactionId) -> Self {
        Self {
            message: Message::empty(MessageHeader::new(
                MessageType::new(method, class),
                0,
                transaction_id,
            )),
        }
    }

    pub fn attr<A: StunAttributeExt>(mut self, attr: &A) -> StunMessageResult<Self> {
        if matches!(
            A::ATTR_TYPE,
            MessageIntegrity::ATTR_TYPE
                | MessageIntegritySha256::ATTR_TYPE
                | Fingerprint::ATTR_TYPE
        ) {
            return Err(StunMessageError::ProtectedAttribute(A::ATTR_TYPE));
        }
        self.message.push(RawAttribute::encode_typed(
            attr,
            self.message.transaction_id(),
        )?)?;
        Ok(self)
    }

    /// RFC 8489 §§14.5–14.7. Each integrity calculation covers the preceding
    /// bytes with the length set to the end of the attribute being added.
    pub fn finish(self, signing: Signing<'_>) -> StunMessageResult<Message> {
        let mut message = self.message;
        // Preflight the entire trailer before allocating a buffer or calculating a MAC.
        let mut end = message.header().message_length;
        let mut reserve = |len| -> StunMessageResult<u16> {
            end = RawAttribute::extend_body_len(end, len)?;
            Ok(end)
        };
        let sha1_end = signing.sha1.as_ref().map(|_| reserve(20)).transpose()?;
        let sha256_end = signing.sha256.map(|_| reserve(32)).transpose()?;
        let fingerprint_end = signing.fingerprint.then(|| reserve(4)).transpose()?;
        if end == message.header().message_length {
            return Ok(message);
        }

        let mut prefix = BytesMut::with_capacity(MessageHeader::LEN + usize::from(end));
        WireEncode::encode(&message, &mut ByteWriter::new(&mut prefix))?;
        if let (Some(key), Some(len)) = (signing.sha1, sha1_end) {
            prefix[2..4].copy_from_slice(&len.to_be_bytes());
            let mac = MessageIntegrity(utils::crypto::hmac::sha1_hmac(&key, &prefix));
            let attr = RawAttribute::encode_typed(&mac, message.transaction_id())?;
            attr.encode(&mut ByteWriter::new(&mut prefix))?;
            message.push(attr)?;
        }
        if let (Some(key), Some(len)) = (signing.sha256, sha256_end) {
            prefix[2..4].copy_from_slice(&len.to_be_bytes());
            let mac =
                MessageIntegritySha256(utils::crypto::hmac::sha256_hmac(key, &prefix).to_vec());
            let attr = RawAttribute::encode_typed(&mac, message.transaction_id())?;
            attr.encode(&mut ByteWriter::new(&mut prefix))?;
            message.push(attr)?;
        }
        if let Some(len) = fingerprint_end {
            prefix[2..4].copy_from_slice(&len.to_be_bytes());
            let fingerprint =
                Fingerprint(wire_codec::crc::crc32_ieee(&prefix) ^ FINGERPRINT_XOR_MASK);
            message.push(RawAttribute::encode_typed(
                &fingerprint,
                message.transaction_id(),
            )?)?;
        }
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::*;
    use crate::attributes::{
        rfc8445::{IceControlling, Priority, UseCandidate},
        rfc8489::{Username, XorMappedAddress},
    };

    #[test]
    fn test_binding_success_integrity_and_fingerprint() {
        let tx_id = TransactionId::new([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
        let pwd = "ice-short-term-password";

        for addr in [
            SocketAddr::from((Ipv4Addr::new(192, 168, 1, 42), 54321)),
            SocketAddr::from((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 12345)),
        ] {
            let req = Message::request(StunMethod::BINDING, tx_id)
                .finish(Signing::default())
                .unwrap();
            let msg = Message::success_response(&req)
                .attr(&XorMappedAddress(addr))
                .unwrap()
                .finish(Signing::fingerprint().with_short_term_integrity(pwd))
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
        let msg = Message::request(StunMethod::BINDING, tx_id)
            .attr(&Username("local:remote".to_string()))
            .unwrap()
            .attr(&Priority(1862270975))
            .unwrap()
            .attr(&IceControlling(0x0102_0304_0506_0708))
            .unwrap()
            .attr(&UseCandidate)
            .unwrap()
            .finish(Signing::fingerprint().with_short_term_integrity("pwd"))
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

    #[test]
    fn ipv6_xor_is_reencoded_for_each_request_and_response() {
        let addr = XorMappedAddress("[2001:db8::7]:8443".parse().unwrap());
        let method = StunMethod::try_from(0xabc).unwrap();
        assert!(matches!(
            StunMethod::try_from(0x1000),
            Err(StunMessageError::InvalidMethod(0x1000))
        ));
        let wire_addresses = [1, 2].map(|id| {
            let tx = TransactionId::new([id; 12]);
            let request = Message::request(method, tx)
                .attr(&addr)
                .unwrap()
                .finish(Signing::default())
                .unwrap();
            for (builder, class) in [
                (
                    Message::success_response(&request),
                    MessageClass::SuccessResponse,
                ),
                (
                    Message::error_response(&request),
                    MessageClass::ErrorResponse,
                ),
            ] {
                let response = builder
                    .attr(&addr)
                    .unwrap()
                    .finish(Signing::default())
                    .unwrap();
                let decoded = Message::decode(&response.encode().unwrap()).unwrap();
                assert_eq!(decoded.message_class(), class);
                assert_eq!(decoded.message_method(), method);
                assert_eq!(decoded.transaction_id(), &tx);
                assert_eq!(decoded.attributes(), request.attributes());
                assert_eq!(
                    decoded.get_attr::<XorMappedAddress>().unwrap().unwrap(),
                    addr
                );
            }
            request.attributes()[0].value.clone()
        });
        assert_ne!(wire_addresses[0], wire_addresses[1]);
    }

    struct Extension<const TYPE: u16>(Vec<u8>);

    impl<const TYPE: u16> StunAttributeExt for Extension<TYPE> {
        const ATTR_TYPE: u16 = TYPE;
        fn decode_value(value: &[u8], _: &TransactionId) -> StunMessageResult<Self> {
            Ok(Self(value.to_vec()))
        }
        fn encode_value(&self, _: &TransactionId) -> StunMessageResult<Vec<u8>> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn protected_attributes_cannot_be_added_by_type_or_extension() {
        fn rejected<A: StunAttributeExt>(attr: A) {
            let builder = Message::request(StunMethod::BINDING, TransactionId::new([0; 12]));
            assert!(
                matches!(builder.attr(&attr), Err(StunMessageError::ProtectedAttribute(code)) if code == A::ATTR_TYPE)
            );
        }
        rejected(MessageIntegrity([0; 20]));
        rejected(MessageIntegritySha256(vec![0; 32]));
        rejected(Fingerprint(0));
        rejected(Extension::<0x0008>(vec![]));
        rejected(Extension::<0x001c>(vec![]));
        rejected(Extension::<0x8028>(vec![]));
    }

    #[test]
    fn signing_generates_one_trailer_in_protocol_order() {
        let signing = Signing::fingerprint()
            .with_integrity_sha256(b"second")
            .with_integrity_key(b"old")
            .with_integrity_key(b"first");
        let msg = Message::request(StunMethod::BINDING, TransactionId::new([1; 12]))
            .attr(&Username("a".into()))
            .unwrap()
            .finish(signing)
            .unwrap();
        let types: Vec<_> = msg.attributes().iter().map(|a| a.attr_type).collect();
        assert_eq!(types, [0x0006, 0x0008, 0x001c, 0x8028]);
        let raw = msg.encode().unwrap();
        assert!(Message::verify_integrity(&raw, b"first"));
        assert!(Message::verify_fingerprint(&raw));
        // SHA-256 covers the padded USERNAME and the complete SHA-1 attribute.
        let mut prefix = raw[..MessageHeader::LEN + 8 + 24].to_vec();
        prefix[2..4].copy_from_slice(&(8u16 + 24 + 36).to_be_bytes());
        assert_eq!(
            msg.attributes()[2].value,
            utils::crypto::hmac::sha256_hmac(b"second", &prefix)
        );
    }

    #[test]
    fn aligned_body_limit_includes_every_signing_attribute() {
        let message = |len, signing| {
            Message::indication(StunMethod::BINDING, TransactionId::new([3; 12]))
                .attr(&Extension::<0xf001>(vec![0; len]))?
                .finish(signing)
        };
        for (trailer, signing) in [
            (0, Signing::default as fn() -> Signing<'static>),
            (8, Signing::fingerprint),
            (24, || Signing::default().with_integrity_key(b"key")),
            (36, || Signing::default().with_integrity_sha256(b"key")),
            (68, || {
                Signing::fingerprint()
                    .with_integrity_key(b"key")
                    .with_integrity_sha256(b"key")
            }),
        ] {
            let payload = 65_532 - trailer - 4;
            let msg = message(payload, signing()).unwrap();
            let encoded = msg.encode().unwrap();
            assert_eq!(msg.header().message_length, 65_532);
            assert_eq!(encoded.len(), MessageHeader::LEN + 65_532);
            assert_eq!(Message::decode(&encoded).unwrap(), msg);
            // A single extra octet rounds the body up to 65,536 bytes.
            assert!(matches!(
                message(payload + 1, signing()),
                Err(StunMessageError::MessageTooLong)
            ));
        }
        assert!(matches!(
            message(65_536, Signing::default()),
            Err(StunMessageError::MessageTooLong)
        ));
    }
}
