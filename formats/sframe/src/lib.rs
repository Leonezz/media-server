//! Pure Sans-I/O RFC 9605 SFrame wire syntax, `WireInspect`, and optional AEAD/CTR+HMAC crypto.

#[cfg(feature = "crypto")]
pub mod crypto;
pub mod errors;
pub mod header;

#[cfg(feature = "crypto")]
pub use crypto::SFrameKeyContext;
pub use errors::{SFrameError, SFrameResult};
pub use header::{RedactedTag, SFrameCipherSuite, SFrameHeader, SFramePacket, minimal_uint_bytes};

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use wire_codec::{ByteWriter, WireDecode, WireEncode, WireInspect, WireInspectWith};

    use super::*;

    #[test]
    fn nonminimal_header_numbers_preserve_authenticated_bytes() {
        let bytes = Bytes::from_static(&[0x9a, 0, 3, 0, 0, 7]);
        let report = SFrameHeader::inspect_bytes(bytes.clone());
        let header = report.parsed.unwrap();
        assert_eq!(header.key_id(), 3);
        for (path, domain) in [
            ("config_byte.x_extended_kid", wire_codec::ValueDomain::Flag),
            (
                "config_byte.k_kid_or_len",
                wire_codec::ValueDomain::Contextual,
            ),
            (
                "config_byte.c_ctr_or_len",
                wire_codec::ValueDomain::Contextual,
            ),
            ("key_id", wire_codec::ValueDomain::Identifier),
            ("counter", wire_codec::ValueDomain::Numeric),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.desc.semantics.domain, Some(domain), "{path}");
        }
        assert_eq!(header.counter(), 7);
        assert_eq!(
            report
                .tree
                .find_by_path("kid_bytes")
                .unwrap()
                .span
                .byte_range(),
            1..3
        );
        assert_eq!(
            report
                .tree
                .find_by_path("ctr_bytes")
                .unwrap()
                .span
                .byte_range(),
            3..6
        );
        assert_eq!(header.encode_to_vec().unwrap(), bytes.as_ref());
        assert_eq!(header, SFrameHeader::decode_exact(bytes.clone()).unwrap());
        for end in 0..bytes.len() {
            let prefix = bytes.slice(..end);
            assert!(SFrameHeader::decode_exact(prefix.clone()).is_err());
            assert!(SFrameHeader::inspect_bytes(prefix).parsed.is_err());
        }
    }

    #[test]
    fn sframe_header_short_and_extended_roundtrip_and_inspect() {
        for (kid, ctr, expected_len) in [
            (0u64, 0u64, 1usize),
            (7, 7, 1),
            (8, 7, 2),
            (0x1234, 0x010203, 6),
            (u64::MAX, u64::MAX, 17),
        ] {
            let hdr = SFrameHeader::new(kid, ctr);
            let mut buf = BytesMut::new();
            hdr.encode(&mut ByteWriter::new(&mut buf)).unwrap();
            let raw = buf.freeze();
            assert_eq!(raw.len(), expected_len);
            let rep = SFrameHeader::inspect_bytes(raw);
            let parsed = rep.parsed.unwrap();
            assert_eq!(parsed.key_id(), kid);
            assert_eq!(parsed.counter(), ctr);
            assert!(
                rep.tree
                    .find_by_path("config_byte.x_extended_kid")
                    .is_some()
            );
            assert!(
                rep.tree
                    .find_by_path("config_byte.y_extended_ctr")
                    .is_some()
            );
        }

        // Truncated extended counter retains config byte and errors cleanly.
        let truncated = Bytes::from_static(&[0x09, 0xAA]); // X=0, K=0, Y=1, C=1 => needs 2 ctr bytes
        let err = SFrameHeader::decode_exact(truncated.clone()).unwrap_err();
        assert!(matches!(err, SFrameError::Wire(_)));
        let rep = SFrameHeader::inspect_bytes(truncated);
        assert!(rep.parsed.is_err());
        assert!(rep.tree.find_by_path("config_byte").is_some());
    }

    #[test]
    fn sframe_packet_inspect_with_suite_splits_ciphertext_and_redacts_tag() {
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&[0x92, 0x01, 0x02]); // X=1, K=1 (2B kid), Y=0, C=2
        buf.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]); // 4B ciphertext
        buf.extend_from_slice(&[0xAA; 16]); // 16B GCM tag
        let raw = buf.freeze();

        let rep = SFramePacket::inspect_bytes_with(raw, SFrameCipherSuite::Aes128GcmSha256_128);
        let pkt = rep.parsed.unwrap();
        assert_eq!(pkt.header.key_id(), 0x0102);
        assert_eq!(pkt.header.counter(), 2);
        assert_eq!(pkt.ciphertext.as_ref(), &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(pkt.auth_tag.as_ref().unwrap().0.len(), 16);
        assert!(!format!("{:?}", rep.tree).contains("aaaa"));
        assert_eq!(
            rep.tree
                .find_by_path("ciphertext")
                .unwrap()
                .span
                .byte_range(),
            3..7
        );
        assert_eq!(
            rep.tree.find_by_path("auth_tag").unwrap().span.byte_range(),
            7..23
        );
    }

    #[cfg(feature = "crypto")]
    #[test]
    fn sframe_protect_unprotect_tamper_and_replay_rejection() {
        let base_key = [0x42u8; 32];
        for suite in [
            SFrameCipherSuite::Aes128GcmSha256_128,
            SFrameCipherSuite::Aes256GcmSha512_128,
            SFrameCipherSuite::Aes128CtrHmacSha256_80,
            SFrameCipherSuite::Aes128CtrHmacSha256_64,
            SFrameCipherSuite::Aes128CtrHmacSha256_32,
        ] {
            let mut tx = SFrameKeyContext::from_base_key(suite, 0x1234, &base_key).unwrap();
            let mut rx = SFrameKeyContext::from_base_key(suite, 0x1234, &base_key).unwrap();
            let pt = b"hello RFC 9605 media payload";
            let sealed = tx.protect(pt, b"meta-aad").unwrap();
            let rep = SFramePacket::inspect_bytes_with(sealed.clone(), suite);
            assert!(rep.parsed.is_ok());

            let opened = rx.unprotect(&sealed, b"meta-aad").unwrap();
            assert_eq!(opened.as_ref(), pt);

            // Replay must be rejected.
            assert!(matches!(
                rx.unprotect(&sealed, b"meta-aad"),
                Err(SFrameError::ReplayRejected)
            ));

            // Tampering with ciphertext or AAD must fail authentication.
            let mut tampered = tx.protect(pt, b"meta-aad").unwrap().to_vec();
            let last = tampered.len() - 1;
            tampered[last] ^= 0x01;
            assert!(matches!(
                rx.unprotect(&tampered, b"meta-aad"),
                Err(SFrameError::AuthenticationFailed)
            ));
            let sealed2 = tx.protect(pt, b"meta-aad").unwrap();
            assert!(matches!(
                rx.unprotect(&sealed2, b"wrong-aad"),
                Err(SFrameError::AuthenticationFailed)
            ));
        }
    }
}
