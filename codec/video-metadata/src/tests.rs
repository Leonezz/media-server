use wire_codec::{
    BitHit, BitPos, MsbBitReader, NodeStatus, SyntaxTree, SyntaxValue,
    ebsp::rbsp_vec_to_ebsp_bytes, inspect_rbsp,
};

use super::*;

// Independently packed ST 2094-40. One window, two distribution entries,
// two Bezier anchors and saturation mapping. Also checked with FFprobe.
const HDR: &[u8] = &[
    0xb5, 0x00, 0x3c, 0x00, 0x01, 0x04, 0x01, 0x40, 0x00, 0x1f, 0x41, 0x86, 0xa0, 0x9c, 0x40, 0x3a,
    0x98, 0x13, 0x88, 0x08, 0x28, 0x2e, 0xe2, 0xfa, 0x71, 0x00, 0x40, 0x4c, 0x80, 0xe1, 0x08, 0xc8,
    0x96, 0x24, 0x00,
];
const MULTI: &[u8] = &[
    0xb5, 0x00, 0x3c, 0x00, 0x01, 0x04, 0x01, 0x80, 0x00, 0x00, 0x00, 0x40, 0x00, 0x80, 0x00, 0xc0,
    0x01, 0x00, 0x01, 0x43, 0x00, 0x00, 0xc0, 0x01, 0x00, 0x01, 0x60, 0x00, 0x3e, 0x82, 0x21, 0x00,
    0x91, 0x80, 0x24, 0x40, 0x11, 0x80, 0x08, 0x20, 0x03, 0x78, 0xcb, 0x3a, 0x98, 0x02, 0xc0, 0x09,
    0x10, 0x04, 0x60, 0x02, 0x08, 0x00, 0xde, 0x32, 0xce, 0xa6, 0x00, 0xb4, 0x42, 0x01, 0x23, 0x99,
    0x00, 0xa6, 0x88, 0x4f, 0x3e, 0x64, 0x02, 0x9a, 0x21, 0x3c, 0xf0,
];

fn inspect(bytes: &[u8]) -> SyntaxTree {
    let mut plain = MsbBitReader::new(bytes);
    let value = registered(&mut plain);
    let escaped = rbsp_vec_to_ebsp_bytes(bytes.to_vec());
    let report = inspect_rbsp(Registered::SCHEMA.root, &escaped, |c| registered(c));
    match (&value, &report.parsed) {
        (Ok(a), Ok(b)) => assert_eq!(a, b),
        (Err(a), Err(b)) => assert_eq!(std::mem::discriminant(a), std::mem::discriminant(b)),
        other => panic!("cursor disagreement {other:?}"),
    }
    report.tree
}

fn continuous(tree: &SyntaxTree) {
    for node in &tree.nodes {
        let children = tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(node.id))
            .collect::<Vec<_>>();
        if children.is_empty() {
            assert!(matches!(tree.node_at_bit(node.span.start), BitHit::Node(id) if id == node.id));
        } else {
            let mut end = node.span.start;
            let mut bits = 0;
            for child in children {
                while end.bit == 0 && tree.ebsp_escapes.contains(&end.byte) {
                    end.byte += 1;
                }
                assert_eq!(child.span.start, end, "{}", child.name());
                end = child.span.end;
                bits += child.span.effective_bits;
            }
            assert_eq!(node.span.end, end);
            assert_eq!(node.span.effective_bits, bits);
        }
    }
}

