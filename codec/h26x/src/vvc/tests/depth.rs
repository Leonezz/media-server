//! Independently packed H.274 §8.22.1 vectors.
use super::*;
use crate::{VvcDepthExponent, VvcDepthParameter, VvcDepthRepresentationType};
use wire_codec::{BitWrite, MsbBitWriter};

// Four parameters with 32, 2, 3 and 1 mantissa bits. The first spans
// an emulation prevention byte. Two interior points include ue(v) 65535.
const FULL: &[u8] = &[
    177, 20, 0xf2, 0, 0x10, 2, 3, 0xe0, 0, 0, 3, 0, 0xef, 0xe1, 0xa7, 0x85, 0x5f, 0x81, 0x48, 0, 2,
    0, 1, 0x80,
];

fn depth(messages: &VvcSeiMessages, i: usize) -> VvcDepthRepresentationInfo {
    let VvcSeiPayload::DepthRepresentationInfo(info) = codec(messages, i) else {
        panic!()
    };
    info
}

#[test]
fn depth_parameters_and_deviations_preserve_bit_positions() {
    let (sei, tree) = valid(Prefix, FULL);
    let info = depth(&sei, 0);
    assert_eq!(sei.messages[0].interpreted_bits, 159);
    assert_eq!(
        info.depth_representation_type,
        VvcDepthRepresentationType::NonlinearDisparity
    );
    assert_eq!(info.disparity_ref_view_id, Some(1023));
    assert_eq!(info.z_near.value(), Some(-7.0 * 2f64.powi(-62)));
    assert_eq!(info.z_far.value(), None);
    let VvcDepthParameter::Present(far) = info.z_far else {
        panic!()
    };
    assert_eq!(far.da_exponent, VvcDepthExponent::Unspecified);
    assert_eq!((far.da_mantissa_len_minus1, far.da_mantissa), (1, 2));
    assert_eq!(info.d_min.value(), Some(-0.8125));
    assert_eq!(info.d_max.value(), Some(1.5 * 2f64.powi(95)));
    assert_eq!(&*info.depth_nonlinear_representation_model, &[1, 65535]);
    assert!((0..=4).map(|i| info.nonlinear_deviation(i)).eq([
        Some(0),
        Some(1),
        Some(65535),
        Some(0),
        None
    ]));
    for (path, byte, bit, bits, expected, clause) in [
        ("depth_representation_type", 2, 4, 5, 3, "8.22.1"),
        ("disparity_ref_view_id", 3, 1, 21, 1023, "8.22.1"),
        ("z_near.da_mantissa", 7, 3, 32, 7, "8.22.1.1"),
        ("z_far.da_exponent", 12, 4, 7, 127, "8.22.1.1"),
        ("d_min.da_mantissa_len_minus1", 15, 2, 5, 2, "8.22.1.1"),
        ("d_max.da_mantissa", 17, 7, 1, 1, "8.22.1.1"),
        (
            "depth_nonlinear_representation_num_minus1",
            18,
            0,
            3,
            1,
            "8.22.1",
        ),
        (
            "point[2].depth_nonlinear_representation_model",
            18,
            6,
            33,
            65535,
            "8.22.1",
        ),
    ] {
        let item = node(&tree, path);
        assert_eq!(item.span.start, BitPos::new(byte, bit));
        assert_eq!(item.span.effective_bits, bits);
        assert_eq!(item.value, SyntaxValue::UInt(expected));
        assert_eq!(tree.node_at_bit(item.span.start), BitHit::Node(item.id));
        assert!(
            item.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some(clause))
        );
    }
    let crossing = node(&tree, "z_near.da_mantissa");
    assert_eq!(crossing.span.end, BitPos::new(12, 3));
    assert_eq!(
        tree.node_at_bit(BitPos::new(10, 0)),
        BitHit::EmulationPreventionByte {
            byte: 10,
            enclosing_node: Some(crossing.id)
        }
    );
    assert_eq!(
        node(&tree, "d_min.da_sign_flag").value,
        SyntaxValue::Bool(true)
    );
    assert_eq!(node(&tree, "d_max_flag").value, SyntaxValue::Bool(true));
    assert!(tree.find_by_path("point[0]").is_none());
    let (suffix, _) = valid(Suffix, FULL);
    assert!(matches!(suffix.messages[0].data, SeiData::Opaque));
    assert!(suffix.declarations().next().is_none());
}

