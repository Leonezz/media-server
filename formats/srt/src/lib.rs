//! Pure Sans-I/O SRT v1.5 wire syntax and bit-level `WireInspect`.

pub mod control;
pub mod errors;
pub mod handshake;
pub mod header;
pub mod km;
pub mod packet;
pub mod seq;
pub mod streamid;

pub use control::{
    AckCif, DropReqCif, MAX_ACK_EXTRA_WORDS, MAX_NAK_ENTRIES, NakCif, NakEntry, PeerErrorPadding,
    SrtControlCif,
};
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
pub use streamid::{STREAM_ID_PREFIX, SrtStreamExtension, SrtStreamId, SrtStreamMode};

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use bytes::{Bytes, BytesMut};
    use wire_codec::{ByteWriter, TextInspect, WireDecode, WireEncode, WireInspect};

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
    fn data_and_key_material_do_not_share_the_same_kk_meaning() {
        use wire_codec::{InspectLabel, NodeStatus, ValueKey, ValueStatus};

        let mut data = [0; 16];
        data[4] = 0b1101_1000; // Solo, KK=11.
        let report = DataPacketHeader::inspect_slice(&data);
        let header = report.parsed.unwrap();
        assert_eq!(header.encryption, KeySpec::InvalidOrBoth);
        assert_eq!(
            report
                .tree
                .find_by_path("flags_and_seq.position")
                .unwrap()
                .value_info(),
            PacketPosition::Solo.value_info()
        );
        let kk = report
            .tree
            .find_by_path("flags_and_seq.encryption")
            .unwrap()
            .value_info()
            .unwrap();
        assert_eq!(kk.key, ValueKey::Exact(3));
        assert_eq!(kk.status, ValueStatus::Forbidden);

        // Two 16-byte keys plus the wrapping overhead and salt.
        let mut km = [0; 72];
        km[..16].copy_from_slice(&[0x12, 0x20, 0x29, 3, 0, 0, 0, 0, 2, 0, 2, 0, 0, 0, 4, 4]);
        let report = KmMessage::inspect_slice(&km);
        let message = report.parsed.unwrap();
        assert_eq!(message.key_spec, header.encryption);
        let info = |path| {
            report
                .tree
                .find_by_path(path)
                .unwrap()
                .value_info()
                .unwrap()
        };
        assert_eq!(info("key_spec_bits.key_spec").label, "Both");
        assert_eq!(info("key_spec_bits.key_spec").status, ValueStatus::Assigned);
        assert_eq!(info("klen_div4").key, ValueKey::Exact(4));
        let key_len = report.tree.find_by_path("key_len").unwrap();
        assert_eq!(key_len.coding, wire_codec::BitCoding::Computed);
        assert_eq!(key_len.role(), wire_codec::FieldRole::Stored);
        assert_eq!(key_len.span.wire_bits(), 0);
        assert_eq!(info("key_len").key, ValueKey::Exact(16));
        assert_eq!(
            message.key_len.value_info().unwrap().key,
            ValueKey::Exact(16)
        );
        assert_eq!(info("cipher"), KmCipher::AesCtr.value_info().unwrap());
        assert_eq!(info("se").label, "MPEG-TS/SRT");
        assert_eq!(info("keki").label, "Default");

        let short = KmMessage::inspect_slice(&km[..15]);
        assert!(short.parsed.is_err());
        assert!(short.tree.find_by_path("key_len").is_none());
        km[3] = 0;
        let no_keys = KmMessage::inspect_slice(&km);
        assert!(no_keys.parsed.is_err());
        let kk = no_keys.tree.find_by_path("key_spec_bits.key_spec").unwrap();
        assert_eq!(kk.value_info().unwrap().status, ValueStatus::Forbidden);
        assert_eq!(kk.status, NodeStatus::Invalid);
        km[3] = 3;
        km[0] = 0x17;
        let bad = KmMessage::inspect_slice(&km);
        assert!(bad.parsed.is_err());
        let pt = bad.tree.find_by_path("header_bits.packet_type").unwrap();
        assert_eq!(pt.status, NodeStatus::Invalid);
        assert_eq!(pt.value_info().unwrap().status, ValueStatus::Reserved);
    }

    #[test]
    fn handshake_and_key_management_codes_retain_their_own_sources() {
        use wire_codec::{InspectLabel, InspectValues, NodeStatus, ValueStatus};

        let mut bytes = [0; 52];
        bytes[3] = 5;
        bytes[5] = 2;
        bytes[7] = 4; // CONFIG.
        bytes[20..24].copy_from_slice(&0xffff_ffffu32.to_be_bytes());
        bytes[49] = 8; // GROUP, reserved in draft-01.
        let report = HandshakeCif::inspect_slice(&bytes);
        assert!(matches!(
            report.parsed.unwrap().extensions[0],
            HsExtension::Group(_)
        ));
        assert_eq!(
            report
                .tree
                .find_by_path("encryption_field")
                .unwrap()
                .value_info()
                .unwrap()
                .label,
            "AES-128"
        );
        let ty = report.tree.find_by_path("extensions[0].ext_type").unwrap();
        assert_eq!(ty.value_info().unwrap().status, ValueStatus::Reserved);
        let types = ty.desc.semantics.values.unwrap();
        assert_eq!(types.entries().len(), 8);
        assert_eq!(types.lookup(5).unwrap().label, "SRT_CMD_SID");
        assert!(types.lookup(9).is_none());
        let short = HandshakeCif::inspect_slice(&bytes[..49]);
        assert!(short.parsed.is_err());
        let ty = short.tree.find_by_path("extensions[0].ext_type").unwrap();
        assert_eq!(ty.status, NodeStatus::Truncated);
        assert!(ty.value_info().is_none());
        let versions = HandshakeCif::F
            .version
            .descriptor()
            .semantics
            .values
            .unwrap();
        assert_eq!(versions.lookup(4).unwrap().label, "HSv4");
        assert_eq!(versions.lookup(6).unwrap().status, ValueStatus::Reserved);
        assert!(versions.lookup(3).is_none());
        assert_eq!(
            KmCipher::TABLE.lookup(2).unwrap().refs[0].clause,
            Some("3.2.2")
        );
        for row in [KmCipher::AesGcm.value_info(), KmAuth::AesGcm.value_info()] {
            let row = row.unwrap();
            assert_eq!(row.status, ValueStatus::Private);
            assert!(row.refs.is_empty());
        }
    }

    #[test]
    fn libsrt_kmrsp_state_words_match_control_and_handshake_packets() {
        use wire_codec::{BitCoding, BitHit, InspectLabel, SyntaxValue, ValueStatus};

        // libsrt 1.5.4 on little-endian hosts. The control and HSv5 extension
        // headers are network order, but the status bytes survive both swaps.
        let mut control = [0; SRT_HEADER_LEN + 4];
        control[..4].copy_from_slice(&[0xff, 0xff, 0, 4]);
        let mut handshake = [0; SRT_HEADER_LEN + HS_BASE_CIF_LEN + 8];
        handshake[0] = 0x80;
        handshake[19] = 5;
        handshake[23] = 2;
        handshake[36..40].fill(0xff);
        handshake[64..68].copy_from_slice(&[0, 4, 0, 1]);
        for (word, expected, label) in [
            ([0, 0, 0, 0], KmErrorCode::Unsecured, Some("Unsecured")),
            ([3, 0, 0, 0], KmErrorCode::NoSecret, Some("NoSecret")),
            ([4, 0, 0, 0], KmErrorCode::BadSecret, Some("BadSecret")),
            (
                [5, 0, 0, 0],
                KmErrorCode::BadCryptoMode,
                Some("BadCryptoMode"),
            ),
            ([1, 0, 0, 0], KmErrorCode::Unknown(1), None),
            ([2, 0, 0, 0], KmErrorCode::Unknown(2), None),
            ([0, 0, 0, 3], KmErrorCode::Unknown(0x0300_0000), None),
            (
                [0x78, 0x56, 0x34, 0x12],
                KmErrorCode::Unknown(0x1234_5678),
                None,
            ),
        ] {
            let payload = KmPayload::Error(expected);
            assert_eq!(KmPayload::decode_exact(&word[..]).unwrap(), payload);
            assert_eq!(payload.encode_to_bytes().unwrap().as_ref(), word);
            control[16..].copy_from_slice(&word);
            handshake[68..].copy_from_slice(&word);
            for (bytes, path) in [
                (&control[..], "control.cif.km_rsp.error.error_code"),
                (
                    &handshake[..],
                    "control.cif.handshake.extensions[0].ext_body.km_rsp.error.error_code",
                ),
            ] {
                let report = SrtPacket::inspect_slice(bytes);
                let packet = report.parsed.unwrap();
                assert_eq!(SrtPacket::decode_exact(bytes).unwrap(), packet);
                assert_eq!(packet.encode_to_bytes().unwrap().as_ref(), bytes);
                let SrtPacket::Control(ctrl) = packet else {
                    panic!()
                };
                match ctrl.cif {
                    SrtControlCif::KmRsp(km) => assert_eq!(km, payload),
                    SrtControlCif::Handshake(hs) => assert_eq!(hs.km_rsp(), Some(&payload)),
                    _ => panic!("expected KMRSP"),
                }
                let node = report.tree.find_by_path(path).unwrap();
                assert_eq!(node.coding, BitCoding::BytesLe(4));
                assert_eq!(node.span.byte_range(), bytes.len() - 4..bytes.len());
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
                assert_eq!(
                    node.value,
                    SyntaxValue::UInt(u32::from_le_bytes(word).into())
                );
                assert_eq!(node.value_info(), expected.value_info());
                assert_eq!(node.value_info().map(|v| v.label), label);
                if let Some(info) = node.value_info() {
                    assert_eq!(info.status, ValueStatus::Private);
                }
                let sources = node.semantics().refs().map(|r| r.spec).collect::<Vec<_>>();
                assert!(!sources.is_empty());
                assert!(sources.iter().all(|s| **s == media_standards::LIBSRT_1_5_4));
            }
        }
        for bytes in [&control[..], &handshake[..]] {
            for n in 1..=3 {
                let short = &bytes[..bytes.len() - n];
                let report = SrtPacket::inspect_slice(short);
                assert!(report.parsed.is_err());
                assert!(SrtPacket::decode_exact(short).is_err());
                assert!(
                    report
                        .tree
                        .nodes
                        .iter()
                        .all(|node| node.name() != "error_code")
                );
            }
        }
    }

    #[test]
    fn access_control_distinguishes_standard_values_from_implementation_support() {
        use wire_codec::{InspectLabel, ValueKey, ValueStatus};

        let report = SrtStreamId::inspect_text("#!::r=live/one,m=publish,t=stream");
        let sid = report.parsed.unwrap();
        let key = report.tree.find_by_path("parameter[1].key").unwrap();
        assert_eq!(key.value_info().unwrap().key, ValueKey::Text("m"));
        let keys = key.desc.semantics.values.unwrap();
        for letter in ('A'..='Z').chain('a'..='z') {
            let status = if "hmrstu".contains(letter) {
                ValueStatus::Assigned
            } else {
                ValueStatus::Reserved
            };
            assert_eq!(
                keys.lookup_text(&letter.to_string()).unwrap().status,
                status
            );
        }
        let ext = SrtStreamId::inspect_text("#!::r=live/one,x=PRIVATE,vendor_x=PRIVATE");
        assert_eq!(ext.parsed.unwrap().extensions.len(), 2);
        let reserved = ext.tree.find_by_path("parameter[1].key").unwrap();
        let private = ext.tree.find_by_path("parameter[2].key").unwrap();
        assert_eq!(reserved.value_info().unwrap().status, ValueStatus::Reserved);
        assert!(private.value_info().is_none());
        assert!(!format!("{:?}", ext.tree).contains("PRIVATE"));
        let mode = report.tree.find_by_path("parameter[1].mode").unwrap();
        assert_eq!(mode.value_info(), sid.mode.value_info());
        assert_eq!(mode.value_info().unwrap().key, ValueKey::Text("publish"));
        for (token, label) in [
            ("file", Some("File")),
            ("auth", Some("Authorization")),
            ("other", None),
        ] {
            let input = format!("#!::r=live/one,t={token}");
            let report = SrtStreamId::inspect_text(&input);
            assert!(matches!(
                report.parsed,
                Err(SrtFormatError::UnsupportedStreamIdType)
            ));
            let kind = report.tree.find_by_path("parameter[1].stream").unwrap();
            assert_eq!(kind.value_info().map(|v| v.label), label);
        }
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
        let attachment = report
            .tree
            .attachments
            .iter()
            .find(|a| a.label == "redacted_stream_id")
            .unwrap();
        let token = attachment
            .tree
            .find_by_path("srt_stream_id.parameter[2].session_id")
            .unwrap();
        assert_eq!(&sid_text[token.span.byte_range()], "PRIVATE_TOKEN");
        assert!(
            attachment.bytes[token.span.byte_range()]
                .iter()
                .all(|b| *b == b'*')
        );
        let debug_tree = format!("{:?}", report.tree);
        assert!(!debug_tree.contains("PRIVATE_TOKEN"));
        assert!(!debug_tree.contains("aabb"));
    }

    // Draft §3.2.10 Fig. 19, filesystem error 4000, followed by libsrt's optional zero word.
    const PEER_ERROR_PADDED: [u8; 20] = [
        0x80, 0x08, 0, 0, 0, 0, 0x0f, 0xa0, 0x01, 0x02, 0x03, 0x04, 0x11, 0x22, 0x33, 0x44, 0, 0,
        0, 0,
    ];

    #[test]
    fn peer_error_code_is_in_the_header_with_or_without_padding() {
        use wire_codec::{BitHit, BitPos, SyntaxValue};

        for (len, padding) in [
            (16, PeerErrorPadding::Absent),
            (20, PeerErrorPadding::ZeroWord),
        ] {
            let bytes = &PEER_ERROR_PADDED[..len];
            let packet = SrtPacket::decode_exact(bytes).unwrap();
            let report = SrtPacket::inspect_slice(bytes);
            assert_eq!(report.parsed.unwrap(), packet);
            let SrtPacket::Control(control) = &packet else {
                panic!("expected PEERERROR");
            };
            assert_eq!(control.header.control_type, ControlType::PeerError);
            assert_eq!(control.peer_error_code(), Some(4000));
            assert_eq!(control.header.timestamp_us, 0x0102_0304);
            assert_eq!(control.header.dst_socket_id, 0x1122_3344);
            assert_eq!(control.cif, SrtControlCif::PeerError(padding));
            assert_eq!(packet.encode_to_bytes().unwrap().as_ref(), bytes);

            let tree = &report.tree;
            assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
            let code = tree
                .find_by_path("control.header.type_specific_info")
                .unwrap();
            assert_eq!(code.value, SyntaxValue::UInt(4000));
            assert_eq!(code.span.byte_range(), 4..8);
            assert_eq!(code.span.effective_bits, 32);
            assert_eq!(tree.node_at_bit(BitPos::new(7, 7)), BitHit::Node(code.id));
            assert!(
                tree.find_by_path("control.cif.peer_error.error_code")
                    .is_none()
            );
            let pad = tree.find_by_path("control.cif.peer_error.reserved_cif");
            if padding == PeerErrorPadding::ZeroWord {
                let pad = pad.unwrap();
                assert_eq!(pad.value, SyntaxValue::UInt(0));
                assert_eq!(pad.span.byte_range(), 16..20);
                assert_eq!(tree.node_at_bit(pad.span.start), BitHit::Node(pad.id));
            } else {
                assert!(pad.is_none());
            }
        }
    }

    #[test]
    fn peer_error_rejects_partial_headers_and_invalid_padding() {
        use wire_codec::{NodeStatus, SyntaxValue};

        for len in (0..16).chain(17..20) {
            let bytes = &PEER_ERROR_PADDED[..len];
            let report = SrtPacket::inspect_slice(bytes);
            assert!(SrtPacket::decode_exact(bytes).unwrap_err().is_truncated());
            assert!(report.parsed.unwrap_err().is_truncated());
            if (4..8).contains(&len) || len > 16 {
                let (path, start) = if len < 8 {
                    ("control.header.type_specific_info", 4)
                } else {
                    ("control.cif.peer_error.reserved_cif", 16)
                };
                let node = report.tree.find_by_path(path).unwrap();
                assert_eq!(node.status, NodeStatus::Truncated);
                assert_eq!(node.span.byte_range(), start..len);
            }
        }

        let mut nonzero = PEER_ERROR_PADDED;
        nonzero[19] = 1;
        let report = SrtPacket::inspect_slice(&nonzero);
        let pad = report
            .tree
            .find_by_path("control.cif.peer_error.reserved_cif")
            .unwrap();
        assert_eq!(pad.status, NodeStatus::Invalid);
        assert_eq!(pad.value, SyntaxValue::UInt(1));
        assert_eq!(pad.span.byte_range(), 16..20);
        let mut overlong = PEER_ERROR_PADDED.to_vec();
        overlong.push(0);
        for bytes in [&nonzero[..], &overlong[..]] {
            for result in [
                SrtPacket::decode_exact(bytes),
                SrtPacket::inspect_slice(bytes).parsed,
            ] {
                assert!(matches!(result, Err(SrtFormatError::InvalidControl(_))));
            }
        }
    }

    #[test]
    fn peer_error_cannot_be_confused_with_an_ackack_header_word() {
        let mut bytes = PEER_ERROR_PADDED;
        bytes[1] = 0x06;
        let SrtPacket::Control(mut packet) = SrtPacket::decode_exact(&bytes[..]).unwrap() else {
            panic!("expected ACKACK");
        };
        assert_eq!(packet.header.type_specific_info, 4000);
        assert_eq!(packet.peer_error_code(), None);
        assert_eq!(packet.encode_to_bytes().unwrap().as_ref(), &bytes);

        for (control_type, cif) in [
            (
                ControlType::AckAck,
                SrtControlCif::PeerError(PeerErrorPadding::Absent),
            ),
            (ControlType::PeerError, SrtControlCif::AckAck),
            (ControlType::Unknown(8), SrtControlCif::Raw(Bytes::new())),
        ] {
            packet.header.control_type = control_type;
            packet.cif = cif;
            assert_eq!(packet.peer_error_code(), None);
            let mut out = BytesMut::from(&[0xaa][..]);
            assert!(packet.encode(&mut ByteWriter::new(&mut out)).is_err());
            assert_eq!(&out[..], &[0xaa]);
        }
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
    fn streamid_tree_pins_duplicate_keys_and_redacts_sensitive_tokens() {
        let text = "  #!::r=/live/cam,m=publish,s=PRIVATE,x=OPAQUE  ";
        let report = SrtStreamId::inspect_text(text);
        let sid = report.parsed.unwrap();
        assert_eq!(sid, SrtStreamId::parse(text).unwrap());
        assert_eq!(sid.extensions[0].value(), "OPAQUE");
        assert_eq!(
            SrtStreamId::parse(&sid.format_access_control()).unwrap(),
            sid
        );
        let token = report
            .tree
            .find_by_path("srt_stream_id.parameter[2].session_id")
            .unwrap();
        assert_eq!(&text[token.span.byte_range()], "PRIVATE");
        assert_eq!(
            report.tree.node_at_bit(token.span.start),
            wire_codec::BitHit::Node(token.id)
        );
        let debug = format!("{:?}", report.tree);
        assert!(!debug.contains("PRIVATE") && !debug.contains("OPAQUE"));
        let text = "#!::r=a/b,r=c/d";
        let duplicate = SrtStreamId::inspect_text(text);
        assert!(matches!(
            duplicate.parsed,
            Err(SrtFormatError::DuplicateStreamIdKey)
        ));
        let key = duplicate
            .tree
            .find_by_path("srt_stream_id.parameter[1].key")
            .unwrap();
        assert_eq!(key.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(key.span.byte_range(), 10..11);
        for end in 0..=text.len() {
            assert_eq!(
                SrtStreamId::parse(&text[..end]).ok(),
                SrtStreamId::inspect_text(&text[..end]).parsed.ok()
            );
        }
    }

    #[test]
    fn streamid_formatter_omits_the_default_mode_only_when_it_would_overflow() {
        let prefix = "#!::r=live/cam,u=viewer,s=token,h=edge,x=直播,trace=";
        let explicit_limit = MAX_STREAM_ID_BYTES - ",m=request".len();
        for len in [explicit_limit, explicit_limit + 1, MAX_STREAM_ID_BYTES] {
            let raw = format!("{prefix}{}", "a".repeat(len - prefix.len()));
            let sid = SrtStreamId::parse(&raw).unwrap();
            assert_eq!(sid.mode, SrtStreamMode::Request);
            let formatted = sid.format_access_control();
            assert!(formatted.len() <= MAX_STREAM_ID_BYTES);
            assert_eq!(formatted.contains(",m=request"), len == explicit_limit);
            assert_eq!(SrtStreamId::parse(&formatted).unwrap(), sid);
            assert_eq!(SrtStreamId::inspect_text(&formatted).parsed.unwrap(), sid);

            let extension = HsExtension::StreamId(RedactedStreamId(formatted));
            let mut bytes = BytesMut::new();
            extension.encode(&mut ByteWriter::new(&mut bytes)).unwrap();
            let mut reader = wire_codec::ByteReader::new(bytes.freeze());
            assert_eq!(HsExtension::decode_wire(&mut reader).unwrap(), extension);
        }
    }

    #[test]
    fn streamid_explicit_modes_and_plain_paths_obey_the_same_byte_limit() {
        for mode in ["request", "publish", "bidirectional"] {
            let prefix = format!("#!::r=live/cam,m={mode},x=");
            let raw = format!("{prefix}{}", "x".repeat(MAX_STREAM_ID_BYTES - prefix.len()));
            assert_eq!(
                SrtStreamId::parse(&raw).unwrap().format_access_control(),
                raw
            );
            let long = format!("{raw}x");
            for result in [
                SrtStreamId::parse(&long),
                SrtStreamId::inspect_text(&long).parsed,
            ] {
                assert!(matches!(
                    result,
                    Err(SrtFormatError::StreamIdTooLong { len, limit })
                        if len == long.len() && limit == MAX_STREAM_ID_BYTES
                ));
            }
            let mut bytes = BytesMut::new();
            let extension = HsExtension::StreamId(RedactedStreamId(long));
            assert!(matches!(
                extension.encode(&mut ByteWriter::new(&mut bytes)),
                Err(SrtFormatError::StreamIdTooLong { .. })
            ));
            assert!(bytes.is_empty());
        }

        for plain in [
            "a".repeat(MAX_STREAM_ID_BYTES),
            "live/cam,x=private".to_owned(),
            "/#!::live/cam,x=private".to_owned(),
            "/ live/cam,x=private".to_owned(),
        ] {
            let sid = SrtStreamId::parse(&plain).unwrap();
            assert_eq!(sid.format_access_control(), plain);
            assert_eq!(
                SrtStreamId::parse(&sid.format_access_control()).unwrap(),
                sid
            );
        }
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
        assert!(matches!(
            SrtStreamId::parse("#!::r=a/b,u="),
            Err(SrtFormatError::InvalidStreamId(_))
        ));
        assert!(matches!(
            SrtStreamId::parse("#!::r=a/b,s="),
            Err(SrtFormatError::InvalidStreamId(_))
        ));
        assert!(matches!(
            SrtStreamId::parse("#!::r=a/b,h="),
            Err(SrtFormatError::InvalidStreamId(_))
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
            extra_words: Vec::new(),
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
    fn control_types_use_the_fifteen_bit_code_and_keep_unassigned_values() {
        use wire_codec::{InspectLabel, InspectValues, ValueKey};

        assert_eq!(ControlType::TABLE.entries().len(), 10);
        for code in (0u16..=9).chain([0x7ffe, 0x7fff]) {
            let mut bytes = [0u8; SRT_HEADER_LEN];
            bytes[..2].copy_from_slice(&(0x8000 | code).to_be_bytes());
            let plain = ControlPacketHeader::decode_exact(&bytes[..]).unwrap();
            let report = ControlPacketHeader::inspect_slice(&bytes);
            assert_eq!(report.parsed.unwrap(), plain);
            assert_eq!(plain.encode_to_array(), bytes);
            let node = report.tree.find_by_path("control_type").unwrap();
            assert_eq!(node.span.start.to_wire_bits(), 1);
            assert_eq!(node.span.end.to_wire_bits(), 16);
            assert_eq!(node.value_info(), plain.control_type.value_info());
            if matches!(code, 9 | 0x7ffe) {
                assert_eq!(plain.control_type, ControlType::Unknown(code));
                assert!(node.value_info().is_none());
            } else {
                assert_eq!(node.value_info().unwrap().key, ValueKey::Exact(code.into()));
                if code == 4 {
                    assert_eq!(
                        node.value_info().unwrap().status,
                        wire_codec::ValueStatus::Reserved
                    );
                }
            }
        }
        let short = ControlPacketHeader::inspect_slice(&[0x80]);
        assert!(short.parsed.is_err());
        assert!(
            short
                .tree
                .nodes
                .iter()
                .all(|node| node.value_info().is_none())
        );
    }

    #[test]
    fn handshake_phases_and_rejections_resolve_only_their_draft_rows() {
        use wire_codec::{
            BitHit, InspectLabel, InspectValues, RefOrigin, RefRole, ValueKey, ValueStatus,
        };

        let table = HandshakeType::TABLE;
        assert_eq!(table.entries().len(), 21);
        for (raw, label, clause) in [
            (0_u32, "WAVEHAND", "Table 4"),
            (1, "INDUCTION", "Table 4"),
            (0xffff_fffd, "DONE", "Table 4"),
            (0xffff_fffe, "AGREEMENT", "Table 4"),
            (0xffff_ffff, "CONCLUSION", "Table 4"),
            (1000, "REJ_UNKNOWN", "Table 7"),
            (1009, "REJ_RDVCOOKIE", "Table 7"),
            (1015, "REJ_GROUP", "Table 7"),
        ] {
            let mut bytes = [0u8; 48];
            bytes[3] = 5;
            bytes[20..24].copy_from_slice(&raw.to_be_bytes());
            let plain = HandshakeCif::decode_exact(&bytes[..]).unwrap();
            let report = HandshakeCif::inspect_slice(&bytes);
            assert_eq!(report.parsed.unwrap(), plain);
            let mut output = BytesMut::new();
            plain.encode(&mut ByteWriter::new(&mut output)).unwrap();
            assert_eq!(&output[..], &bytes);

            let node = report.tree.find_by_path("handshake_type").unwrap();
            assert_eq!(node.span.byte_range(), 20..24);
            assert_eq!(node.span.effective_bits, 32);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            let row = node.value_info().unwrap();
            assert_eq!(row.key, ValueKey::Exact(raw.into()));
            assert_eq!(row.label, label);
            assert_eq!(row.status, ValueStatus::Assigned);
            assert_eq!(Some(row), plain.handshake_type.value_info());
            assert_eq!(row.refs.len(), 1);
            assert!(
                node.semantics()
                    .sources()
                    .any(|(origin, source)| origin == RefOrigin::Value
                        && *source
                            == media_standards::SRT_DRAFT_01
                                .reference(RefRole::ValueTable, Some(clause)))
            );
        }
        for code in 1000..=1015 {
            let reason = SrtRejectReason::from_wire(code);
            assert_eq!(reason.to_wire(), code);
            assert_eq!(
                HandshakeType::from_wire(code),
                HandshakeType::Rejection(reason)
            );
            let row = reason.value_info().unwrap();
            assert_eq!(Some(row), table.lookup(code.into()));
            assert!(row.summary.is_some());
            assert_eq!(row.refs[0].clause, Some("Table 7"));
        }
    }

    #[test]
    fn handshake_extensions_and_incomplete_codes_have_no_draft_meaning() {
        use HandshakeType::{Rejection, Unknown};
        use wire_codec::{InspectLabel, NodeStatus};
        for (raw, expected) in [
            (999_u32, Unknown(999)),
            (1016, Rejection(SrtRejectReason::Timeout)),
            (1017, Rejection(SrtRejectReason::Crypto)),
            (1018, Rejection(SrtRejectReason::Custom(1018))),
            (0x7fff_ffff, Rejection(SrtRejectReason::Custom(0x7fff_ffff))),
            (0x8000_0000, Unknown(0x8000_0000)),
            (0xffff_fffc, Unknown(0xffff_fffc)),
        ] {
            let mut bytes = [0u8; 48];
            bytes[3] = 5;
            bytes[20..24].copy_from_slice(&raw.to_be_bytes());
            let report = HandshakeCif::inspect_slice(&bytes);
            let parsed = HandshakeCif::decode_exact(&bytes[..]).unwrap();
            assert_eq!(report.parsed.unwrap(), parsed);
            assert_eq!(parsed.handshake_type, expected);
            assert_eq!(expected.to_wire(), raw);
            assert!(expected.value_info().is_none());
            let node = report.tree.find_by_path("handshake_type").unwrap();
            assert_eq!(node.status, NodeStatus::Ok);
            assert!(node.value_info().is_none());
        }
        assert!(SrtRejectReason::Custom(1000).value_info().is_none());
        assert!(Unknown(1).value_info().is_none());
        for len in 20..24 {
            let bytes = &[0; 24][..len];
            let report = HandshakeCif::inspect_slice(bytes);
            assert!(
                HandshakeCif::decode_exact(bytes)
                    .unwrap_err()
                    .is_truncated()
            );
            assert!(report.parsed.unwrap_err().is_truncated());
            let node = report.tree.find_by_path("handshake_type").unwrap();
            assert_eq!(node.status, NodeStatus::Truncated);
            assert_eq!(node.span.byte_range(), 20..len);
            assert!(node.value_info().is_none());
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

    #[test]
    fn ack_variants_nak_dropreq_validation_and_km_control_redaction() {
        // 16B Small ACK
        let small = AckCif::small(SeqNumber::new(7).unwrap(), 5000, 800, 1024);
        let mut buf = BytesMut::new();
        small.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let small_bytes = buf.freeze();
        assert_eq!(small_bytes.len(), 16);
        let rep = AckCif::inspect_bytes(small_bytes);
        assert_eq!(rep.parsed.unwrap(), small);
        assert_eq!(
            rep.tree
                .find_by_path("last_ack_bits.last_ack_seq")
                .unwrap()
                .span
                .start
                .to_wire_bits(),
            1
        );

        // 24B Full ACK (no recv_rate_bps)
        let ack24 = AckCif {
            last_ack_seq: SeqNumber::new(8).unwrap(),
            rtt_us: Some(1000),
            rtt_var_us: Some(200),
            avail_buf_pkts: Some(500),
            pkt_recv_rate_pps: Some(100),
            est_link_cap_pps: Some(2000),
            recv_rate_bps: None,
            extra_words: Vec::new(),
        };
        let mut buf = BytesMut::new();
        ack24.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        assert_eq!(buf.len(), 24);
        assert_eq!(AckCif::decode_exact(buf.freeze()).unwrap(), ack24);

        // 32B Extended ACK
        let ack32 = AckCif {
            recv_rate_bps: Some(100_000),
            extra_words: vec![0x1122_3344],
            ..ack24
        };
        let mut buf = BytesMut::new();
        ack32.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        assert_eq!(buf.len(), 32);
        let rep = AckCif::inspect_bytes(buf.freeze());
        assert_eq!(rep.parsed.unwrap(), ack32);
        assert_eq!(
            rep.tree
                .find_by_path("extra_word[0]")
                .unwrap()
                .span
                .byte_range(),
            28..32
        );

        // Reject invalid 20B ACK and MSB=1 ACK seq.
        assert!(AckCif::decode_exact(Bytes::from(vec![0u8; 20])).is_err());
        let mut bad_ack = vec![0x80, 0, 0, 1];
        bad_ack.extend_from_slice(&[0u8; 12]);
        assert!(AckCif::decode_exact(Bytes::from(bad_ack)).is_err());

        // NAK rejects second word with MSB=1 and reversed range.
        let bad_nak_msb = Bytes::from_static(&[0x80, 0, 0, 10, 0x80, 0, 0, 12]);
        assert!(matches!(
            NakCif::decode_exact(bad_nak_msb),
            Err(SrtFormatError::InvalidControl(_))
        ));
        let bad_nak_dir = Bytes::from_static(&[0x80, 0, 0, 20, 0x00, 0, 0, 10]);
        assert!(matches!(
            NakCif::decode_exact(bad_nak_dir),
            Err(SrtFormatError::InvalidControl(_))
        ));

        // DROPREQ rejects MSB=1 and reversed range.
        assert!(
            DropReqCif::decode_exact(Bytes::from_static(&[0x80, 0, 0, 1, 0, 0, 0, 2])).is_err()
        );
        assert!(DropReqCif::decode_exact(Bytes::from_static(&[0, 0, 0, 10, 0, 0, 0, 5])).is_err());

        // Post-handshake KMREQ/KMRSP control packet decodes as typed KmReq/KmRsp with redaction.
        let km_msg = KmMessage {
            sign: KM_SIGNATURE,
            key_spec: KeySpec::Odd,
            keki: 0,
            cipher: KmCipher::AesCtr,
            auth: KmAuth::None,
            key_len: KmKeyLen::Aes128,
            salt: RedactedSalt([0xCD; 16]),
            wrapped_keys: RedactedWrappedKeys(Bytes::from(vec![0xEF; 24])),
        };
        for (subtype, is_req) in [(3u16, true), (4u16, false)] {
            let pkt = SrtPacket::Control(SrtControlPacket {
                header: ControlPacketHeader {
                    control_type: ControlType::UserDefined,
                    subtype,
                    type_specific_info: 0,
                    timestamp_us: 42,
                    dst_socket_id: 9,
                },
                cif: if is_req {
                    SrtControlCif::KmReq(KmPayload::Message(km_msg.clone()))
                } else {
                    SrtControlCif::KmRsp(KmPayload::Message(km_msg.clone()))
                },
            });
            let mut buf = BytesMut::new();
            pkt.encode(&mut ByteWriter::new(&mut buf)).unwrap();
            let rep = SrtPacket::inspect_bytes(buf.freeze());
            assert_eq!(rep.parsed.unwrap(), pkt);
            let dbg = format!("{:?}", rep.tree);
            assert!(!dbg.contains("cdcd"));
            assert!(!dbg.contains("efef"));
        }

        // Duplicate extension block and trailing non-extension bytes rejected in HandshakeCif.
        let dup_hs = HandshakeCif {
            version: 5,
            encryption_field: 0,
            extension_field: hs_ext_flags::HSREQ,
            initial_packet_seq: 1,
            max_transmission_unit: 1500,
            max_flow_window_size: 8192,
            handshake_type: HandshakeType::Conclusion,
            srt_socket_id: 1,
            syn_cookie: 2,
            peer_ip_raw: encode_hs_peer_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            extensions: vec![
                HsExtension::HsReq(HsV5Capabilities {
                    srt_version: 0x0001_0500,
                    srt_flags: srt_flags::DEFAULT_LIVE,
                    recv_tsbpd_delay_ms: 120,
                    send_tsbpd_delay_ms: 120,
                }),
                HsExtension::HsReq(HsV5Capabilities {
                    srt_version: 0x0001_0500,
                    srt_flags: srt_flags::DEFAULT_LIVE,
                    recv_tsbpd_delay_ms: 120,
                    send_tsbpd_delay_ms: 120,
                }),
            ],
        };
        let mut buf = BytesMut::new();
        dup_hs.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        assert!(matches!(
            HandshakeCif::decode_exact(buf.freeze()),
            Err(SrtFormatError::InvalidExtension {
                detail: "duplicate extension block",
                ..
            })
        ));

        let mut trailing_ind = vec![0u8; HS_BASE_CIF_LEN + 4];
        trailing_ind[3] = 5; // version 5
        trailing_ind[6] = 0x4A;
        trailing_ind[7] = 0x17; // induction magic
        trailing_ind[27] = 1; // HandshakeType::Induction
        assert!(matches!(
            HandshakeCif::decode_exact(Bytes::from(trailing_ind)),
            Err(SrtFormatError::InvalidHandshake(_))
        ));
    }
}