#[test]
fn dynamic_windows_keep_their_indices_units_bit_positions_and_escapes() {
    for bytes in [HDR, MULTI] {
        let tree = inspect(bytes);
        assert!(
            tree.coverage().root_ok && !tree.is_partial() && tree.diagnostics.is_empty(),
            "{tree}"
        );
        assert_eq!(
            tree.root().unwrap().span.effective_bits,
            bytes.len() as u32 * 8
        );
        continuous(&tree);
        let windows = tree.find_by_path("hdr10_plus.num_windows").unwrap();
        assert_eq!(windows.span.start, BitPos::new(7, 0));
        assert_eq!(windows.span.effective_bits, 2);
        if bytes == HDR {
            for (name, value) in [
                ("targeted_system_display_maximum_luminance", 1000),
                ("statistics[0].maxscl[0].maximum", 50000),
                ("statistics[0].maxscl[2].maximum", 30000),
                ("statistics[0].average_maxrgb", 20000),
                ("distribution[1].distribution_maxrgb_percentages", 95),
                ("mapping[0].knee_point_x", 800),
                ("mapping[0].knee_point_y", 900),
                ("bezier_curve_anchors[1].anchor", 600),
                ("color_saturation_weight", 8),
            ] {
                assert_eq!(
                    tree.find_by_path(name).unwrap().value,
                    SyntaxValue::UInt(value),
                    "{name}"
                );
            }
            let knee = tree.find_by_path("knee_point_x").unwrap();
            assert_eq!(knee.unit(), Some("1/4095"));
            for (spec, clause) in [
                (&media_standards::CTA_861_H, "Annex S.2"),
                (&media_standards::SMPTE_ST_2094_40_2020, "8.7.2"),
            ] {
                assert!(
                    knee.semantics()
                        .refs()
                        .any(|r| r.spec == spec && r.clause == Some(clause))
                );
            }
        } else {
            assert!(!tree.ebsp_escapes.is_empty());
            assert_eq!(windows.value, SyntaxValue::UInt(2));
            for grid in [
                "targeted_system_display_actual_peak_luminance",
                "mastering_display_actual_peak_luminance",
            ] {
                let path = format!("{grid}.row[1].column[1].peak_luminance");
                assert_eq!(
                    tree.find_by_path(&path).unwrap().value,
                    SyntaxValue::UInt(3)
                );
            }
            assert_eq!(
                tree.find_by_path("mapping[1].color_saturation_weight")
                    .unwrap()
                    .value,
                SyntaxValue::UInt(15)
            );
        }
    }
}

#[test]
fn known_applications_are_bounded_and_future_versions_do_not_use_the_v1_layout() {
    for end in 0..HDR.len() {
        let tree = inspect(&HDR[..end]);
        assert_eq!(tree.root().unwrap().status, NodeStatus::Truncated, "{end}");
        assert!(
            tree.diagnostics
                .iter()
                .all(|d| d.span.end <= BitPos::from_byte(end))
        );
    }
    let mut invalid = HDR.to_vec();
    invalid[7] = 0;
    let bad = inspect(&invalid);
    assert_eq!(
        bad.find_by_path("num_windows").unwrap().status,
        NodeStatus::Invalid
    );
    invalid[6] = 2;
    let future = inspect(&invalid);
    assert!(future.diagnostics.is_empty() && future.find_by_path("num_windows").is_none());
    let mut plain = MsbBitReader::new(&invalid);
    assert_eq!(registered(&mut plain).unwrap(), RegisteredData::Other);
    assert_eq!(plain.position_bits(), 7 * 8);
    let mut bad_grid = MULTI.to_vec();
    bad_grid[30] &= 0x0f;
    assert_eq!(
        inspect(&bad_grid).find_by_path("num_rows").unwrap().status,
        NodeStatus::Invalid
    );
    let mut bad_padding = HDR.to_vec();
    *bad_padding.last_mut().unwrap() |= 1;
    let tree = inspect(&bad_padding);
    assert!(
        tree.nodes
            .iter()
            .any(|n| n.name() == "alignment_zero_bit" && n.status == NodeStatus::Invalid)
    );
}

const EMDF: [u8; 22] = [
    0xb5, 0, 0x3b, 0, 0, 8, 0, 0x37, 0xcd, 8, 0x21, 0, 0x80, 0x90, 0x84, 0, 0, 0, 0x18, 0, 0x20, 7,
];

