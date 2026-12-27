use super::*;
use crate::dovi::mapping::{Coefficient, Inline, Mapping, Piece, Pieces};

// Independently packed, then read, written and parsed in both envelopes by
// dolby_vision 3.5.0. The first pair uses 13 fractional bits and residuals.
// The second pair has 32-bit words, including negative zero across an escape.
const FIXED: &[u8] = &[
    0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x42, 0x02, 0x1a, 0x00, 0x15, 0x5a, 0xaa, 0x00, 0x7f,
    0xf0, 0x03, 0xff, 0x00, 0x07, 0xfe, 0xd5, 0x14, 0x00, 0x68, 0x00, 0x50, 0x03, 0xe8, 0x00, 0x18,
    0x01, 0x50, 0x70, 0x06, 0x9c, 0x00, 0xe5, 0x00, 0x43, 0x00, 0x4c, 0x01, 0x48, 0x01, 0x64, 0x00,
    0x61, 0x80, 0x1b, 0xa0, 0x00, 0x40, 0x00, 0x00, 0x10, 0x01, 0x60, 0x06, 0x80, 0x1c, 0x7f, 0x60,
    0x06, 0x40, 0x07, 0x80, 0x20, 0xfe, 0x20, 0x01, 0xe0, 0x08, 0x80, 0x24, 0xcd, 0x3c, 0xde, 0xa7,
    0x80,
];
const FIXED_T35: &[u8] = &[
    0xb5, 0x00, 0x3b, 0x00, 0x00, 0x08, 0x00, 0x37, 0xcd, 0x08, 0x2a, 0x00, 0x80, 0x90, 0x84, 0x0e,
    0x4d, 0x94, 0x20, 0x21, 0xa0, 0x01, 0x55, 0xaa, 0xa0, 0x07, 0xff, 0x00, 0x3f, 0xf0, 0x00, 0x7f,
    0xed, 0x51, 0x40, 0x06, 0x80, 0x05, 0x00, 0x3e, 0x80, 0x01, 0x80, 0x15, 0x07, 0x00, 0x69, 0xc0,
    0x0e, 0x50, 0x04, 0x30, 0x04, 0xc0, 0x14, 0x80, 0x16, 0x40, 0x06, 0x18, 0x01, 0xba, 0x00, 0x04,
    0x00, 0x00, 0x01, 0x00, 0x16, 0x00, 0x68, 0x01, 0xc7, 0xf6, 0x00, 0x64, 0x00, 0x78, 0x02, 0x0f,
    0xe2, 0x00, 0x1e, 0x00, 0x88, 0x02, 0x4c, 0xd3, 0xcd, 0xea, 0x78, 0x00, 0x20, 0x07,
];
const FLOAT: &[u8] = &[
    0x19, 0x08, 0x09, 0x08, 0x4a, 0x6c, 0xa0, 0x81, 0x0d, 0x00, 0x0a, 0xad, 0x55, 0x00, 0x3f, 0xf8,
    0x01, 0xff, 0xb5, 0x50, 0x00, 0x00, 0x03, 0x00, 0x07, 0xf0, 0x00, 0x00, 0x47, 0xf0, 0x00, 0x00,
    0xf8, 0xfe, 0x00, 0x00, 0x03, 0x00, 0xfe, 0x00, 0x00, 0x15, 0x07, 0xf0, 0x00, 0x01, 0xa7, 0xf0,
    0x00, 0x00, 0xe7, 0xf0, 0x00, 0x01, 0x07, 0xf0, 0x00, 0x01, 0x27, 0xf0, 0x00, 0x01, 0x47, 0xf0,
    0x00, 0x01, 0x67, 0xf0, 0x00, 0x01, 0x87, 0xf0, 0x00, 0x01, 0xb8, 0xfe, 0x00, 0x00, 0x03, 0x00,
    0xfe, 0x00, 0x00, 0x03, 0x00, 0xd1, 0x9f, 0x78, 0xc5, 0x80,
];
const FLOAT_T35: &[u8] = &[
    0xb5, 0x00, 0x3b, 0x00, 0x00, 0x08, 0x00, 0x37, 0xcd, 0x08, 0x2a, 0xa0, 0x80, 0x90, 0x84, 0xa6,
    0xca, 0x08, 0x10, 0xd0, 0x00, 0xaa, 0xd5, 0x50, 0x03, 0xff, 0x80, 0x1f, 0xfb, 0x55, 0x00, 0x00,
    0x00, 0x00, 0x7f, 0x00, 0x00, 0x04, 0x7f, 0x00, 0x00, 0x0f, 0x8f, 0xe0, 0x00, 0x00, 0x0f, 0xe0,
    0x00, 0x01, 0x50, 0x7f, 0x00, 0x00, 0x1a, 0x7f, 0x00, 0x00, 0x0e, 0x7f, 0x00, 0x00, 0x10, 0x7f,
    0x00, 0x00, 0x12, 0x7f, 0x00, 0x00, 0x14, 0x7f, 0x00, 0x00, 0x16, 0x7f, 0x00, 0x00, 0x18, 0x7f,
    0x00, 0x00, 0x1b, 0x8f, 0xe0, 0x00, 0x00, 0x0f, 0xe0, 0x00, 0x00, 0x0d, 0x19, 0xf7, 0x8c, 0x58,
    0x00, 0x20, 0x07,
];

