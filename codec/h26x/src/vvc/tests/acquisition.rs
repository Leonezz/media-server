//! Independently packed H.274 §8.20.1 vectors.
use super::*;
use crate::{VvcCameraExponent, VvcExtrinsicView};
use wire_codec::{BitWrite, MsbBitWriter};

// Two cameras share one set of intrinsic parameters. Precisions 2, 31,
// 0 give mantissa widths 2, 0, 1, 1, 31. An EPB splits the last field.
const SHARED: &[u8] = &[
    179, 12, 0x95, 0x82, 9, 0xfe, 0, 0x0c, 0x1b, 0xee, 0, 0, 3, 0, 0x30, 0x80,
];

#[test]
fn acquisition_keeps_the_physical_mantissa_and_skips_absent_bits() {
    let (sei, tree) = valid(Prefix, SHARED);
    assert_eq!(sei.messages[0].interpreted_bits, 91);
    let VvcSeiPayload::MultiviewAcquisitionInfo(info) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(info.num_views_minus1, 1);
    let params = info.intrinsic.as_ref().unwrap();
    assert!(params.intrinsic_params_equal_flag && info.extrinsic.is_none());
    assert_eq!(params.views.len(), 1);
    assert_eq!(info.intrinsic_view(0), info.intrinsic_view(1));
    assert!(info.intrinsic_view(2).is_none());
    let first = info.intrinsic_view(0).unwrap();
    assert_eq!(first.mantissa_focal_length_x, 3);
    assert!(first.sign_focal_length_y);
    assert_eq!(first.mantissa_focal_length_y, 0);
    assert_eq!(
        first.exponent_principal_point_x,
        VvcCameraExponent::Specified(0)
    );
    assert_eq!(first.mantissa_principal_point_x, 1);
    assert_eq!(first.mantissa_principal_point_y, 1);
    assert_eq!(first.mantissa_skew_factor, 0x7000_0001);
    let m = node(&tree, "intrinsic.view[0].mantissa_skew_factor");
    assert_eq!(m.value, SyntaxValue::UInt(0x7000_0001));
    assert_eq!(m.span.start, BitPos::new(9, 4));
    assert_eq!(m.span.end, BitPos::new(14, 3));
    assert_eq!(m.span.effective_bits, 31);
    assert_eq!(tree.node_at_bit(m.span.start), BitHit::Node(m.id));
    assert_eq!(
        tree.node_at_bit(BitPos::new(12, 0)),
        BitHit::EmulationPreventionByte {
            byte: 12,
            enclosing_node: Some(m.id)
        }
    );
    assert!(tree.find_by_path("mantissa_focal_length_y").is_none());
    assert!(
        m.semantics()
            .refs()
            .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some("8.20.1"))
    );
    assert!(matches!(
        valid(Suffix, SHARED).0.messages[0].data,
        SeiData::Opaque
    ));
}

