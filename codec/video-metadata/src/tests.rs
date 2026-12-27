use wire_codec::{
    BitHit, BitPos, MsbBitReader, NodeStatus, SyntaxTree, SyntaxValue,
    ebsp::rbsp_vec_to_ebsp_bytes, inspect_rbsp,
};

use super::*;

mod dovi_display;
mod dovi_mapping;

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
    let report = inspect_rbsp(RegisteredData::SCHEMA.root, &escaped, |c| registered(c));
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

fn processing(rpu: dovi::Rpu) -> dovi::Processing {
    let dovi::Rpu::Vdr(vdr) = rpu else { panic!() };
    let dovi::VdrData::Format18(processing) = vdr.header.data else {
        panic!()
    };
    processing
}

fn dovi_pair(nal: &[u8], t35: &[u8]) -> (dovi::Processing, [SyntaxTree; 2]) {
    let report = dovi::inspect_nalu(nal);
    let value = dovi::decode_nalu(nal).unwrap();
    assert_eq!(report.parsed.unwrap(), value);
    let data = registered(&mut MsbBitReader::new(t35)).unwrap();
    let ProviderData::Dolby(d) = data.provider.unwrap().data else {
        panic!()
    };
    assert_eq!(d.dolby_vision.unwrap().rpu, value);
    let trees = [report.tree, inspect(t35)];
    for tree in &trees {
        assert!(tree.coverage().root_ok && tree.diagnostics.is_empty());
        assert_eq!(tree.coverage().opaque_ranges, 0);
        continuous(tree);
    }
    (processing(value), trees)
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
    let future = registered(&mut plain).unwrap();
    assert!(matches!(
        future.provider.unwrap().data,
        ProviderData::Cta(Cta {
            hdr10_plus: Some(hdr10plus::Application4::Future {
                application_version: 2
            }),
            ..
        })
    ));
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

// Written and read independently with dolby_vision 3.5.0, profile81_config,
// no display metadata. Both envelopes carry the same 41 logical bytes.
const EMDF: [u8; 55] = [
    0xb5, 0x00, 0x3b, 0x00, 0x00, 0x08, 0x00, 0x37, 0xcd, 0x08, 0x25, 0x20, 0x80, 0x90, 0x84, 0x06,
    0x13, 0x65, 0x04, 0xf0, 0x03, 0xff, 0x80, 0x1f, 0xfc, 0x00, 0xff, 0xfd, 0x00, 0x00, 0x00, 0x80,
    0x00, 0x00, 0x68, 0x00, 0x00, 0x04, 0x00, 0x00, 0x03, 0x40, 0x00, 0x00, 0x20, 0x00, 0x00, 0x0a,
    0x62, 0x06, 0xa4, 0xa8, 0x00, 0x20, 0x07,
];
const NAL: [u8; 44] = [
    0x19, 0x08, 0x09, 0x08, 0x40, 0x61, 0x36, 0x50, 0x4f, 0x00, 0x3f, 0xf8, 0x01, 0xff, 0xc0, 0x0f,
    0xff, 0xd0, 0x00, 0x00, 0x08, 0x00, 0x00, 0x06, 0x80, 0x00, 0x00, 0x40, 0x00, 0x00, 0x34, 0x00,
    0x00, 0x03, 0x02, 0x00, 0x00, 0x03, 0x00, 0xa6, 0x20, 0x6a, 0x4a, 0x80,
];

#[test]
fn emdf_rejects_the_whole_integer_or_the_offending_continuation_bit() {
    let mut zero = EMDF;
    zero[10] = 0x20;
    zero[11] = 0;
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
    let t35 = EMDF;
    let nalu = NAL;
    let nal = dovi::inspect_nalu(&nalu);
    let header = dovi::decode_nalu(&nalu).unwrap();
    assert_eq!(nal.parsed.unwrap(), header);
    let dovi::Rpu::Vdr(vdr) = &header else {
        panic!()
    };
    assert_eq!(vdr.rpu_data_crc32, 0xa6206a4a);
    assert_eq!(vdr.header.rpu_format, 18);
    assert_eq!(vdr.header.vdr_rpu_profile, 1);
    assert_eq!(vdr.header.vdr_rpu_level, 0);
    let dovi::VdrData::Format18(processing) = &vdr.header.data else {
        panic!()
    };
    let dovi::mapping::Mapping::Inline(data) = &processing.mapping else {
        panic!()
    };
    assert_eq!(data.vdr_rpu_id.get(), 0);
    assert_eq!(data.mapping_color_space, 0);
    assert_eq!(data.mapping_chroma_format_idc, 0);
    assert!(data.nlq_pivots.is_none());
    let dovi::mapping::Pieces::Complete(parameters) = &data.pieces else {
        panic!()
    };
    assert!(parameters.nlq.is_none());
    for (pivots, curve) in data.component_pivots.iter().zip(&parameters.curve) {
        assert_eq!(
            pivots
                .pivot
                .iter()
                .map(|p| p.pivot_value)
                .collect::<Vec<_>>(),
            [0, 1023]
        );
        let [dovi::mapping::Piece::Polynomial(poly)] = &curve.piece[..] else {
            panic!()
        };
        assert_eq!(
            poly.poly_coef,
            [
                dovi::mapping::Coefficient {
                    integer: Some(0),
                    value: 0
                },
                dovi::mapping::Coefficient {
                    integer: Some(1),
                    value: 0
                }
            ]
        );
    }
    assert!(processing.display.is_none());
    let sequence = processing.sequence.as_ref().unwrap();
    assert_eq!(
        (
            sequence.bl_bit_depth_minus8,
            sequence.el_bit_depth_minus8.minus8(),
            sequence.vdr_bit_depth_minus8
        ),
        (2, 2, 4)
    );
    assert_eq!(sequence.el_bit_depth_minus8.extension(), 0);
    assert!(sequence.disable_residual_flag);
    assert_eq!(
        sequence.coefficients,
        dovi::Coefficients::Fixed(dovi::FixedPoint {
            coefficient_log2_denom: 23
        })
    );
    let data = registered(&mut MsbBitReader::new(&t35)).unwrap();
    let ProviderData::Dolby(dolby) = data.provider.unwrap().data else {
        panic!()
    };
    assert_eq!(dolby.dolby_provider_code, DOLBY_EMDF);
    let envelope = dolby.dolby_vision.unwrap();
    assert_eq!(envelope.rpu, header);
    assert_eq!(envelope.emdf_payload_size, 41);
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
        assert_eq!(field.role(), wire_codec::FieldRole::Stored);
        let source = field.semantics().refs().next().unwrap().spec;
        assert_eq!(source, &media_standards::DOVI_RPU_HEADER_3_5);
        assert_eq!(
            source.kind,
            wire_codec::DocumentKind::ReferenceImplementation
        );
        assert_eq!(tree.coverage().opaque_ranges, 0);
        assert!(tree.coverage().root_ok && tree.diagnostics.is_empty());
        continuous(tree);
        for i in 0..3 {
            let term = tree
                .find_by_path(&format!("curve[{i}].piece[0].poly_coef[1].integer"))
                .unwrap();
            assert_eq!(term.value, SyntaxValue::Int(1));
            assert_eq!(tree.node_at_bit(term.span.start), BitHit::Node(term.id));
            assert_eq!(term.span.effective_bits, 3);
            let pivot = tree
                .find_by_path(&format!("component_pivots[{i}].pivot[1].pivot_value"))
                .unwrap();
            assert_eq!(pivot.value, SyntaxValue::UInt(1023));
            assert_eq!(pivot.span.effective_bits, 10);
        }
        let crc = tree.find_by_path("rpu_data_crc32").unwrap();
        assert_eq!(crc.value, SyntaxValue::UInt(0xa6206a4a));
        assert_eq!(crc.span.effective_bits, 32);
        assert_eq!(tree.node_at_bit(crc.span.start), BitHit::Node(crc.id));
        assert_eq!(
            tree.find_by_path("coefficient_log2_denom").unwrap().value,
            SyntaxValue::UInt(23)
        );
    }
    assert_eq!(nal.tree.ebsp_escapes, vec![33, 37]);
    assert!(matches!(
        nal.tree.node_at_bit(BitPos::new(33, 0)),
        BitHit::EmulationPreventionByte { byte: 33, .. }
    ));
    assert_eq!(
        nal.tree.find_by_path("rpu_data_crc32").unwrap().span.start,
        BitPos::new(39, 0)
    );
    assert_eq!(
        emdf.find_by_path("rpu_type").unwrap().span.start,
        BitPos::new(11, 4)
    );
    assert_eq!(
        emdf.find_by_path("next_payload_id").unwrap().span.start,
        BitPos::new(54, 4)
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

#[test]
fn an_emdf_body_truncated_within_the_remaining_data_marks_that_field() {
    let mut missing = EMDF;
    // No sequence information or reference. The mapping needs prior context.
    missing[14] &= !0b101;
    let mut unknown = EMDF;
    // Alter the format code, leaving the declared payload length unchanged.
    unknown[13] ^= 8;
    for (payload, name, byte, bit) in [
        (&missing, "missing_sequence_data", 15, 0),
        (&unknown, "unsupported_vdr_data", 14, 6),
    ] {
        for end in 19..=27 {
            let tree = inspect(&payload[..end]);
            let tail = tree
                .find_by_path(name)
                .unwrap_or_else(|| panic!("missing {name} at {end}"));
            assert_eq!(tail.status, NodeStatus::Truncated, "{name} at {end}");
            assert_eq!(tail.span.start, BitPos::new(byte, bit));
            assert_eq!(tail.span.end, BitPos::from_byte(end));
            assert_eq!(tree.diagnostics.len(), 1);
            assert_eq!(tree.diagnostics[0].span, tail.span);
            assert!(tree.find_by_path("rpu_data_crc32").is_none());
        }
    }
}

#[test]
fn the_final_hevc_escape_is_part_of_the_physical_tail() {
    let padded = [&NAL[..], &[0, 0, 3]].concat();
    let unknown = [0x19, 0x04, 0, 0, 3];
    for (bytes, field, escapes, bits) in [
        (&padded[..], "trailing_zero_bytes", &[33, 37, 46][..], 16),
        (&unknown[..], "other_rpu_data", &[4][..], 18),
    ] {
        let report = dovi::inspect_nalu(bytes);
        let parsed = dovi::decode_nalu(bytes).unwrap();
        assert_eq!(report.parsed.unwrap(), parsed);
        assert_eq!(report.tree.ebsp_escapes, escapes);
        let end = BitPos::from_byte(bytes.len());
        let tail = report.tree.find_by_path(field).unwrap();
        assert_eq!(tail.span.end, end);
        assert_eq!(tail.span.effective_bits, bits);
        assert_eq!(report.tree.root().unwrap().span.end, end);
        let byte = bytes.len() as u32 - 1;
        assert!(
            matches!(report.tree.node_at_bit(BitPos::new(byte, 0)), BitHit::EmulationPreventionByte { byte: found,.. } if found == byte)
        );
        continuous(&report.tree);
    }
}

#[test]
fn vdr_checksum_and_terminator_are_owned_by_the_damaged_field() {
    for (index, field) in [(39, "rpu_data_crc32"), (43, "rpu_terminator")] {
        let mut bad = NAL;
        bad[index] ^= 1;
        assert!(dovi::decode_nalu(&bad).is_err());
        let report = dovi::inspect_nalu(&bad);
        assert!(report.parsed.is_err());
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert_eq!(report.tree.diagnostics[0].span, node.span);
        assert_eq!(
            report
                .tree
                .find_by_path("coefficient_log2_denom")
                .unwrap()
                .status,
            NodeStatus::Ok
        );
    }
    let mut bad = EMDF;
    bad[48] ^= 1;
    let tree = inspect(&bad);
    let crc = tree.find_by_path("rpu_data_crc32").unwrap();
    assert_eq!(crc.status, NodeStatus::Invalid);
    assert_eq!(tree.diagnostics[0].span, crc.span);
    assert!(tree.find_by_path("next_payload_id").is_none());
}

#[test]
fn vdr_reference_and_unknown_types_retain_their_exact_domains() {
    // The independent writer emits a short previous-mapping RPU.
    let previous = [
        0x19, 0x08, 0x09, 0x08, 0x40, 0x61, 0x36, 0x50, 0x53, 0x00, 0xf1, 0xe9, 0x2e, 0xc3, 0x80,
    ];
    let report = dovi::inspect_nalu(&previous);
    let dovi::Rpu::Vdr(vdr) = report.parsed.unwrap() else {
        panic!()
    };
    let dovi::VdrData::Format18(p) = vdr.header.data else {
        panic!()
    };
    let dovi::mapping::Mapping::Previous(reference) = p.mapping else {
        panic!()
    };
    assert_eq!(reference.prev_vdr_rpu_id.get(), 5);
    let id = report.tree.find_by_path("prev_vdr_rpu_id").unwrap();
    assert_eq!(id.value, SyntaxValue::UInt(5));
    assert_eq!(id.span.effective_bits, 5);
    assert_eq!(report.tree.node_at_bit(id.span.start), BitHit::Node(id.id));
    assert!(dovi::MappingId::try_from(15).is_ok());
    assert!(dovi::MappingId::try_from(16).is_err());
    let other = dovi::inspect_nalu(&[0x19, 0x04, 0x91]);
    assert_eq!(
        other.parsed.unwrap(),
        dovi::Rpu::Other {
            rpu_type: 1,
            payload_bits: 10
        }
    );
    assert!(
        other
            .tree
            .find_by_path("other_rpu_data")
            .unwrap()
            .is_opaque()
    );
    assert!(other.tree.find_by_path("rpu_data_crc32").is_none());
    let mut zeros = NAL.to_vec();
    zeros.extend([0, 0]);
    let padded = dovi::inspect_nalu(&zeros);
    assert_eq!(padded.parsed.unwrap(), dovi::decode_nalu(&NAL).unwrap());
    assert_eq!(
        padded
            .tree
            .find_by_path("trailing_zero_bytes")
            .unwrap()
            .span
            .byte_range(),
        44..46
    );
    continuous(&padded.tree);
}

#[test]
fn missing_sequence_unknown_format_and_bad_references_have_distinct_outcomes() {
    // Manually packed type 2 headers with independently calculated CRCs.
    let no_sequence = [
        0x19, 0x08, 0x09, 0x08, 0x11, 0x00, 0xef, 0xf3, 0x80, 0xd0, 0x80,
    ];
    let report = dovi::inspect_nalu(&no_sequence);
    let value = dovi::decode_nalu(&no_sequence).unwrap();
    assert_eq!(report.parsed.unwrap(), value);
    let dovi::Rpu::Vdr(v) = value else { panic!() };
    let dovi::VdrData::Format18(p) = v.header.data else {
        panic!()
    };
    assert!(p.sequence.is_none());
    let dovi::mapping::Mapping::Previous(reference) = p.mapping else {
        panic!()
    };
    assert_eq!(reference.prev_vdr_rpu_id.get(), 7);
    assert!(report.tree.find_by_path("coefficient_data_type").is_none());
    continuous(&report.tree);

    let unknown = [0x19, 0x08, 0x12, 0x88, 0x6d, 0xb5, 0x79, 0x0f, 0x81, 0x80];
    let report = dovi::inspect_nalu(&unknown);
    let value = dovi::decode_nalu(&unknown).unwrap();
    assert_eq!(report.parsed.unwrap(), value);
    let dovi::Rpu::Vdr(v) = value else { panic!() };
    assert_eq!(v.header.rpu_format, 37);
    assert_eq!(
        v.header.data,
        dovi::VdrData::Unsupported {
            sequence_present: true,
            remaining_bits: 6
        }
    );
    assert!(
        report
            .tree
            .find_by_path("unsupported_vdr_data")
            .unwrap()
            .is_opaque()
    );
    assert!(report.tree.find_by_path("prev_vdr_rpu_id").is_none());
    continuous(&report.tree);

    for (raw, field, status) in [
        (
            &[
                0x19, 0x08, 0x09, 0x08, 0x10, 0x88, 0x72, 0xee, 0x4c, 0x5a, 0x80,
            ][..],
            "prev_vdr_rpu_id",
            NodeStatus::Invalid,
        ),
        (
            &[0x19, 0x08, 0x09, 0x08, 0x40, 0x8f, 0x3d, 0xbe, 0xeb, 0x80][..],
            "coefficient_log2_denom",
            NodeStatus::Truncated,
        ),
        (
            &[0x19, 0x08, 0x09, 0x08, 0x57, 0xdd, 0x6b, 0x35, 0x9e, 0x80][..],
            "coefficient_data_type",
            NodeStatus::Invalid,
        ),
    ] {
        let report = dovi::inspect_nalu(raw);
        let plain = dovi::decode_nalu(raw).unwrap_err();
        assert_eq!(
            std::mem::discriminant(&plain),
            std::mem::discriminant(&report.parsed.unwrap_err())
        );
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.status, status, "{field}");
        assert!(node.span.end <= BitPos::from_byte(raw.len() - 5));
        assert!(report.tree.find_by_path("rpu_data_crc32").is_none());
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert_eq!(report.tree.diagnostics[0].span, node.span);
    }
}

#[test]
fn escaped_zero_padding_is_only_stripped_from_a_vdr_unit() {
    let padded = [&NAL[..], &[0, 0, 3, 0, 0, 3, 0]].concat();
    let report = dovi::inspect_nalu(&padded);
    assert_eq!(report.parsed.unwrap(), dovi::decode_nalu(&NAL).unwrap());
    assert_eq!(
        dovi::decode_nalu(&padded).unwrap(),
        dovi::decode_nalu(&NAL).unwrap()
    );
    let padding = report.tree.find_by_path("trailing_zero_bytes").unwrap();
    assert_eq!(padding.span.byte_range(), 44..51);
    assert_eq!(padding.span.effective_bits, 40);
    assert_eq!(report.tree.ebsp_escapes, [33, 37, 46, 49]);
    continuous(&report.tree);
    let other = [0x19, 0x04, 0x80, 0, 0, 3, 0];
    let report = dovi::inspect_nalu(&other);
    let value = dovi::decode_nalu(&other).unwrap();
    assert_eq!(report.parsed.unwrap(), value);
    assert_eq!(
        value,
        dovi::Rpu::Other {
            rpu_type: 1,
            payload_bits: 34
        }
    );
    assert!(report.tree.find_by_path("trailing_zero_bytes").is_none());
    continuous(&report.tree);
}

#[test]
fn registered_captions_preserve_flags_and_invalid_constructs_without_consuming_the_tail() {
    let bytes = [
        0xb5, 0, 0x31, b'G', b'A', b'9', b'4', 3, 0xe2, 0xff, 0xfc, 0x94, 0x2c, 0xfb, 0x30, 0xa1,
        0xff, 0x88,
    ];
    let mut plain = MsbBitReader::new(&bytes);
    let data = registered(&mut plain).unwrap();
    assert_eq!(plain.position_bits(), 17 * 8);
    assert_eq!(data.itu_t_t35_country_code, 0xb5);
    assert_eq!(data.itu_t_t35_country_code_extension_byte, None);
    let provider = data.provider.unwrap();
    assert_eq!(provider.itu_t_t35_provider_code, 0x31);
    let ProviderData::Atsc(atsc) = provider.data else {
        panic!()
    };
    assert_eq!(atsc.user_identifier, u32::from_be_bytes(*b"GA94"));
    assert_eq!(atsc.user_data_type_code, Some(3));
    let cc = atsc.cc_data.unwrap();
    assert!(cc.reserved && cc.process_cc_data_flag && cc.additional_data_flag);
    assert_eq!(cc.reserved_byte, 0xff);
    assert_eq!(
        cc.cc_construct,
        [
            CaptionConstruct {
                cc_valid: true,
                cc_type: CaptionType::NtscField1,
                cc_data_1: 0x94,
                cc_data_2: 0x2c
            },
            CaptionConstruct {
                cc_valid: false,
                cc_type: CaptionType::DtvccPacketStart,
                cc_data_1: 0x30,
                cc_data_2: 0xa1
            },
        ]
    );
    let tree = inspect(&bytes[..17]);
    continuous(&tree);
    let kind = tree
        .find_by_path("cc_data.cc_construct[1].cc_type")
        .unwrap();
    assert_eq!(kind.role(), wire_codec::FieldRole::Stored);
    assert_eq!(kind.span.start, BitPos::new(13, 6));
    assert_eq!(kind.span.effective_bits, 2);
    assert_eq!(tree.node_at_bit(kind.span.start), BitHit::Node(kind.id));
    assert_eq!(
        tree.find_by_path("cc_count").unwrap().role(),
        wire_codec::FieldRole::Transient
    );
    for end in 0..17 {
        let partial = inspect(&bytes[..end]);
        assert_eq!(
            partial.root().unwrap().status,
            NodeStatus::Truncated,
            "{end}"
        );
    }
    let mut bad = bytes;
    bad[13] &= 0x7f;
    let tree = inspect(&bad);
    assert_eq!(
        tree.find_by_path("cc_construct[1].marker_bits")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
}

#[test]
fn identifiers_survive_unknown_providers_and_partially_known_applications() {
    let mut extension = MsbBitReader::new(&[0xff, 0x15, 0xb5]);
    let data = registered(&mut extension).unwrap();
    assert_eq!(data.itu_t_t35_country_code_extension_byte, Some(0x15));
    assert!(data.provider.is_none());
    assert_eq!(extension.position_bits(), 16);
    let mut unknown = MsbBitReader::new(&[0xb5, 0xfe, 0x43, 1]);
    let data = registered(&mut unknown).unwrap().provider.unwrap();
    assert_eq!(data.itu_t_t35_provider_code, 0xfe43);
    assert_eq!(data.data, ProviderData::Unknown);
    assert_eq!(unknown.position_bits(), 24);
    let mut atsc = MsbBitReader::new(&[0xb5, 0, 0x31, b'G', b'A', b'9', b'5', 3]);
    let data = registered(&mut atsc).unwrap().provider.unwrap();
    assert_eq!(
        data.data,
        ProviderData::Atsc(Atsc {
            user_identifier: u32::from_be_bytes(*b"GA95"),
            user_data_type_code: None,
            cc_data: None
        })
    );
    assert_eq!(atsc.position_bits(), 56);
}

#[test]
fn hdr_metadata_joins_the_three_runs_by_window_index() {
    fn parse(bytes: &[u8]) -> Hdr10Plus {
        let data = registered(&mut MsbBitReader::new(bytes)).unwrap();
        let ProviderData::Cta(Cta {
            hdr_provider_code: 1,
            application_identifier: Some(4),
            hdr10_plus: Some(hdr10plus::Application4::Known(hdr)),
        }) = data.provider.unwrap().data
        else {
            panic!()
        };
        hdr
    }
    let hdr = parse(HDR);
    assert_eq!(hdr.application_version, 1);
    assert_eq!(hdr.windows.len(), 1);
    assert_eq!(hdr.targeted_system_display_maximum_luminance, 1000);
    assert!(hdr.targeted_system_display_actual_peak_luminance.is_none());
    let first = &hdr.windows[0];
    assert_eq!(first.window, None);
    assert_eq!(
        first.statistics.maxscl.map(|v| v.maximum),
        [50000, 40000, 30000]
    );
    assert_eq!(first.statistics.average_maxrgb, 20000);
    assert_eq!(
        first.statistics.distribution[1].distribution_maxrgb_percentages,
        95
    );
    let curve = first.mapping.tone_mapping.as_ref().unwrap();
    assert_eq!((curve.knee_point_x, curve.knee_point_y), (800, 900));
    assert_eq!(curve.bezier_curve_anchors[1].anchor, 600);
    assert_eq!(first.mapping.color_saturation_weight, Some(8));
    let multi = parse(MULTI);
    assert_eq!(multi.windows.len(), 2);
    assert_eq!(multi.windows[0].window, None);
    let window = multi.windows[1].window.unwrap();
    assert_eq!(window.window_upper_left_corner_y, 1);
    assert_eq!(window.window_lower_right_corner_x, 2);
    assert_eq!(window.center_of_ellipse_y, 5);
    assert_eq!(multi.windows[1].mapping.color_saturation_weight, Some(15));
    for grid in [
        multi.targeted_system_display_actual_peak_luminance,
        multi.mastering_display_actual_peak_luminance,
    ] {
        let rows = grid.unwrap().row;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].column[1].peak_luminance, 3);
    }
    let tree = inspect(MULTI);
    for name in [
        "window[1].center_of_ellipse_y",
        "statistics[1].average_maxrgb",
        "mapping[1].color_saturation_weight",
    ] {
        assert_eq!(
            tree.find_by_path(name).unwrap().role(),
            wire_codec::FieldRole::Stored
        );
    }
    for end in 0..MULTI.len() {
        assert_eq!(
            inspect(&MULTI[..end]).root().unwrap().status,
            NodeStatus::Truncated,
            "{end}"
        );
    }
}