fn mapping(rpu: dovi::Rpu) -> Mapping {
    let dovi::Rpu::Vdr(vdr) = rpu else { panic!() };
    let dovi::VdrData::Format18(processing) = vdr.header.data else {
        panic!()
    };
    processing.mapping
}

fn both(nal: &[u8], t35: &[u8]) -> (Box<Inline>, [SyntaxTree; 2]) {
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
    let Mapping::Inline(data) = mapping(value) else {
        panic!()
    };
    (data, trees)
}

#[test]
fn mixed_pieces_and_nlq_keep_signed_and_unsigned_coefficients() {
    let (data, trees) = both(FIXED, FIXED_T35);
    assert_eq!(data.vdr_rpu_id.get(), 15);
    assert_eq!(
        (data.num_x_partitions_minus1, data.num_y_partitions_minus1),
        (2, 1)
    );
    assert_eq!(
        data.component_pivots[0]
            .pivot
            .iter()
            .map(|p| p.pivot_value)
            .collect::<Vec<_>>(),
        [0, 341, 682]
    );
    assert_eq!(
        data.nlq_pivots
            .unwrap()
            .nlq_pred_pivot
            .map(|p| p.nlq_pred_pivot_value),
        [0, 1023]
    );
    let Pieces::Complete(parameters) = &data.pieces else {
        panic!()
    };
    let [Piece::Polynomial(quad), Piece::Polynomial(line)] = parameters.curve[0].piece.as_slice()
    else {
        panic!()
    };
    let fixed = |integer, value| Coefficient {
        integer: Some(integer),
        value,
    };
    assert_eq!(quad.poly_coef, [fixed(-2, 3), fixed(1, 2), fixed(0, 7)]);
    assert_eq!(line.poly_coef, [fixed(0, 0), fixed(-1, 5)]);
    let [Piece::Mmr(mmr)] = parameters.curve[1].piece.as_slice() else {
        panic!()
    };
    assert_eq!(mmr.mmr_constant, fixed(-3, 13));
    assert_eq!(mmr.order.len(), 1);
    for (i, v) in mmr.order[0].mmr_coef.iter().enumerate() {
        assert_eq!(*v, fixed(i as i64 - 3, i as u32 + 7));
    }
    let nlq = &parameters.nlq.as_ref().unwrap()[2];
    let unsigned = |integer, value| Coefficient {
        integer: Some(integer),
        value,
    };
    assert_eq!(nlq.nlq_offset, 254);
    assert_eq!(nlq.vdr_in_max, unsigned(3, 7));
    assert_eq!(nlq.linear_deadzone_slope, unsigned(0, 8));
    assert_eq!(nlq.linear_deadzone_threshold, unsigned(0, 9));
    for (tree, start) in trees.iter().zip([BitPos::new(36, 6), BitPos::new(47, 2)]) {
        let mapping = tree.find_by_path("rpu_data_mapping").unwrap();
        let pieces = tree.find_by_path("rpu_data_mapping.pieces").unwrap();
        let nlq = tree.find_by_path("nlq[0]").unwrap();
        assert_eq!(pieces.span.end, nlq.span.start);
        assert_eq!(nlq.parent, Some(mapping.id));
        let node = tree
            .find_by_path("curve[1].piece[0].order[0].mmr_coef[0].value")
            .unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(7));
        assert_eq!(node.span.effective_bits, 13);
        assert_eq!(node.span.start, start);
        assert_eq!(tree.node_at_bit(start), BitHit::Node(node.id));
        let end = tree
            .find_by_path("nlq[2].linear_deadzone_threshold.value")
            .unwrap();
        assert_eq!(end.value, SyntaxValue::UInt(9));
    }
}