#[test]
fn depth_reserved_types_ignore_only_the_remainder_of_the_current_message() {
    // All flags set, no reference or parameter can be read. The last zero
    // octet is opaque and need not contain a payload alignment bit.
    let (sei, tree) = valid(
        Prefix,
        &[
            177, 3, 0xf2, 0x80, 0, 177, 2, 0xf0, 0x80, 177, 1, 0x0c, 0x80,
        ],
    );
    for (i, t, n) in [(0, 4, 9), (1, 15, 13)] {
        let info = depth(&sei, i);
        assert_eq!(
            info.depth_representation_type,
            VvcDepthRepresentationType::Reserved(t)
        );
        assert_eq!(info.disparity_ref_view_id, None);
        assert_eq!(
            [info.z_near, info.z_far, info.d_min, info.d_max],
            [VvcDepthParameter::Ignored; 4]
        );
        assert_eq!(sei.messages[i].interpreted_bits, n);
    }
    assert_eq!(
        node(&tree, "message[0].payload.payload_bits")
            .span
            .effective_bits,
        7
    );
    assert_eq!(
        node(&tree, "message[0].payload.payload_bytes")
            .span
            .byte_range(),
        4..5
    );
    let info = depth(&sei, 2);
    assert_eq!(
        info.depth_representation_type,
        VvcDepthRepresentationType::InverseZ
    );
    assert_eq!(info.z_near, VvcDepthParameter::Absent);
    assert_eq!(info.nonlinear_deviation(0), None);
    assert!(tree.find_by_path("da_sign_flag").is_none());
    assert_eq!(sei.declarations().count(), 3);
}

#[test]
fn depth_fields_are_selected_by_presence_and_not_by_projection_type() {
    let (sei, _) = valid(
        Prefix,
        &[
            177, 3, 0x15, 0x9f, 2, 177, 13, 0xc7, 1, 0xf0, 0, 0, 3, 0, 7, 0xef, 0xff, 0xff, 0xff,
            0xff, 0xc0, 0x80,
        ],
    );
    let a = depth(&sei, 0);
    assert_eq!(
        a.depth_representation_type,
        VvcDepthRepresentationType::Disparity
    );
    assert_eq!(a.disparity_ref_view_id, Some(0));
    assert_eq!(a.d_min, VvcDepthParameter::Absent);
    assert_eq!(a.d_max.value(), Some(-1.0));
    let b = depth(&sei, 1);
    assert_eq!(b.depth_representation_type, VvcDepthRepresentationType::Z);
    assert_eq!(b.disparity_ref_view_id, None);
    assert!(b.z_near.value().unwrap().is_sign_negative());
    assert_eq!(
        b.z_far.value(),
        Some((2.0 - 2f64.powi(-32)) * 2f64.powi(95))
    );
}

