//! Pure Sans-I/O RFC 6455 WebSocket wire syntax, `WireInspect`, handshake, and message assembler.

pub mod assembler;
pub mod errors;
pub mod frame;
pub mod handshake;

pub use assembler::{WsAssemblerConfig, WsMessage, WsMessageAssembler};
pub use errors::{WsFormatError, WsFormatResult};
pub use frame::{
    MAX_CONTROL_FRAME_PAYLOAD, RedactedMaskKey, WsFrame, WsFrameHeader, WsOpcode, apply_mask,
    is_valid_close_code,
};
pub use handshake::compute_websocket_accept;

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use wire_codec::{BitHit, BitPos, WireDecode, WireInspect};

    use super::*;

    #[test]
    fn rfc6455_handshake_accept_vector() {
        // RFC 6455 §1.3 official example.
        let accept = compute_websocket_accept("dGhlIHNhbXBsZSBub25jZQ==").unwrap();
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert!(matches!(
            compute_websocket_accept("short"),
            Err(WsFormatError::InvalidHandshakeKey)
        ));
    }

    #[test]
    fn frame_roundtrip_bit_inspect_and_validation() {
        let frame = WsFrame::new(
            true,
            WsOpcode::Binary,
            Bytes::from_static(&[0x46, 0x4C, 0x56, 0x01]),
            Some([0x12, 0x34, 0x56, 0x78]),
        )
        .unwrap();
        let raw = frame.encode_to_bytes().unwrap();
        let rep = WsFrame::inspect_bytes(raw.clone());
        let parsed = rep.parsed.unwrap();
        assert_eq!(parsed.header.opcode, WsOpcode::Binary);
        assert!(parsed.header.masking_key.is_some());
        let mask_bit = rep.tree.find_by_path("header.byte1.masked").unwrap();
        assert_eq!(
            rep.tree.node_at_bit(BitPos::from_total_bits(0, 8)),
            BitHit::Node(mask_bit.id)
        );
        assert_eq!(mask_bit.span.byte_range(), 1..2);
        assert_eq!(parsed.unmasked_payload().as_ref(), b"FLV\x01");
        assert!(!format!("{:?}", rep.tree).contains("12345678"));
        let fin_node = rep.tree.find_by_path("header.byte0.fin").unwrap();
        assert_eq!(
            rep.tree.node_at_bit(BitPos::from_total_bits(0, 0)),
            BitHit::Node(fin_node.id)
        );
        assert_eq!(
            rep.tree.find_by_path("payload").unwrap().span.byte_range(),
            6..10
        );

        // Non-zero RSV bit rejected.
        assert!(matches!(
            WsFrame::decode_exact(Bytes::from_static(&[0xC2, 0x00])),
            Err(WsFormatError::NonZeroRsvBits)
        ));
        // Reserved opcode rejected.
        assert!(matches!(
            WsFrame::decode_exact(Bytes::from_static(&[0x83, 0x00])),
            Err(WsFormatError::InvalidOpcode(3))
        ));
        // Non-minimal 16-bit length rejected.
        assert!(matches!(
            WsFrame::decode_exact(Bytes::from_static(&[0x82, 0x7E, 0x00, 0x10])),
            Err(WsFormatError::InvalidLength(_))
        ));
        // Fragmented ping rejected.
        assert!(matches!(
            WsFrame::decode_exact(Bytes::from_static(&[0x09, 0x00])),
            Err(WsFormatError::InvalidControlFrame(_))
        ));
    }

    #[test]
    fn assembler_fragmentation_control_interleaving_and_budgets() {
        let mut asm = WsMessageAssembler::new(WsAssemblerConfig {
            require_masked: true,
            max_frame_bytes: 64,
            max_message_bytes: 8,
            max_fragments: 2,
        });
        let f1 = WsFrame::new(
            false,
            WsOpcode::Text,
            Bytes::from_static(b"hel"),
            Some([1, 2, 3, 4]),
        )
        .unwrap();
        let ping = WsFrame::new(
            true,
            WsOpcode::Ping,
            Bytes::from_static(b"p"),
            Some([5, 6, 7, 8]),
        )
        .unwrap();
        let f2 = WsFrame::new(
            true,
            WsOpcode::Continuation,
            Bytes::from_static(b"lo"),
            Some([9, 10, 11, 12]),
        )
        .unwrap();
        asm.push_bytes(&f1.encode_to_bytes().unwrap()).unwrap();
        asm.push_bytes(&ping.encode_to_bytes().unwrap()).unwrap();
        asm.push_bytes(&f2.encode_to_bytes().unwrap()).unwrap();
        assert_eq!(
            asm.poll_message().unwrap(),
            Some(WsMessage::Ping(Bytes::from_static(b"p")))
        );
        assert_eq!(
            asm.poll_message().unwrap(),
            Some(WsMessage::Text("hello".to_owned()))
        );

        // Unmasked frame rejected when server requires masking.
        let bad = WsFrame::binary(Bytes::from_static(b"x"));
        asm.push_bytes(&bad.encode_to_bytes().unwrap()).unwrap();
        assert!(matches!(
            asm.poll_message(),
            Err(WsFormatError::MaskingViolation)
        ));
    }

    #[test]
    fn assembler_handles_partial_headers_coalesced_frames_and_rejects_oversized_unmasked_early() {
        let mut asm = WsMessageAssembler::new(WsAssemblerConfig {
            require_masked: true,
            max_frame_bytes: 16,
            max_message_bytes: 16,
            max_fragments: 4,
        });
        // Two 12-byte frames coalesced into one read exceed max_message_bytes (16) individually? No, each is 12B.
        let f1 = WsFrame::new(
            true,
            WsOpcode::Binary,
            Bytes::from(vec![0xAA; 12]),
            Some([1, 2, 3, 4]),
        )
        .unwrap()
        .encode_to_bytes()
        .unwrap();
        let f2 = WsFrame::new(
            true,
            WsOpcode::Binary,
            Bytes::from(vec![0xBB; 12]),
            Some([5, 6, 7, 8]),
        )
        .unwrap()
        .encode_to_bytes()
        .unwrap();
        // Trickle f1 byte-by-byte to exercise zero-copy partial header decoding.
        for &b in &f1[..f1.len() - 1] {
            asm.push_bytes(&[b]).unwrap();
            assert_eq!(asm.poll_message().unwrap(), None);
        }
        let mut tail = Vec::with_capacity(1 + f2.len());
        tail.push(f1[f1.len() - 1]);
        tail.extend_from_slice(&f2);
        asm.push_bytes(&tail).unwrap();
        assert_eq!(
            asm.poll_message().unwrap(),
            Some(WsMessage::Binary(Bytes::from(vec![0xAA; 12])))
        );
        assert_eq!(
            asm.poll_message().unwrap(),
            Some(WsMessage::Binary(Bytes::from(vec![0xBB; 12])))
        );
        assert_eq!(asm.buffered_len(), 0);

        // Unmasked header with declared length > max_frame_bytes rejected immediately before payload arrives.
        asm.push_bytes(&[0x82, 0x7E, 0x01, 0x00]).unwrap();
        assert!(matches!(
            asm.poll_message(),
            Err(WsFormatError::MaskingViolation)
        ));
    }
}