#[test]
fn floating_values_retain_bit_patterns_across_emulation_prevention() {
    let (data, trees) = both(FLOAT, FLOAT_T35);
    assert!(data.nlq_pivots.is_none());
    let Pieces::Complete(parameters) = &data.pieces else {
        panic!()
    };
    assert!(parameters.nlq.is_none());
    let Piece::Polynomial(quad) = &parameters.curve[0].piece[0] else {
        panic!()
    };
    assert_eq!(
        quad.poly_coef[0],
        Coefficient {
            integer: None,
            value: 0x8000_0000
        }
    );
    for (tree, start) in trees.iter().zip([BitPos::new(19, 3), BitPos::new(29, 7)]) {
        let node = tree
            .find_by_path("curve[0].piece[0].poly_coef[0].value")
            .unwrap();
        assert_eq!(node.span.start, start);
        assert_eq!(node.value, SyntaxValue::UInt(0x8000_0000));
        assert!(node.span.has_emulation_prevention());
        assert_eq!(node.span.effective_bits, 32);
        assert_eq!(tree.node_at_bit(start), BitHit::Node(node.id));
        assert!(tree.find_by_path("poly_coef[0].integer").is_none());
    }
}

#[test]
fn invalid_codes_fail_at_their_field_before_the_checksum() {
    for (offset, bytes, path) in [
        (9, &[0x3a][..], "vdr_rpu_id"),
        (9, &[0x0a, 0x80], "mapping_color_space"),
        (9, &[0x14, 0x80], "mapping_chroma_format_idc"),
        (9, &[0x18, 0x90], "num_pivots_minus2"),
        (19, &[0x20], "nlq_method_idc"),
        (22, &[0xd3], "mapping_idc"),
        (23, &[0x94], "poly_order_minus1"),
        (33, &[0x56], "mmr_order_minus1"),
        (75, &[0x27], "alignment_zero_bit"),
    ] {
        let mut nal = FIXED.to_vec();
        nal[offset..offset + bytes.len()].copy_from_slice(bytes);
        let report = dovi::inspect_nalu(&nal);
        assert_eq!(
            std::mem::discriminant(&report.parsed.unwrap_err()),
            std::mem::discriminant(&dovi::decode_nalu(&nal).unwrap_err()),
            "{path}"
        );
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(node.status, NodeStatus::Invalid, "{path}");
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert_eq!(report.tree.diagnostics[0].span, node.span);
        assert!(report.tree.find_by_path("rpu_data_crc32").is_none());
    }
}

#[test]
fn limited_mapping_does_not_borrow_checksum_bits() {
    // Replace the suffix with the correct CRC and terminator for this prefix.
    let short = [&FIXED[..38], &[0x8d, 0x02, 0xdc, 0x2a, 0x80]].concat();
    let report = dovi::inspect_nalu(&short);
    assert!(report.parsed.is_err() && dovi::decode_nalu(&short).is_err());
    let term = report.tree.find_by_path("mmr_coef[0].value").unwrap();
    assert_eq!(term.status, NodeStatus::Truncated);
    assert_eq!(term.span.start, BitPos::new(36, 6));
    assert_eq!(term.span.end, BitPos::from_byte(38));
    assert_eq!(report.tree.diagnostics[0].span, term.span);
    assert!(report.tree.find_by_path("rpu_data_crc32").is_none());
}