#[test]
fn depth_field_errors_do_not_consume_the_next_message() {
    for (bytes, field) in [
        (&[0, 0x8c][..], "depth_representation_type"),
        (&[0x14, 0, 0x40, 0x18], "disparity_ref_view_id"),
        (&[2, 1, 2], "depth_nonlinear_representation_num_minus1"),
        (
            &[2, 0x40, 0, 0x20, 0, 0x30],
            "point[1].depth_nonlinear_representation_model",
        ),
    ] {
        let mut raw = vec![177, bytes.len() as u8];
        raw.extend(bytes);
        raw.extend([147, 1, 18, 0x80]);
        let report = inspect(Prefix, &raw);
        let values = report.parsed.unwrap();
        assert!(matches!(
            codec(&values, 0),
            VvcSeiPayload::Invalid(VvcSeiIssue::Invalid(_))
        ));
        let item = node(&report.tree, field);
        assert_eq!(item.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert_eq!(report.tree.diagnostics[0].node_id, item.id);
        assert_eq!(report.tree.diagnostics[0].span, item.span);
        assert!(matches!(
            codec(&values, 1),
            VvcSeiPayload::AlternativeTransfer(_)
        ));
        assert!(values.declarations().next().is_none());
    }
    let mut truncated = FULL[..FULL.len() - 2].to_vec();
    truncated[1] -= 1;
    truncated.extend([147, 1, 18, 0x80]);
    let report = inspect(Prefix, &truncated);
    let values = report.parsed.unwrap();
    assert!(matches!(
        codec(&values, 0),
        VvcSeiPayload::Invalid(VvcSeiIssue::Truncated)
    ));
    assert_eq!(
        node(
            &report.tree,
            "point[2].depth_nonlinear_representation_model"
        )
        .status,
        NodeStatus::Truncated
    );
    assert!(matches!(
        codec(&values, 1),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
}

#[test]
fn depth_prefixes_end_on_syntax_boundaries_or_in_an_ignored_tail() {
    let body = wire_codec::ebsp::unescape_ebsp_to_rbsp(&FULL[2..FULL.len() - 1]);
    for (bits, expected) in [
        (1, true),
        (4, true),
        (8, false),
        (9, true),
        (29, false),
        (30, true),
        (31, true),
        (37, false),
        (43, true),
        (74, false),
        (75, true),
        (126, true),
        (158, false),
        (159, true),
        (160, false),
        (255, true),
    ] {
        let n = u8::div_ceil(bits, 8);
        let mut raw = vec![201, 5 + n, 0, 177, 0, 0, bits - 1];
        if bits == 255 {
            raw.extend([0xf2, 0xa5]);
            raw.resize(7 + n as usize, 0x5c);
        } else {
            raw.extend(&body[..usize::from(n)]);
        }
        if !bits.is_multiple_of(8) {
            *raw.last_mut().unwrap() |= u8::MAX >> (bits % 8);
        }
        raw.push(0x80);
        let values = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw))
            .parsed
            .unwrap();
        assert_eq!(
            matches!(codec(&values, 0), VvcSeiPayload::PrefixIndication(_)),
            expected,
            "{bits}"
        );
        assert!(
            !values
                .declarations()
                .any(|(_, _, v)| matches!(v, VvcSeiDeclaration::DepthRepresentationInfo { .. }))
        );
    }
}

#[test]
fn depth_model_has_at_most_sixty_three_transmitted_deviations() {
    let mut b = MsbBitWriter::new();
    b.write_bits(4, 0).unwrap();
    b.write_ue(3).unwrap();
    b.write_ue(62).unwrap();
    for _ in 0..63 {
        b.write_ue(65535).unwrap();
    }
    b.write_bit(true);
    let bytes = b.into_vec();
    assert_eq!(bytes.len(), 263);
    let mut msg = vec![177, 255, 8];
    msg.extend(bytes);
    msg.push(0x80);
    let (sei, _) = valid(Prefix, &rbsp_vec_to_ebsp_bytes(msg));
    let info = depth(&sei, 0);
    assert_eq!(info.depth_nonlinear_representation_model.len(), 63);
    assert_eq!(info.nonlinear_deviation(63), Some(65535));
    assert_eq!(info.nonlinear_deviation(64), Some(0));
    assert_eq!(info.nonlinear_deviation(usize::MAX), None);
    assert_eq!(
        sei.retained_heap_bytes(),
        buffer_bytes(&sei.messages) + 63 * size_of::<u16>()
    );
}

#[test]
fn depth_binding_keeps_the_first_usable_update_per_scope_after_the_detail_limit() {
    let direct = [177, 1, 0x0c];
    // Two messages in one wrapper apply to layer 0 plus 3.
    let pair = [&[133, 8, 8, 0x34][..], &direct, &direct].concat();
    // Subpicture ID 3 on layer 0, then an all-layers wrapper.
    let scoped = [133, 5, 0x5a, 0xe0, 177, 1, 0x0c];
    let all = [133, 4, 0x30, 177, 1, 0x0c];
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x59].repeat(skip);
        let base = raw.len() as u32;
        raw.extend([177, 2, 0, 0x8c]); // Invalid type, cannot claim a target.
        raw.extend(direct);
        raw.extend(&pair);
        raw.extend(scoped);
        raw.extend(all);
        raw.extend(all);
        raw.push(0x80);
        let messages = inspect(Prefix, &raw).parsed.unwrap();
        let bindings: Vec<_> = messages
            .layer_payloads(0)
            .filter_map(|(header, offset, layers, ids)| {
                let info = messages.depth_representation_at(header, offset)?;
                assert_eq!(
                    info.depth_representation_type,
                    VvcDepthRepresentationType::InverseZ
                );
                Some((offset - base, layers & 15, ids.to_vec()))
            })
            .collect();
        let mut expected = vec![(6, 1, vec![]), (13, 9, vec![])];
        if skip == 0 {
            expected.push((16, 9, vec![]));
        }
        expected.extend([(23, 1, vec![3]), (29, 15, vec![])]);
        if skip == 0 {
            expected.push((35, 15, vec![]));
        }
        assert_eq!(bindings, expected);
        assert_eq!(messages.declarations().count(), 6);
        assert_eq!(messages.omitted_depth.is_some(), skip != 0);
    }
}
