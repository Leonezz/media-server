//! Complete RFC 8489 STUN Message parsing, building, MESSAGE-INTEGRITY, and FINGERPRINT verification.

use std::{io::Cursor, net::SocketAddr};

use hmac::{Hmac, Mac};
use sha1::Sha1;
use utils::traits::{fixed_packet::FixedPacket, reader::ReadFrom, writer::WriteTo};

use crate::{
    attributes::{ATTR_FINGERPRINT, ATTR_MESSAGE_INTEGRITY, FINGERPRINT_XOR_MASK, StunAttribute},
    errors::{STUNMessageError, StunResult},
    header::{STUN_METHOD_BINDING, STUNMessageClass, STUNMessageHeader, STUNMessageType},
};

type HmacSha1 = Hmac<Sha1>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunMessage {
    pub header: STUNMessageHeader,
    pub attributes: Vec<StunAttribute>,
}

impl StunMessage {
    pub fn decode(raw: &[u8]) -> StunResult<Self> {
        if raw.len() < STUNMessageHeader::bytes_count() {
            return Err(STUNMessageError::SyntaxError(format!(
                "stun message shorter than 20 bytes: {}",
                raw.len()
            )));
        }
        let mut cursor = Cursor::new(raw);
        let header = STUNMessageHeader::read_from(&mut cursor)?;
        let expected_end = STUNMessageHeader::bytes_count() + header.message_length as usize;
        if raw.len() < expected_end {
            return Err(STUNMessageError::SyntaxError(format!(
                "stun message truncated: expected {} bytes, got {}",
                expected_end,
                raw.len()
            )));
        }

        let mut attributes = Vec::new();
        let mut read_bytes = 0usize;
        let total_attr_bytes = header.message_length as usize;
        while read_bytes < total_attr_bytes {
            let (attr, consumed) = StunAttribute::read_tlv(&mut cursor, &header.transaction_id)?;
            read_bytes += consumed;
            attributes.push(attr);
        }

        Ok(Self { header, attributes })
    }

    pub fn encode(&self) -> StunResult<Vec<u8>> {
        let mut body = Vec::new();
        for attr in &self.attributes {
            attr.write_tlv(&mut body, &self.header.transaction_id)?;
        }
        let mut hdr = self.header;
        hdr.message_length = u16::try_from(body.len()).map_err(|_| {
            STUNMessageError::SyntaxError(format!("stun body too large: {}", body.len()))
        })?;
        let mut out = Vec::with_capacity(STUNMessageHeader::bytes_count() + body.len());
        hdr.write_to(&mut out)?;
        out.extend_from_slice(&body);
        Ok(out)
    }

    pub fn username(&self) -> Option<&str> {
        self.attributes.iter().find_map(|a| match a {
            StunAttribute::Username(u) => Some(u.as_str()),
            _ => None,
        })
    }

    pub fn is_binding_request(&self) -> bool {
        self.header.stun_message_type.method == STUN_METHOD_BINDING
            && self.header.stun_message_type.message_class == STUNMessageClass::Request
    }

    pub fn has_use_candidate(&self) -> bool {
        self.attributes
            .iter()
            .any(|a| matches!(a, StunAttribute::UseCandidate))
    }

    /// Verify RFC 8489 §14.7 FINGERPRINT attribute on the raw STUN datagram.
    pub fn verify_fingerprint(raw: &[u8]) -> bool {
        if raw.len() < STUNMessageHeader::bytes_count() + 8 {
            return false;
        }
        let Ok(msg) = Self::decode(raw) else {
            return false;
        };
        let total_len = STUNMessageHeader::bytes_count() + msg.header.message_length as usize;
        let fp_offset = total_len - 8;
        if u16::from_be_bytes([raw[fp_offset], raw[fp_offset + 1]]) != ATTR_FINGERPRINT {
            return false;
        }
        let expected = u32::from_be_bytes([
            raw[fp_offset + 4],
            raw[fp_offset + 5],
            raw[fp_offset + 6],
            raw[fp_offset + 7],
        ]);
        let computed = crc32fast::hash(&raw[..fp_offset]) ^ FINGERPRINT_XOR_MASK;
        computed == expected
    }