#[test]
fn emdf_rejects_the_whole_integer_or_the_offending_continuation_bit() {
    let mut zero = EMDF;
    zero[10] = 0x20;
    assert!(matches!(
        registered(&mut MsbBitReader::new(&zero)),
        Err(WireCodecError::ValueOutOfRange {
            value: 0,
            min: 6,
            max: 512
        })
    ));
    let tree = inspect(&zero);
    let size = tree.find_by_path("emdf_payload_size").unwrap();
    assert_eq!(size.status, NodeStatus::Invalid);
    assert_eq!(
        (size.span.start, size.span.end),
        (BitPos::new(10, 3), BitPos::new(11, 4))
    );
    for field in ["value", "read_more"] {
        let node = tree
            .find_by_path(&format!("emdf_payload_size.group[0].{field}"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Ok);
    }
    assert!(
        tree.diagnostics
            .iter()
            .any(|d| d.node_id == size.id && d.span == size.span)
    );

    let mut id = EMDF;
    id[9] ^= 8;
    assert!(matches!(
        registered(&mut MsbBitReader::new(&id)),
        Err(WireCodecError::ValueOutOfRange {
            value: 224,
            min: 225,
            max: 225
        })
    ));
    let tree = inspect(&id);
    let field = tree.find_by_path("emdf_payload_id_ext").unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(
        (field.span.start, field.span.end),
        (BitPos::new(8, 2), BitPos::new(9, 6))
    );
    for group in 0..=1 {
        let flag = tree
            .find_by_path(&format!("emdf_payload_id_ext.group[{group}].read_more"))
            .unwrap();
        assert_eq!(flag.status, NodeStatus::Ok);
    }

    let mut continuation = EMDF;
    continuation[9] |= 4;
    let tree = inspect(&continuation);
    let flag = tree
        .find_by_path("emdf_payload_id_ext.group[1].read_more")
        .unwrap();
    assert_eq!(flag.status, NodeStatus::Invalid);
    assert_eq!(
        (flag.span.start, flag.span.end),
        (BitPos::new(9, 5), BitPos::new(9, 6))
    );
    assert!(
        tree.diagnostics
            .iter()
            .any(|d| d.node_id == flag.id && d.span == flag.span)
    );
}

#[test]
fn emdf_and_escaped_nalu_share_the_header_but_keep_their_own_bit_domains() {
    // Same synthetic RPU in an unaligned EMDF payload and an escaped NAL.
    let t35 = EMDF;
    let nalu = [0x19, 8, 9, 8, 0x40, 0, 0, 3, 1, 0x80];
    let header = dovi::RpuHeader::Vdr {
        rpu_format: 18,
        vdr_rpu_profile: 1,
        vdr_rpu_level: 0,
        vdr_seq_info_present_flag: true,
    };
    let nal = dovi::inspect_nalu(&nalu);
    assert_eq!(nal.parsed.unwrap(), header);
    assert_eq!(dovi::decode_nalu(&nalu).unwrap(), header);
    assert_eq!(
        registered(&mut MsbBitReader::new(&t35)).unwrap(),
        RegisteredData::DolbyVision(header)
    );
    let emdf = inspect(&t35);
    // The wire name is shared, the code space and field widths are not.
    let hdr = inspect(HDR);
    let code = |tree: &SyntaxTree| {
        let node = tree.find_by_path("provider_oriented_code").unwrap();
        (node.semantics().field, node.span.effective_bits)
    };
    let (hdr_code, hdr_width) = code(&hdr);
    let (dolby_code, dolby_width) = code(&emdf);
    assert_eq!((hdr_width, dolby_width), (16, 32));
    assert_ne!(hdr_code.key, dolby_code.key);
    for (field, expected) in [
        (hdr_code, &media_standards::CTA_861_H),
        (dolby_code, &media_standards::DOVI_AV1_3_5),
    ] {
        let semantics = field.resolve(None);
        let mut refs = semantics.refs().map(|r| r.spec);
        assert_eq!(refs.next(), Some(expected));
        assert!(refs.all(|spec| spec == expected));
    }
    for tree in [&emdf, &nal.tree] {
        let field = tree.find_by_path("vdr_rpu_profile").unwrap();
        let source = field.semantics().refs().next().unwrap().spec;
        assert_eq!(source, &media_standards::DOVI_RPU_HEADER_3_5);
        assert_eq!(
            source.kind,
            wire_codec::DocumentKind::ReferenceImplementation
        );
        assert_eq!(tree.coverage().opaque_ranges, 1);
        assert!(tree.coverage().root_ok && tree.diagnostics.is_empty());
        continuous(tree);
        let rest = tree.find_by_path("rpu_payload_and_trailer").unwrap();
        assert!(rest.is_opaque() && rest.span.has_emulation_prevention());
        assert_eq!(rest.span.effective_bits, 8 * 8 - 26);
    }
    assert_eq!(nal.tree.ebsp_escapes, vec![7]);
    assert!(matches!(
        nal.tree.node_at_bit(BitPos::new(7, 0)),
        BitHit::EmulationPreventionByte { byte: 7, .. }
    ));
    assert_eq!(
        emdf.find_by_path("next_payload_id").unwrap().span.start,
        BitPos::new(20, 4)
    );
    for end in 0..t35.len() {
        assert_eq!(
            inspect(&t35[..end]).root().unwrap().status,
            NodeStatus::Truncated,
            "{end}"
        );
    }
    for end in 0..5 {
        assert!(dovi::decode_nalu(&nalu[..end]).is_err());
        assert_eq!(
            dovi::inspect_nalu(&nalu[..end]).tree.root().unwrap().status,
            NodeStatus::Truncated
        );
    }
}
