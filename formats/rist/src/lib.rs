//! Pure Sans-I/O RIST (VSF TR-06-1 / TR-06-2) wire syntax and `WireInspect`.

pub mod errors;
pub mod gre;
pub mod rtcp_app;
pub mod ssrc;

pub use errors::{RistFormatError, RistFormatResult};
pub use gre::{
    DEFAULT_KEEPALIVE_BODY, GRE_PROTO_IPV4, GRE_PROTO_KEEPALIVE, GRE_PROTO_REDUCED_OVERHEAD,
    GRE_PROTO_VSF, GrePacket, RistVersion,
};
pub use rtcp_app::{
    MAX_RIST_NACK_RANGES, RIST_APP_NAME, RIST_APP_SUBTYPE_ECHO_REQUEST,
    RIST_APP_SUBTYPE_ECHO_RESPONSE, RIST_APP_SUBTYPE_RANGE_NACK, RIST_ECHO_PAYLOAD_LEN,
    RTCP_PT_APP, RistRangeNack, RistSeqRange,
};
pub use ssrc::{is_retransmitted_ssrc, original_ssrc, retransmit_ssrc};

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use wire_codec::{ByteWriter, WireDecode, WireEncode, WireInspect};

    use super::*;

    #[test]
    fn gre_reduced_overhead_roundtrip_and_inspect() {
        let pkt = GrePacket::reduced_overhead(5000, 1968, &[0x80, 0x21, 0x00, 0x01]);
        let mut buf = BytesMut::new();
        pkt.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let bytes = buf.freeze();
        assert_eq!(GrePacket::decode_exact(bytes.clone()).unwrap(), pkt);
        let (src, dst, body) = pkt.split_reduced_overhead().unwrap();
        assert_eq!((src, dst), (5000, 1968));
        assert_eq!(&body[..], &[0x80, 0x21, 0x00, 0x01]);

        let report = GrePacket::inspect_bytes(bytes);
        assert_eq!(report.parsed.unwrap(), pkt);
        assert_eq!(
            report
                .tree
                .find_by_path("protocol_type")
                .unwrap()
                .span
                .byte_range(),
            2..4
        );
    }

    #[test]
    fn gre_optional_fields_and_invalid_version() {
        let pkt = GrePacket {
            h: false,
            rv: RistVersion::Tr2021,
            protocol_type: GRE_PROTO_KEEPALIVE,
            checksum: Some(0x1234),
            key: Some(0xDEAD_BEEF),
            sequence_number: Some(99),
            vsf_type: None,
            vsf_subtype: None,
            src_port: None,
            dst_port: None,
            payload: Bytes::from_static(&[1, 2, 3, 4]),
        };
        let mut buf = BytesMut::new();
        pkt.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let bytes = buf.freeze();
        assert_eq!(&bytes[..2], &[0xb0, 0x08]);
        assert_eq!(GrePacket::decode_exact(bytes.clone()).unwrap(), pkt);
        let report = GrePacket::inspect_bytes(bytes);
        assert_eq!(report.parsed.unwrap(), pkt);
        for name in ["has_checksum", "has_key", "has_seq"] {
            assert!(
                report
                    .tree
                    .find_by_path(&format!("flags_and_version.{name}"))
                    .is_some()
            );
        }

        let bad = Bytes::from_static(&[0x00, 0x01, 0x88, 0xB5]);
        assert!(matches!(
            GrePacket::decode_exact(bad),
            Err(RistFormatError::InvalidGre(_))
        ));
    }

    #[test]
    fn gre_vsf_keepalive_and_reduced_overhead_classification() {
        let legacy_red = GrePacket::reduced_overhead(5000, 1968, &[0x80, 0x21, 0x00, 0x01]);
        assert_eq!(legacy_red.protocol_type, 0x88B6);
        assert!(!legacy_red.is_keepalive());
        assert_eq!(
            legacy_red.split_reduced_overhead().unwrap().2.as_ref(),
            &[0x80, 0x21, 0x00, 0x01]
        );

        let vsf_red = GrePacket {
            h: false,
            rv: RistVersion::Tr2022,
            protocol_type: GRE_PROTO_VSF,
            checksum: None,
            key: None,
            sequence_number: None,
            vsf_type: Some(0),
            vsf_subtype: Some(0),
            src_port: Some(5000),
            dst_port: Some(1968),
            payload: Bytes::from_static(&[0x80, 0x21]),
        };
        assert!(!vsf_red.is_keepalive());
        let (src, dst, body) = vsf_red.split_reduced_overhead().unwrap();
        assert_eq!((src, dst), (5000, 1968));
        assert_eq!(body.as_ref(), &[0x80, 0x21]);
        let mut vsf_buf = BytesMut::new();
        vsf_red.encode(&mut ByteWriter::new(&mut vsf_buf)).unwrap();
        let vsf_bytes = vsf_buf.freeze();
        let vsf_rep = GrePacket::inspect_bytes(vsf_bytes);
        assert_eq!(vsf_rep.parsed.unwrap(), vsf_red);
        assert_eq!(
            vsf_rep
                .tree
                .find_by_path("reduced_overhead.src_port")
                .unwrap()
                .span
                .byte_range(),
            8..10
        );
        assert_eq!(
            vsf_rep
                .tree
                .find_by_path("payload")
                .unwrap()
                .span
                .byte_range(),
            12..14
        );

        let legacy_ka = GrePacket::keepalive(Bytes::from_static(DEFAULT_KEEPALIVE_BODY));
        assert_eq!(legacy_ka.protocol_type, 0x88B5);
        assert!(legacy_ka.is_keepalive());
        assert!(legacy_ka.split_reduced_overhead().is_none());

        let vsf_ka = GrePacket {
            h: false,
            rv: RistVersion::Tr2022,
            protocol_type: GRE_PROTO_VSF,
            checksum: None,
            key: None,
            sequence_number: None,
            vsf_type: Some(0),
            vsf_subtype: Some(0x8000),
            src_port: None,
            dst_port: None,
            payload: Bytes::from_static(&[0x02, 0x00]),
        };
        assert!(vsf_ka.is_keepalive());
        assert!(vsf_ka.split_reduced_overhead().is_none());
    }

    #[test]
    fn gre_rist_version_preserves_compatible_codes_and_the_raw_h_flag() {
        use wire_codec::{BitHit, BitPos, FieldRole, InspectLabel, SyntaxValue, ValueDomain};

        for (flags, expected) in [
            (0x00, RistVersion::Tr2020),
            (0x08, RistVersion::Tr2021),
            (0x10, RistVersion::Tr2022),
            (0x18, RistVersion::Compatible3),
            (0x20, RistVersion::Compatible4),
        ] {
            for h in [false, true] {
                let second = if h { flags | 0x40 } else { flags };
                let raw = [0, second, 0x88, 0xb5, 2, 0, 0, 0, 0, 0, 0x25, 0x20];
                let packet = GrePacket::decode_exact(&raw[..]).unwrap();
                let report = GrePacket::inspect_slice(&raw);
                assert_eq!(report.parsed.unwrap(), packet);
                assert_eq!((packet.h, packet.rv), (h, expected));
                let rv = report.tree.find_by_path("flags_and_version.rv").unwrap();
                assert_eq!(rv.value_info(), expected.value_info());
                assert_eq!(
                    rv.value_info().unwrap().label,
                    match expected {
                        RistVersion::Tr2020 => "TR-06-2:2020",
                        RistVersion::Tr2021 => "TR-06-2:2021",
                        RistVersion::Tr2022 => "TR-06-2:2022",
                        RistVersion::Compatible3 | RistVersion::Compatible4 => "Compatible",
                    }
                );
                let h_field = report.tree.find_by_path("flags_and_version.h").unwrap();
                assert_eq!(h_field.desc.semantics.domain, Some(ValueDomain::Flag));
                assert_contiguous(&report.tree, raw.len());
                for (field, start, end, value) in [
                    ("h", 9, 10, SyntaxValue::Bool(h)),
                    ("rv", 10, 13, SyntaxValue::UInt(u64::from(flags >> 3))),
                ] {
                    let path = format!("flags_and_version.{field}");
                    let node = report.tree.find_by_path(&path).unwrap();
                    assert_eq!(node.role(), FieldRole::Stored);
                    assert_eq!(node.value, value);
                    assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
                    assert_eq!(node.span.end, BitPos::from_total_bits(0, end));
                    for bit in start..end {
                        assert_eq!(
                            report.tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                            BitHit::Node(node.id)
                        );
                    }
                }
                if h {
                    assert!(packet.encode_to_bytes().is_err());
                } else {
                    assert_eq!(packet.encode_to_bytes().unwrap().as_ref(), &raw);
                }
            }
        }
    }

    #[test]
    fn gre_reports_unknown_rist_versions_on_rv_before_reading_the_protocol() {
        use wire_codec::{BitPos, ByteReader, NodeStatus, SyntaxValue};

        for (second, code) in [(0x28, 5), (0x30, 6), (0x38, 7)] {
            let raw = [
                0, second, 0xcc, 0xe0, 0, 0, 0x80, 0, 2, 0, 0, 0, 0, 0, 0x25, 0x20,
            ];
            let mut reader = ByteReader::from_slice(&raw);
            let err = GrePacket::decode(&mut reader).unwrap_err();
            assert_eq!(reader.into_inner(), &raw[2..]);
            let report = GrePacket::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
            let rv = report.tree.find_by_path("flags_and_version.rv").unwrap();
            assert_eq!(rv.value, SyntaxValue::UInt(code));
            assert_eq!(rv.status, NodeStatus::Invalid);
            let info = rv.value_info().unwrap();
            assert_eq!(info.label, "Incompatible");
            assert_eq!(info.status, wire_codec::ValueStatus::Unassigned);
            assert_eq!(rv.span.start, BitPos::new(1, 2));
            assert_eq!(rv.span.end, BitPos::new(1, 5));
            assert_eq!(report.tree.diagnostics[0].node_id, rv.id);
            assert_eq!(report.tree.diagnostics[0].span, rv.span);
            assert!(report.tree.find_by_path("protocol_type").is_none());
        }
    }

    #[test]
    fn gre_rist_transmission_rules_do_not_restrict_inspection() {
        // §5.2 restricts the sender's RV on 0xCCE0. Non-PSK receivers
        // ignore H under §5.1, but must never advertise it on transmission.
        for flags in [0, 0x08, 0x40, 0x48, 0x50] {
            let raw = [
                0, flags, 0xcc, 0xe0, 0, 0, 0x80, 0, 2, 0, 0, 0, 0, 0, 0x25, 0x20,
            ];
            let packet = GrePacket::decode_exact(&raw[..]).unwrap();
            assert_eq!(GrePacket::inspect_slice(&raw).parsed.unwrap(), packet);
            assert!(packet.is_keepalive());
            let mut out = BytesMut::from(&b"prefix"[..]);
            assert!(packet.encode(&mut ByteWriter::new(&mut out)).is_err());
            assert_eq!(out.as_ref(), b"prefix");
        }
    }

    #[test]
    fn gre_vsf_packet_class_requires_both_header_words() {
        use wire_codec::{BitHit, BitPos};

        // TR-06-2:2023 §5.2. RV=010, no optional GRE words. The same
        // payload follows every header so it cannot select the format.
        for (ty, sub, keepalive, reduced) in [
            (0u16, 0x8001u16, false, false),
            (0, 0x8002, false, false),
            (0, 0xffff, false, false),
            (1, 0x8000, false, false),
            (1, 0, false, false),
            (0, 1, false, false),
            (0, 0x7fff, false, false),
            (0, 0x8000, true, false),
            (0, 0, false, true),
        ] {
            let mut raw = [
                0, 0x10, 0xcc, 0xe0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0x25, 0x20,
            ];
            raw[4..6].copy_from_slice(&ty.to_be_bytes());
            raw[6..8].copy_from_slice(&sub.to_be_bytes());
            let packet = GrePacket::decode_exact(&raw[..]).unwrap();
            let report = GrePacket::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap(), packet);
            assert_contiguous(&report.tree, raw.len());
            assert_eq!((packet.vsf_type, packet.vsf_subtype), (Some(ty), Some(sub)));
            assert_eq!(packet.is_keepalive(), keepalive, "{ty:#06x}/{sub:#06x}");
            assert_eq!(packet.split_reduced_overhead().is_some(), reduced);
            let offset = if reduced { 12 } else { 8 };
            assert_eq!(packet.payload.as_ref(), &raw[offset..]);
            for (path, range) in [
                ("vsf_header.vsf_type", 4..6),
                ("vsf_header.vsf_subtype", 6..8),
                ("payload", offset..raw.len()),
            ] {
                let node = report.tree.find_by_path(path).unwrap();
                assert_eq!(node.span.byte_range(), range);
                assert_eq!(
                    report.tree.node_at_bit(BitPos::from_byte(range.start)),
                    BitHit::Node(node.id)
                );
            }
            let encoded = packet.encode_to_bytes().unwrap();
            assert_eq!(encoded.as_ref(), &raw);
            assert_eq!(GrePacket::decode_exact(encoded).unwrap(), packet);
        }
    }

    #[test]
    fn gre_ports_require_a_reduced_overhead_header() {
        let mut packet = GrePacket::reduced_overhead(5000, 1968, b"inner");
        packet.protocol_type = GRE_PROTO_VSF;
        packet.rv = RistVersion::Tr2022;
        packet.vsf_type = Some(0);
        packet.vsf_subtype = Some(0x8001);
        assert!(packet.split_reduced_overhead().is_none());
        let mut buf = BytesMut::from(&b"prefix"[..]);
        assert!(packet.encode(&mut ByteWriter::new(&mut buf)).is_err());
        assert_eq!(buf.as_ref(), b"prefix");

        let header = [0, 0x10, 0xcc, 0xe0, 0, 0, 0, 0, 0x13, 0x88, 7, 0xb0];
        for cut in 0..header.len() {
            let prefix = &header[..cut];
            let err = GrePacket::decode_exact(prefix).unwrap_err();
            let traced = GrePacket::inspect_slice(prefix).parsed.unwrap_err();
            assert_eq!(err.to_string(), traced.to_string());
        }
    }

    #[test]
    fn gre_code_spaces_distinguish_deprecated_reserved_and_unknown_values() {
        use wire_codec::{ValueDomain, ValueKey, ValueStatus};

        let old = GrePacket::inspect_slice(&[0, 0, 0x88, 0xb5]);
        assert!(old.parsed.unwrap().is_keepalive());
        let protocol = old.tree.find_by_path("protocol_type").unwrap();
        assert_eq!(
            protocol.value_info().unwrap().status,
            ValueStatus::Deprecated
        );
        let other = GrePacket::inspect_slice(&[0, 0, 0x12, 0x34]);
        assert_eq!(other.parsed.unwrap().protocol_type, 0x1234);
        assert!(
            other
                .tree
                .find_by_path("protocol_type")
                .unwrap()
                .value_info()
                .is_none()
        );

        for (kind, status) in [
            (0u16, ValueStatus::Assigned),
            (1, ValueStatus::Reserved),
            (0xffff, ValueStatus::Reserved),
        ] {
            let [hi, lo] = kind.to_be_bytes();
            let packet = GrePacket::inspect_slice(&[0, 0x10, 0xcc, 0xe0, hi, lo, 0x80, 1]);
            assert_eq!(packet.parsed.unwrap().vsf_subtype, Some(0x8001));
            let field = |path| packet.tree.find_by_path(path).unwrap();
            assert_eq!(
                field("protocol_type").value_info().unwrap().key,
                ValueKey::Exact(0xcce0)
            );
            assert_eq!(
                field("flags_and_version.resv1").desc.semantics.domain,
                Some(ValueDomain::Reserved)
            );
            assert_eq!(
                field("vsf_header.vsf_type").value_info().unwrap().status,
                status
            );
            // Only type 0 defines 0x8001 as a future nonce announcement.
            let subtype = field("vsf_header.vsf_subtype");
            assert_eq!(subtype.desc.semantics.domain, Some(ValueDomain::Contextual));
            assert!(subtype.value_info().is_none());
        }
        let short = GrePacket::inspect_slice(&[0, 0, 0x88]);
        assert!(short.parsed.is_err());
        assert!(
            short
                .tree
                .find_by_path("protocol_type")
                .unwrap()
                .value_info()
                .is_none()
        );
    }

    #[test]
    fn range_nack_distinguishes_other_assigned_app_subtypes_from_unknowns() {
        for (subtype, label) in [
            (1, Some("EXTSEQ")),
            (2, Some("EchoRequest")),
            (3, Some("EchoResponse")),
            (31, None),
        ] {
            let report = RistRangeNack::inspect_slice(&[0x80 | subtype, 204]);
            assert!(report.parsed.is_err());
            let node = report.tree.find_by_path("common_header.subtype").unwrap();
            assert_eq!(node.status, wire_codec::NodeStatus::Invalid);
            assert_eq!(node.value_info().map(|v| v.label), label);
        }
    }

    #[test]
    fn rist_range_nack_standard_single_range_vector() {
        // VSF TR-06-1:2020 §5.3.2.2, including footnote 1. The APP SSRC
        // belongs to the media source. There is no second SSRC after RIST.
        let raw = Bytes::from_static(&[
            0x80, 0xcc, 0x00, 0x03, 0x11, 0x22, 0x33, 0x45, 0x52, 0x49, 0x53, 0x54, 0xff, 0xff,
            0x00, 0x02,
        ]);
        let nack = RistRangeNack::decode_exact(raw.clone()).unwrap();
        assert_eq!(nack.media_ssrc, 0x1122_3345);
        assert_eq!(
            nack.ranges,
            [RistSeqRange {
                start: u16::MAX,
                additional: 2,
            }]
        );
        let report = RistRangeNack::inspect_bytes(raw.clone());
        assert_eq!(report.parsed.unwrap(), nack);
        assert_eq!(nack.encode_to_bytes().unwrap(), raw);
    }

    fn assert_contiguous(tree: &wire_codec::SyntaxTree, bytes: usize) {
        use wire_codec::{BitPos, NodeStatus};

        assert!(!tree.output_budget_exhausted);
        assert!(tree.diagnostics.is_empty());
        assert_eq!(tree.root().unwrap().span.start, BitPos::from_byte(0));
        assert_eq!(tree.root().unwrap().span.end, BitPos::from_byte(bytes));
        for parent in &tree.nodes {
            assert_eq!(parent.status, NodeStatus::Ok);
            let mut next = parent.span.start;
            let mut has_children = false;
            for child in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
                assert_eq!(child.span.start, next);
                assert!(child.span.end <= parent.span.end);
                assert!(child.span.end > child.span.start);
                next = child.span.end;
                has_children = true;
            }
            if has_children {
                assert_eq!(next, parent.span.end);
            }
        }
    }

    #[test]
    fn rist_range_nack_bit_spans_and_fragmented_input() {
        use wire_codec::{BitHit, BitPos, NodeStatus, WireCodecError};

        let raw = Bytes::from_static(b"\x80\xcc\x00\x03\x11\x22\x33\x44RIST\x00\x10\x00\x02");
        let report = RistRangeNack::inspect_bytes(raw.clone());
        let nack = report.parsed.unwrap();
        assert_contiguous(&report.tree, raw.len());
        for (path, start, end) in [
            ("common_header.version", 0, 2),
            ("common_header.padding", 2, 3),
            ("common_header.subtype", 3, 8),
            ("common_header.payload_type", 8, 16),
            ("length_words", 16, 32),
            ("body.media_ssrc", 32, 64),
            ("body.name", 64, 96),
            ("body.ranges[0].start", 96, 112),
            ("body.ranges[0].additional", 112, 128),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
            assert_eq!(node.span.end, BitPos::from_total_bits(0, end));
            for bit in start..end {
                assert_eq!(
                    report.tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                    BitHit::Node(node.id)
                );
            }
        }
        assert_eq!(
            RistRangeNack::from_app_fields(0, 0x1122_3344, *b"RIST", raw.slice(12..)).unwrap(),
            nack
        );
        for cut in 0..raw.len() {
            let prefix = raw.slice(..cut);
            let error = RistRangeNack::decode_exact(prefix.clone()).unwrap_err();
            let report = RistRangeNack::inspect_bytes(prefix);
            assert!(matches!(
                error,
                RistFormatError::Wire(WireCodecError::UnexpectedEof { .. })
            ));
            assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
            let diagnostic = report.tree.diagnostics.first().unwrap();
            let node = report.tree.get(diagnostic.node_id).unwrap();
            assert_eq!(node.status, NodeStatus::Truncated);
            assert_eq!(diagnostic.span.end, BitPos::from_byte(cut));
        }
        for cut in 1..raw.len() {
            let mut split = std::collections::VecDeque::from([0u8; 16]);
            split.drain(..raw.len() - cut);
            split.as_mut_slices().0.copy_from_slice(&raw[..cut]);
            split.extend(&raw[cut..]);
            assert_eq!(split.as_slices().0.len(), cut);
            assert_eq!(RistRangeNack::decode_exact(split).unwrap(), nack);
        }
        let mut joined = BytesMut::from(raw.as_ref());
        joined.extend_from_slice(&raw);
        let joined = joined.freeze();
        let (decoded, suffix) = RistRangeNack::decode_prefix(joined.clone()).unwrap();
        let (report, traced_suffix) = RistRangeNack::inspect_prefix(joined.clone());
        assert_eq!(decoded, nack);
        assert_eq!(report.parsed.unwrap(), nack);
        assert_eq!(suffix, raw);
        assert_eq!(traced_suffix, raw);
        assert!(matches!(
            RistRangeNack::decode_exact(joined.clone()),
            Err(RistFormatError::Wire(WireCodecError::TrailingBytes(16)))
        ));
        assert!(matches!(
            RistRangeNack::inspect_bytes(joined).parsed,
            Err(RistFormatError::Wire(WireCodecError::TrailingBytes(16)))
        ));
    }

    #[test]
    fn rist_range_nack_bounds_and_malformed_fields() {
        use wire_codec::NodeStatus;

        // Independent wire fixture for exactly sixteen requests (length = 18).
        let mut raw = b"\x80\xcc\x00\x12\x11\x22\x33\x44RIST".to_vec();
        for index in 0..16u8 {
            raw.extend_from_slice(&[0, index, 0, 0]);
        }
        let report = RistRangeNack::inspect_slice(&raw);
        assert_contiguous(&report.tree, raw.len());
        let mut nack = report.parsed.unwrap();
        assert_eq!(nack.ranges.len(), 16);
        assert_eq!(nack.ranges[15].start, 15);
        assert_eq!(nack.encode_to_vec().unwrap(), raw);
        assert_eq!(RistRangeNack::decode_exact(&raw[..]).unwrap(), nack);

        for (index, value, path) in [
            (0, 0x40, "common_header.version"),
            (0, 0x81, "common_header.subtype"),
            (1, 0xcd, "common_header.payload_type"),
            (3, 2, "length_words"),
            (3, 19, "length_words"),
            (8, b'X', "body.name"),
        ] {
            let mut bad = raw.clone();
            bad[index] = value;
            let error = RistRangeNack::decode_exact(&bad[..]).unwrap_err();
            let report = RistRangeNack::inspect_slice(&bad);
            assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
            let field = report.tree.find_by_path(path).unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert!(
                report
                    .tree
                    .diagnostics
                    .iter()
                    .any(|d| { d.node_id == field.id && d.span == field.span })
            );
        }
        raw[3] = 19;
        raw.extend_from_slice(&[0, 16, 0, 0]);
        assert!(matches!(
            RistRangeNack::decode_exact(&raw[..]),
            Err(RistFormatError::TooManyRanges {
                count: 17,
                limit: 16
            })
        ));
        let decode = RistRangeNack::from_app_fields;
        assert!(decode(0, 1, *b"RIST", Bytes::copy_from_slice(&raw[12..])).is_err());
        assert!(decode(0, 1, *b"RIST", Bytes::new()).is_err());
        assert!(decode(0, 1, *b"RIST", Bytes::from_static(&[0; 5])).is_err());
        assert!(decode(1, 1, *b"RIST", Bytes::from_static(&[0; 4])).is_err());
        assert!(decode(0, 1, *b"FAIL", Bytes::from_static(&[0; 4])).is_err());

        nack.ranges.push(RistSeqRange {
            start: 16,
            additional: 0,
        });
        let mut out = BytesMut::from(&b"prefix"[..]);
        assert!(nack.encode(&mut ByteWriter::new(&mut out)).is_err());
        assert_eq!(&out[..], b"prefix");
        nack.ranges.clear();
        assert!(nack.encode(&mut ByteWriter::new(&mut out)).is_err());
        assert_eq!(&out[..], b"prefix");
    }

    #[test]
    fn rist_range_nack_roundtrip_inspect_and_ssrc_lsb() {
        let nack = RistRangeNack {
            media_ssrc: original_ssrc(0x5566_7789),
            ranges: vec![
                RistSeqRange {
                    start: 65535,
                    additional: 2,
                },
                RistSeqRange {
                    start: 100,
                    additional: 0,
                },
            ],
        };
        assert_eq!(
            nack.ranges[0].iter_seqs().collect::<Vec<_>>(),
            vec![65535, 0, 1]
        );
        assert!(!is_retransmitted_ssrc(nack.media_ssrc));
        assert!(is_retransmitted_ssrc(retransmit_ssrc(nack.media_ssrc)));

        let mut buf = BytesMut::new();
        nack.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let bytes = buf.freeze();
        assert_eq!(
            &bytes[..],
            b"\x80\xcc\x00\x04\x55\x66\x77\x88RIST\xff\xff\x00\x02\x00\x64\x00\x00"
        );
        assert_eq!(RistRangeNack::decode_exact(bytes.clone()).unwrap(), nack);

        let report = RistRangeNack::inspect_bytes(bytes);
        assert_eq!(report.parsed.unwrap(), nack);
        assert_eq!(
            report
                .tree
                .find_by_path("body.ranges[0].start")
                .unwrap()
                .span
                .byte_range(),
            12..14
        );
    }

    #[test]
    fn rist_range_nack_honors_rtcp_padding_and_gre_ports() {
        // Accept word-aligned RTCP padding, but never count it as a request.
        let padded = Bytes::from_static(&[
            0xA0, 204, 0x00, 0x04, 0x55, 0x66, 0x77, 0x88, // media_ssrc
            b'R', b'I', b'S', b'T', // name
            0x00, 0x10, 0x00, 0x02, // range start=16, additional=2
            0x00, 0x00, 0x00, 0x04, // 4 bytes padding
        ]);
        let rep = RistRangeNack::inspect_bytes(padded.clone());
        assert_contiguous(&rep.tree, padded.len());
        let parsed = rep.parsed.unwrap();
        assert_eq!(RistRangeNack::decode_exact(padded.clone()).unwrap(), parsed);
        assert_eq!(parsed.media_ssrc, 0x5566_7788);
        assert_eq!(parsed.encode_to_bytes().unwrap().len(), 16);
        assert_eq!(parsed.ranges.len(), 1);
        assert_eq!(parsed.ranges[0].start, 16);
        assert_eq!(parsed.ranges[0].additional, 2);
        assert_eq!(
            rep.tree
                .find_by_path("body.padding_bytes")
                .unwrap()
                .span
                .byte_range(),
            16..19
        );
        assert_eq!(
            rep.tree
                .find_by_path("body.padding_len")
                .unwrap()
                .span
                .byte_range(),
            19..20
        );

        // Zero, unaligned, all ranges swallowed and past the body.
        for pad in [0, 1, 8, 12] {
            let mut bad = padded.to_vec();
            *bad.last_mut().unwrap() = pad;
            assert!(matches!(
                RistRangeNack::decode_exact(&bad[..]),
                Err(RistFormatError::InvalidRtcpApp(_))
            ));
            assert!(RistRangeNack::inspect_slice(&bad).parsed.is_err());
        }

        // 0x88B6 reduced-overhead GRE records src_port/dst_port directly and payload starts at RTP.
        let gre = GrePacket::reduced_overhead(5000, 1968, &[0x80, 0x21, 0x00, 0x01]);
        let mut buf = BytesMut::new();
        gre.encode(&mut ByteWriter::new(&mut buf)).unwrap();
        let gre_rep = GrePacket::inspect_bytes(buf.freeze());
        assert_eq!(gre_rep.parsed.unwrap(), gre);
        assert_eq!(
            gre_rep
                .tree
                .find_by_path("reduced_overhead.src_port")
                .unwrap()
                .span
                .byte_range(),
            4..6
        );
        assert_eq!(
            gre_rep
                .tree
                .find_by_path("payload")
                .unwrap()
                .span
                .byte_range(),
            8..12
        );
    }
}
