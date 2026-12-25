//! Pure Sans-I/O SRT v1.5 wire syntax and bit-level `WireInspect`.

pub mod control;
pub mod errors;
pub mod handshake;
pub mod header;
pub mod km;
pub mod packet;
pub mod seq;
pub mod streamid;

pub use control::{AckCif, DropReqCif, MAX_NAK_ENTRIES, NakCif, NakEntry, SrtControlCif};
pub use errors::{SrtFormatError, SrtFormatResult};
pub use handshake::{
    HS_BASE_CIF_LEN, HandshakeCif, HandshakeType, HsExtension, HsV5Capabilities, MAX_HS_EXTENSIONS,
    MAX_STREAM_ID_BYTES, RedactedStreamId, SRT_MAGIC_CODE, SrtRejectReason, decode_hs_peer_ip,
    decode_hs_string_words, encode_hs_peer_ip, encode_hs_string_words, hs_ext_flags, srt_flags,
};
pub use header::{
    ControlPacketHeader, ControlType, DataPacketHeader, KeySpec, PacketPosition, SRT_HEADER_LEN,
};
pub use km::{
    KM_PACKET_TYPE, KM_SALT_LEN, KM_SE_LIVE_TS, KM_SIGNATURE, KM_VERSION, KmAuth, KmCipher,
    KmErrorCode, KmKeyLen, KmMessage, KmPayload, RedactedSalt, RedactedWrappedKeys,
};
pub use packet::{SrtControlPacket, SrtDataPacket, SrtPacket};
pub use seq::{MSG_MASK, MsgNumber, SEQ_HALF, SEQ_MASK, SeqNumber, seq_cmp, seq_diff};
pub use streamid::{STREAM_ID_PREFIX, SrtStreamId, SrtStreamMode};

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use bytes::{Bytes, BytesMut};
    use wire_codec::{ByteWriter, WireDecode, WireEncode, WireInspect};

    use super::*;

    #[test]
    fn data_packet_roundtrip_and_bit_inspect_coverage() {
        let pkt = SrtPacket::Data(SrtDataPacket {
            header: DataPacketHeader {
                seq_number: SeqNumber::new(0x1234_5678).unwrap(),
                position: PacketPosition::Solo,
                in_order: true,
                encryption: KeySpec::Even,
                retransmitted: true,
                msg_number: MsgNumber::new(42).unwrap(),
                timestamp_us: 999_001,
                dst_socket_id: 0xDEAD_BEEF,
            },
            payload: Bytes::from_static(&[0x47, 0x00, 0x00, 0x10]),
        });
        let mut buf = BytesMut::new();
        pkt.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let bytes = buf.freeze();
        assert_eq!(bytes.len(), 20);

        let decoded = SrtPacket::decode_exact(bytes.clone()).unwrap();
        assert_eq!(decoded, pkt);

        let report = SrtPacket::inspect_bytes(bytes.clone());
        assert_eq!(report.parsed.unwrap(), pkt);
        let seq_node = report
            .tree
            .find_by_path("data.header.flags_and_seq.seq_number")
            .expect("seq_number node");
        assert_eq!(seq_node.span.start.to_wire_bits(), 1);
        assert_eq!(seq_node.span.end.to_wire_bits(), 32);
        let rexmit_node = report
            .tree
            .find_by_path("data.header.flags_and_seq.retransmitted")
            .expect("retransmitted node");
        assert_eq!(rexmit_node.span.start.to_wire_bits(), 37);
        assert_eq!(rexmit_node.span.end.to_wire_bits(), 38);
        assert_eq!(
            report
                .tree
                .node_at_bit(wire_codec::BitPos::from_total_bits(0, 37)),
            wire_codec::BitHit::Node(rexmit_node.id)
        );
        // Verify root covers the whole 20-byte packet without gaps.
        let root = report.tree.root().expect("root node");
        assert_eq!(root.span.byte_range(), 0..20);
        // Fixed 16-byte header prefix leaves payload + trailing bytes unconsumed.
        let (hdr_report, hdr_rem) = DataPacketHeader::inspect_prefix(bytes.clone());
        assert!(hdr_report.parsed.is_ok());
        assert_eq!(&hdr_rem[..], &[0x47, 0x00, 0x00, 0x10]);
    }

    #[test]
    fn handshake_hsv5_sid_word_endianness_and_km_redaction() {
        let sid_text = "#!::r=live/cam,m=publish,s=PRIVATE_TOKEN";
        let hs = SrtPacket::Control(SrtControlPacket {
            header: ControlPacketHeader {
                control_type: ControlType::Handshake,
                subtype: 0,
                type_specific_info: 0,
                timestamp_us: 123,
                dst_socket_id: 0,
            },
            cif: SrtControlCif::Handshake(Box::new(HandshakeCif {
                version: 5,
                encryption_field: 2,
                extension_field: hs_ext_flags::HSREQ | hs_ext_flags::KMREQ | hs_ext_flags::CONFIG,
                initial_packet_seq: 100,
                max_transmission_unit: 1500,
                max_flow_window_size: 8192,
                handshake_type: HandshakeType::Conclusion,
                srt_socket_id: 0x0102_0304,
                syn_cookie: 0xAABB_CCDD,
                peer_ip_raw: encode_hs_peer_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                extensions: vec![
                    HsExtension::HsReq(HsV5Capabilities {
                        srt_version: 0x0001_0500,
                        srt_flags: srt_flags::DEFAULT_LIVE,
                        recv_tsbpd_delay_ms: 120,
                        send_tsbpd_delay_ms: 120,
                    }),
                    HsExtension::KmReq(KmPayload::Message(KmMessage {
                        sign: KM_SIGNATURE,
                        key_spec: KeySpec::Even,
                        keki: 0,
                        cipher: KmCipher::AesCtr,
                        auth: KmAuth::None,
                        key_len: KmKeyLen::Aes128,
                        salt: RedactedSalt([0xAA; 16]),
                        wrapped_keys: RedactedWrappedKeys(Bytes::from(vec![0xBB; 24])),
                    })),
                    HsExtension::StreamId(RedactedStreamId(sid_text.to_owned())),
                ],
            })),
        });

        let mut buf = BytesMut::new();
        hs.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let bytes = buf.freeze();

        // Confirm `libsrt` 4-byte word reversal: "#!::" -> "::!#"
        let sid_pos = bytes
            .windows(4)
            .position(|w| w == b"::!#")
            .expect("word-reversed SID prefix");
        assert!(sid_pos >= SRT_HEADER_LEN + HS_BASE_CIF_LEN);

        let report = SrtPacket::inspect_bytes(bytes.clone());
        assert_eq!(report.parsed.unwrap(), hs);
        let debug_tree = format!("{:?}", report.tree);
        assert!(!debug_tree.contains("PRIVATE_TOKEN"));
        assert!(!debug_tree.contains("aabb"));
    }

    #[test]
    fn nak_range_and_truncation_diagnostics() {
        let nak = SrtPacket::Control(SrtControlPacket {
            header: ControlPacketHeader {
                control_type: ControlType::Nak,
                subtype: 0,
                type_specific_info: 0,
                timestamp_us: 0,
                dst_socket_id: 7,
            },
            cif: SrtControlCif::Nak(NakCif {
                entries: vec![
                    NakEntry::Single(SeqNumber::new(10).unwrap()),
                    NakEntry::Range {
                        start: SeqNumber::new(12).unwrap(),
                        end: SeqNumber::new(15).unwrap(),
                    },
                ],
            }),
        });
        let mut buf = BytesMut::new();
        nak.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let full = buf.freeze();
        assert_eq!(SrtPacket::decode_exact(full.clone()).unwrap(), nak);

        // Truncate range end word.
        let truncated = full.slice(..full.len() - 4);
        let err = SrtPacket::decode_exact(truncated.clone()).unwrap_err();
        assert!(matches!(err, SrtFormatError::IncompleteNakRange));
        let report = SrtPacket::inspect_bytes(truncated);
        assert!(report.parsed.is_err());
    }

    #[test]
    fn streamid_parses_access_control_rejects_duplicates_and_redacts_secrets() {
        let sid =
            SrtStreamId::parse("#!::r=live/cam,m=publish,u=alice,s=SECRET_TOK,t=stream").unwrap();
        assert_eq!(sid.split_app_stream().unwrap(), ("live", "cam"));
        assert_eq!(sid.mode, SrtStreamMode::Publish);
        assert!(!format!("{sid:?}").contains("SECRET_TOK"));
        assert!(matches!(
            SrtStreamId::parse("#!::r=a/b,r=c/d"),
            Err(SrtFormatError::DuplicateStreamIdKey)
        ));
        assert!(matches!(
            SrtStreamId::parse("#!::r=a/b,t=file"),
            Err(SrtFormatError::UnsupportedStreamIdType)
        ));
        let plain = SrtStreamId::parse("/live/cam").unwrap();
        assert_eq!(plain.mode, SrtStreamMode::Request);
        assert_eq!(plain.split_app_stream().unwrap(), ("live", "cam"));
    }

    #[test]
    fn ack_light_full_dropreq_and_handshake_truncation() {
        let light = AckCif::light(SeqNumber::new(42).unwrap());
        let mut buf = BytesMut::new();
        light.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let light_bytes = buf.freeze();
        assert_eq!(light_bytes.len(), 4);
        assert_eq!(AckCif::decode_exact(light_bytes).unwrap(), light);

        let full = AckCif {
            last_ack_seq: SeqNumber::new(99).unwrap(),
            rtt_us: Some(12_000),
            rtt_var_us: Some(1_500),
            avail_buf_pkts: Some(4096),
            pkt_recv_rate_pps: Some(500),
            est_link_cap_pps: Some(10_000),
            recv_rate_bps: Some(1_250_000),
        };
        let mut buf = BytesMut::new();
        full.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let full_bytes = buf.freeze();
        assert_eq!(full_bytes.len(), 28);
        let rep = AckCif::inspect_bytes(full_bytes);
        assert_eq!(rep.parsed.unwrap(), full);
        assert_eq!(
            rep.tree
                .find_by_path("recv_rate_bps")
                .unwrap()
                .span
                .byte_range(),
            24..28
        );

        let dropreq = DropReqCif {
            first_seq: SeqNumber::new(10).unwrap(),
            last_seq: SeqNumber::new(20).unwrap(),
        };
        let mut buf = BytesMut::new();
        dropreq.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let drop_bytes = buf.freeze();
        assert_eq!(drop_bytes.len(), 8);
        assert_eq!(DropReqCif::decode_exact(drop_bytes).unwrap(), dropreq);

        // Truncated handshake CIF retains parsed prefix and reports error.
        let hs_trunc = Bytes::from_static(&[0, 0, 0, 5, 0, 0, 0x4A, 0x17, 0, 0]);
        let hs_err = HandshakeCif::decode_exact(hs_trunc.clone()).unwrap_err();
        assert!(hs_err.is_truncated());
        let hs_rep = HandshakeCif::inspect_bytes(hs_trunc);
        assert!(hs_rep.parsed.is_err());
        assert!(hs_rep.tree.find_by_path("version").is_some());
    }

    #[test]
    fn handshake_type_wire_values_match_libsrt() {
        for (raw, expected) in [
            (0x0000_0000, HandshakeType::WaveAHand),
            (0x0000_0001, HandshakeType::Induction),
            (0xFFFF_FFFD, HandshakeType::Done),
            (0xFFFF_FFFE, HandshakeType::Agreement),
            (0xFFFF_FFFF, HandshakeType::Conclusion),
        ] {
            assert_eq!(HandshakeType::from_wire(raw), expected);
            assert_eq!(expected.to_wire(), raw);
        }
    }

    #[test]
    fn seq_number_wraps_cleanly_across_31_bits() {
        let a = SeqNumber::new(SEQ_MASK).unwrap();
        let b = a.next();
        assert_eq!(b.get(), 0);
        assert!(a.is_before(b));
        assert_eq!(b.diff(a), 1);
    }
}