#[test]
fn unresolved_syntax_retains_its_own_range_and_still_checks_integrity() {
    let missing = &[
        0x19, 0x08, 0x09, 0x08, 0x00, 0x80, 0x44, 0xb7, 0x3a, 0xf1, 0x80,
    ];
    let interpolation = &[
        0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x42, 0x02, 0x1a, 0x00, 0x15, 0x5a, 0xaa, 0x00,
        0x7f, 0xf0, 0x03, 0xff, 0x00, 0x07, 0xfe, 0xd7, 0x28, 0x00, 0x59, 0x60, 0xed, 0x65, 0x80,
    ];
    let extra = [&FIXED[..76], &[0x55, 0x3f, 0xcb, 0x71, 0x26, 0x80]].concat();
    for (nal, name, length) in [
        (&missing[..], "missing_sequence_data", 12),
        (&interpolation[..], "unsupported_linear_interpolation", 16),
        (&extra[..], "additional_data", 8),
    ] {
        let report = dovi::inspect_nalu(nal);
        assert_eq!(
            report.parsed.as_ref().unwrap(),
            &dovi::decode_nalu(nal).unwrap()
        );
        let node = report.tree.find_by_path(name).unwrap();
        assert!(node.is_opaque());
        assert_eq!(node.span.effective_bits, length);
        assert_eq!(report.tree.coverage().opaque_ranges, 1);
        assert_eq!(
            node.span.end,
            report
                .tree
                .find_by_path("rpu_data_crc32")
                .unwrap()
                .span
                .start
        );
        continuous(&report.tree);
        match mapping(report.parsed.unwrap()) {
            Mapping::MissingSequence { remaining_bits } => {
                assert_eq!(nal, missing);
                assert_eq!(remaining_bits, length);
            }
            Mapping::Inline(data) => match data.pieces {
                Pieces::Interpolation {
                    component,
                    remaining_bits,
                    ..
                } => {
                    assert_eq!(nal, interpolation);
                    assert_eq!(component, 0);
                    assert_eq!(remaining_bits, length);
                }
                Pieces::Complete(_) => assert_eq!(nal, extra),
            },
            Mapping::Previous(_) => panic!(),
        }
        let mut damaged = nal.to_vec();
        damaged[nal.len() - 2] ^= 1;
        let report = dovi::inspect_nalu(&damaged);
        assert!(report.parsed.is_err());
        assert_eq!(
            report.tree.find_by_path("rpu_data_crc32").unwrap().status,
            NodeStatus::Invalid
        );
    }
}

#[test]
fn an_interrupted_curve_does_not_claim_the_following_display_syntax() {
    // The DM flag is set. The unknown interpolation suffix, any following
    // display syntax and padding have no independently locatable boundary.
    let input = [
        0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x42, 0x82, 0x1a, 0x00, 0x15, 0x5a, 0xaa, 0x00,
        0x7f, 0xf0, 0x03, 0xff, 0x00, 0x07, 0xfe, 0xd7, 0x28, 0x00, 0xaa, 0x63, 0x7b, 0xf4, 0x27,
        0x80,
    ];
    let report = dovi::inspect_nalu(&input);
    assert_eq!(report.parsed.unwrap(), dovi::decode_nalu(&input).unwrap());
    let tree = &report.tree;
    continuous(tree);
    let map = tree.find_by_path("rpu_data_mapping").unwrap();
    let flag = tree.find_by_path("linear_interp_flag").unwrap();
    let tail = tree
        .find_by_path("unsupported_linear_interpolation")
        .unwrap();
    assert_eq!(map.span.end, flag.span.end);
    assert_eq!(map.parent, tail.parent);
    assert_eq!(tail.span.start, map.span.end);
    assert_eq!(tail.span.effective_bits, 24);
    assert_eq!(
        tail.span.end,
        tree.find_by_path("rpu_data_crc32").unwrap().span.start
    );
    assert!(tail.is_opaque());
}