    /// Verify RFC 8489 §14.5 MESSAGE-INTEGRITY (HMAC-SHA1) using the short-term credential `key`.
    pub fn verify_integrity(raw: &[u8], key: &[u8]) -> bool {
        if raw.len() < STUNMessageHeader::bytes_count() + 24 {
            return false;
        }
        let msg_len = u16::from_be_bytes([raw[2], raw[3]]) as usize;
        let total_len = STUNMessageHeader::bytes_count() + msg_len;
        if raw.len() < total_len {
            return false;
        }

        // Locate MESSAGE-INTEGRITY attribute offset
        let mut offset = STUNMessageHeader::bytes_count();
        let mut mi_offset = None;
        while offset + 4 <= total_len {
            let attr_type = u16::from_be_bytes([raw[offset], raw[offset + 1]]);
            let attr_len = u16::from_be_bytes([raw[offset + 2], raw[offset + 3]]) as usize;
            let padded = 4 + attr_len + ((4 - (attr_len % 4)) % 4);
            if attr_type == ATTR_MESSAGE_INTEGRITY {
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

        // Per RFC 8489 §14.5: length field adjusted to point up to and including MESSAGE-INTEGRITY
        let adjusted_len = (mi_pos + 24 - STUNMessageHeader::bytes_count()) as u16;
        let mut signed_bytes = raw[..mi_pos].to_vec();
        signed_bytes[2..4].copy_from_slice(&adjusted_len.to_be_bytes());

        let Ok(mut mac) = HmacSha1::new_from_slice(key) else {
            return false;
        };
        mac.update(&signed_bytes);
        let expected = &raw[mi_pos + 4..mi_pos + 24];
        mac.verify_slice(expected).is_ok()
    }

    /// Build a complete RFC 8489 / RFC 8445 Binding Success Response signed with
    /// `MESSAGE-INTEGRITY` (using `ice_pwd`) and `FINGERPRINT`.
    pub fn build_binding_success(
        transaction_id: [u8; 12],
        mapped_addr: SocketAddr,
        ice_pwd: &str,
    ) -> StunResult<Vec<u8>> {
        let mut body = Vec::new();
        StunAttribute::XorMappedAddress(mapped_addr).write_tlv(&mut body, &transaction_id)?;
        Self::finalize_signed_message(
            STUNMessageType {
                method: STUN_METHOD_BINDING,
                message_class: STUNMessageClass::SuccessResponse,
            },
            transaction_id,
            body,
            Some(ice_pwd.as_bytes()),
        )
    }

    /// Build a STUN Binding Error Response (e.g., 401 Unauthorized or 400 Bad Request).
    pub fn build_binding_error(
        transaction_id: [u8; 12],
        code: u16,
        reason: &str,
    ) -> StunResult<Vec<u8>> {
        let mut body = Vec::new();
        StunAttribute::ErrorCode {
            code,
            reason: reason.to_string(),
        }
        .write_tlv(&mut body, &transaction_id)?;
        Self::finalize_signed_message(
            STUNMessageType {
                method: STUN_METHOD_BINDING,
                message_class: STUNMessageClass::ErrorResponse,
            },
            transaction_id,
            body,
            None,
        )
    }

    fn finalize_signed_message(
        msg_type: STUNMessageType,
        transaction_id: [u8; 12],
        mut body: Vec<u8>,
        integrity_key: Option<&[u8]>,
    ) -> StunResult<Vec<u8>> {
        let mut out = Vec::with_capacity(STUNMessageHeader::bytes_count() + body.len() + 32);

        if let Some(key) = integrity_key {
            let len_with_mi = (body.len() + 24) as u16;
            let hdr = STUNMessageHeader::new(msg_type, len_with_mi, transaction_id);
            hdr.write_to(&mut out)?;
            out.extend_from_slice(&body);

            let mut mac = HmacSha1::new_from_slice(key)
                .map_err(|e| STUNMessageError::SyntaxError(format!("hmac init failed: {}", e)))?;
            mac.update(&out);
            let digest = mac.finalize().into_bytes();
            let mut mi = [0u8; 20];
            mi.copy_from_slice(&digest);
            StunAttribute::MessageIntegrity(mi).write_tlv(&mut body, &transaction_id)?;
        }

        // Now assemble full message with final length including FINGERPRINT (+8 bytes)
        out.clear();
        let final_len = (body.len() + 8) as u16;
        let hdr = STUNMessageHeader::new(msg_type, final_len, transaction_id);
        hdr.write_to(&mut out)?;
        out.extend_from_slice(&body);

        let fp = crc32fast::hash(&out) ^ FINGERPRINT_XOR_MASK;
        StunAttribute::Fingerprint(fp).write_tlv(&mut out, &transaction_id)?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn test_stun_message_type_encoding() {
        let binding_req = STUNMessageType {
            method: STUN_METHOD_BINDING,
            message_class: STUNMessageClass::Request,
        };
        assert_eq!(u16::from(binding_req), 0x0001);
        assert_eq!(STUNMessageType::from(0x0001), binding_req);

        let binding_resp = STUNMessageType {
            method: STUN_METHOD_BINDING,
            message_class: STUNMessageClass::SuccessResponse,
        };
        assert_eq!(u16::from(binding_resp), 0x0101);
        assert_eq!(STUNMessageType::from(0x0101), binding_resp);

        let binding_err = STUNMessageType {
            method: STUN_METHOD_BINDING,
            message_class: STUNMessageClass::ErrorResponse,
        };
        assert_eq!(u16::from(binding_err), 0x0111);
        assert_eq!(STUNMessageType::from(0x0111), binding_err);
    }

    #[test]
    fn test_binding_success_ipv4_and_ipv6_verify() {
        let tx_id = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let pwd = "supersecreticepassword";

        for addr in [
            SocketAddr::from((Ipv4Addr::new(192, 168, 1, 42), 54321)),
            SocketAddr::from((Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 12345)),
        ] {
            let raw = StunMessage::build_binding_success(tx_id, addr, pwd).unwrap();
            assert!(StunMessage::verify_fingerprint(&raw));
            assert!(StunMessage::verify_integrity(&raw, pwd.as_bytes()));
            assert!(!StunMessage::verify_integrity(&raw, b"wrongpassword"));

            let decoded = StunMessage::decode(&raw).unwrap();
            assert_eq!(
                decoded.header.stun_message_type.message_class,
                STUNMessageClass::SuccessResponse
            );
            assert!(
                decoded
                    .attributes
                    .contains(&StunAttribute::XorMappedAddress(addr))
            );
        }
    }

    #[test]
    fn test_ice_binding_request_roundtrip() {
        let tx_id = [0xAA; 12];
        let req = StunMessage {
            header: STUNMessageHeader::new(
                STUNMessageType {
                    method: STUN_METHOD_BINDING,
                    message_class: STUNMessageClass::Request,
                },
                0,
                tx_id,
            ),
            attributes: vec![
                StunAttribute::Username("localufrag:remoteufrag".to_string()),
                StunAttribute::Priority(1862270975),
                StunAttribute::IceControlling(0x0102_0304_0506_0708),
                StunAttribute::UseCandidate,
            ],
        };
        let bytes = req.encode().unwrap();
        let parsed = StunMessage::decode(&bytes).unwrap();
        assert!(parsed.is_binding_request());
        assert_eq!(parsed.username(), Some("localufrag:remoteufrag"));
        assert!(parsed.has_use_candidate());
    }
}