#[test]
fn nested_matrix_indices_and_full_precision_survive_reserved_exponents() {
    // Two separate intrinsics. Rotation precision 31, translation 0.
    // Camera 0 has a 62-bit mantissa. Camera 1 uses code 63 in its
    // rotation and translation, with a complete third row afterwards.
    let ebsp = [
        179, 57, 0xd3, 0x9e, 0x3e, 0x78, 0xf9, 0xeb, 0xd7, 0xef, 0x5f, 0xbc, 0x08, 0x3f, 0xa0, 0,
        0, 3, 0, 0, 3, 0, 0, 3, 1, 2, 4, 0x1f, 2, 4, 3, 7, 0xc1, 0, 0xc0, 0x40, 0x3f, 1, 5, 8,
        0xbf, 5, 8, 0x7f, 0, 0, 3, 0, 0, 3, 0, 0, 3, 0, 0x0b, 0xf8, 0, 0, 3, 0, 0x2c, 0x22, 0x18,
        0x88, 0x17, 0xe0, 147, 1, 18, 0x80,
    ];
    let (sei, tree) = valid(Prefix, &ebsp);
    assert_eq!(sei.messages[0].interpreted_bits, 450);
    assert_eq!(sei.messages[1].rbsp_offset, 61);
    assert!(matches!(
        codec(&sei, 1),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
    let VvcSeiPayload::MultiviewAcquisitionInfo(info) = codec(&sei, 0) else {
        panic!()
    };
    assert!(!info.intrinsic_view(0).unwrap().sign_focal_length_x);
    assert!(info.intrinsic_view(1).unwrap().sign_focal_length_x);
    let params = info.extrinsic.as_ref().unwrap();
    assert_eq!(params.views.len(), 2);
    let [a, b] = params.views.as_ref() else {
        panic!()
    };
    assert!(a.rotation_specified() && a.translation_specified());
    assert!(a.rows[0].columns[0].sign_r);
    assert_eq!(a.rows[0].columns[0].mantissa_r, 0x2000_0000_0000_0001);
    assert!(!b.rotation_specified() && !b.translation_specified());
    assert_eq!(
        b.rows[1].columns[2].exponent_r,
        VvcCameraExponent::Unspecified
    );
    assert_eq!(b.rows[1].columns[2].mantissa_r, 0x4000_0000_0000_0002);
    assert_eq!(b.rows[1].exponent_t, VvcCameraExponent::Unspecified);
    assert_eq!(b.rows[1].mantissa_t, 5);
    assert_eq!(b.rows[2].exponent_t, VvcCameraExponent::Specified(31));
    assert!(b.rows[2].sign_t);
    let r = node(&tree, "extrinsic.view[0].row[0].column[0].mantissa_r");
    assert_eq!(r.span.start, BitPos::new(14, 2));
    assert_eq!(r.span.effective_bits, 62);
    let r = node(&tree, "extrinsic.view[1].row[1].column[2].mantissa_r");
    assert_eq!(r.span.start, BitPos::new(43, 7));
    assert_eq!(r.span.effective_bits, 63);
    assert_eq!(tree.node_at_bit(r.span.start), BitHit::Node(r.id));
    let t = node(&tree, "extrinsic.view[1].row[1].mantissa_t");
    assert_eq!(t.value, SyntaxValue::UInt(5));
    assert_eq!(t.span.effective_bits, 32);
    assert_eq!(tree.node_at_bit(t.span.start), BitHit::Node(t.id));
}

#[test]
fn a_reserved_intrinsic_exponent_preserves_the_other_components() {
    // VTM 24.0 also reports all three 32-bit mantissas as 2309737967
    // when this message follows the one-view SDI [208, 3, 2, 0, 16].
    let raw = [
        179, 18, 0xae, 0xfe, 0x26, 0xaf, 0x37, 0xbc, 0xf1, 0xe7, 0xf1, 0x35, 0x79, 0xbd, 0xef,
        0xe2, 0x6a, 0xf3, 0x7b, 0xe0, 0x80,
    ];
    let (sei, _) = valid(Prefix, &raw);
    let VvcSeiPayload::MultiviewAcquisitionInfo(info) = codec(&sei, 0) else {
        panic!()
    };
    let v = info.intrinsic_view(0).unwrap();
    assert_eq!(v.exponent_focal_length_x, VvcCameraExponent::Unspecified);
    assert_eq!(v.exponent_focal_length_y, VvcCameraExponent::Specified(30));
    assert_eq!(v.exponent_principal_point_y, VvcCameraExponent::Unspecified);
    assert_eq!(v.exponent_skew_factor, VvcCameraExponent::Unspecified);
    assert_eq!(v.mantissa_skew_factor, 0x89ab_cdef);
}

#[test]
fn acquisition_prefixes_end_on_an_actual_parameter_boundary() {
    let body = wire_codec::ebsp::unescape_ebsp_to_rbsp(&SHARED[2..SHARED.len() - 1]);
    for (bits, expected) in [
        (5, true),
        (19, false),
        (20, true),
        (28, true),
        (29, false),
        (30, true),
        (37, true),
        (60, true),
        (90, false),
        (91, true),
    ] {
        let n = u8::div_ceil(bits, 8);
        let mut prefix = vec![201, 5 + n, 0, 179, 0, 0, bits - 1];
        prefix.extend(&body[..usize::from(n)]);
        // H.266 D.9.1 pads incomplete prefix bytes with ones.
        if !bits.is_multiple_of(8) {
            *prefix.last_mut().unwrap() |= u8::MAX >> (bits % 8);
        }
        prefix.push(0x80);
        let result = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(prefix))
            .parsed
            .unwrap();
        assert_eq!(
            matches!(codec(&result, 0), VvcSeiPayload::PrefixIndication(_)),
            expected,
            "{bits}"
        );
        // The D.9 description does not instantiate an MAI declaration.
        assert!(
            !result
                .declarations()
                .any(|(_, _, d)| matches!(d, VvcSeiDeclaration::MultiviewAcquisitionInfo { .. }))
        );
    }
}

#[test]
fn invalid_precisions_and_view_counts_end_at_the_payload_boundary() {
    for (data, field) in [
        (&[0xa0, 0x43][..], "prec_focal_length"),
        (&[0xa8, 0x21], "prec_principal_point"),
        (&[0xac, 0x10, 0xc0], "prec_skew_factor"),
        (&[0x60, 0x86], "prec_rotation_param"),
        (&[0x70, 0x43], "prec_translation_param"),
        (&[0, 0x83], "num_views_minus1"),
    ] {
        let mut raw = vec![179, data.len() as u8];
        raw.extend(data);
        raw.extend([147, 1, 18, 0x80]);
        let report = inspect(Prefix, &raw);
        let sei = report.parsed.unwrap();
        assert!(matches!(
            codec(&sei, 0),
            VvcSeiPayload::Invalid(VvcSeiIssue::Invalid(_))
        ));
        let bad = node(&report.tree, field);
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert_eq!(report.tree.diagnostics[0].node_id, bad.id);
        assert_eq!(report.tree.diagnostics[0].span, bad.span);
        assert!(matches!(
            codec(&sei, 1),
            VvcSeiPayload::AlternativeTransfer(_)
        ));
    }
    let mut truncated = SHARED[..SHARED.len() - 2].to_vec();
    truncated[1] -= 1;
    truncated.extend([147, 1, 18, 0x80]);
    let report = inspect(Prefix, &truncated);
    let sei = report.parsed.unwrap();
    assert!(matches!(
        codec(&sei, 0),
        VvcSeiPayload::Invalid(VvcSeiIssue::Truncated)
    ));
    assert_eq!(
        node(&report.tree, "mantissa_skew_factor").status,
        NodeStatus::Truncated
    );
    assert!(matches!(
        codec(&sei, 1),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
}

#[test]
fn sixty_four_cameras_charge_only_the_arrays_actually_retained() {
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 1).unwrap(); // extrinsic only
    b.write_ue(63).unwrap();
    b.write_ue(0).unwrap();
    b.write_ue(0).unwrap();
    for _ in 0..64 * 3 * 4 {
        b.write_bits(7, 0).unwrap();
    }
    b.write_bit(true);
    let data = b.into_vec();
    let mut msg = vec![179, 0xff, 0xff, u8::try_from(data.len() - 510).unwrap()];
    msg.extend(data);
    let bytes = 64 * size_of::<VvcExtrinsicView>();
    let n = MAX_SEI_DETAIL_HEAP_BYTES / bytes;
    let mut raw = msg.repeat(n + 1);
    raw.push(0x80);
    let sei = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    assert_eq!(sei.messages.len(), n);
    assert_eq!(sei.omitted_messages, 1);
    assert_eq!(sei.declarations().count(), n + 1);
    assert_eq!(
        sei.retained_heap_bytes(),
        buffer_bytes(&sei.messages)
            + n * bytes
            + buffer_bytes(&sei.omitted_pu_payloads)
            + buffer_bytes(&sei.omitted_declarations)
    );
    let VvcSeiPayload::MultiviewAcquisitionInfo(info) = codec(&sei, 0) else {
        panic!()
    };
    assert!(info.intrinsic.is_none());
    assert_eq!(info.extrinsic.unwrap().views.len(), 64);
}
