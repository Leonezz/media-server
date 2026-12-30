//! Independently packed examples for H.266 D.6, C.6 and C.7.

use super::*;

// NAL HRD alone, single-bit fields, one schedule and initial delay 1.
const SLI: &[u8] = &[203, 4, 1, 0, 0, 64];
const BP: &[u8] = &[0, 4, 0x80, 0, 0, 0xc8];
const NESTED_BP: &[u8] = &[133, 7, 0xb8, 0, 4, 0x80, 0, 0, 0xc8];
// A 16-bit CPB delta straddles an emulation-prevention byte.
const BP_PT: &[u8] = &[
    133, 13, 0x95, 0x20, 0, 6, 0x80, 0xf0, 0, 0, 3, 1, 0x90, 1, 1, 0xe0,
];

fn nesting(sei: &VvcSeiMessages, index: usize) -> &VvcScalableNesting {
    let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = &sei.messages[index].data else {
        panic!(
            "expected scalable nesting at {index}, got {:?}",
            sei.messages[index].data
        )
    };
    sn
}

fn in_layer(placement: VvcSei, layer: u8, ebsp: &[u8]) -> InspectReport<VvcSeiMessages, SeiError> {
    let mut reader = ByteReader::from_slice(ebsp);
    let decoded = placement.read_in_layer(&mut reader, Sei::<()>::F.payload_bytes, layer);
    assert!(reader.is_empty());
    let report = inspect_rbsp(Sei::<()>::SCHEMA.root, ebsp, |c| {
        placement.read_rbsp(c, ebsp, Some(layer), None)
    });
    assert_eq!(
        decoded.as_ref().map_err(ToString::to_string),
        report.parsed.as_ref().map_err(ToString::to_string)
    );
    report
}

#[test]
fn crei_coverage_survives_omission_and_only_counts_decoded_messages() {
    // D.6.1. The explicit list adds layer 5 to layer 2. The next
    // wrapper selects subpicture 3 of the containing layer alone.
    let explicit = &[133, 4, 0x08, 0x58, 207, 0];
    let subpic = &[133, 4, 0x5a, 0xe0, 207, 0];
    let both = (1 << 2) | (1 << 5);
    for (body, mask) in [
        (&[207, 0][..], 1 << 2),
        (&[207, 1, 0x60], 1 << 2), // ignored reserved extension, D.2.2
        (&[133, 3, 0x30, 207, 0], u64::MAX << 2),
        (&explicit[..], both),
        (&subpic[..], 1 << 2),
    ] {
        let raw = [body, &[0x80]].concat();
        let (values, _) = valid_report(in_layer(Prefix, 2, &raw), &raw);
        assert_eq!(values.constrained_rasl_layers(2), mask);
    }
    let mut late = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    late.extend(explicit);
    late.extend(subpic);
    late.extend([207, 0, 0x80]);
    let values = plain(Prefix, &late).unwrap();
    assert_eq!(values.omitted_messages, 3);
    assert_eq!(values.constrained_rasl_layers(2), both);

    // A reserved suffix, an invalid extension, or an invalid wrapper
    // with a valid first child cannot activate the CVS constraint.
    for (placement, raw) in [
        (Suffix, &[207, 0, 0x80][..]),
        (Prefix, &[207, 1, 0, 0x80]),
        (Prefix, &[133, 4, 0x30, 207, 0, 0, 0x80]),
    ] {
        let report = in_layer(placement, 2, raw);
        assert_eq!(report.parsed.unwrap().constrained_rasl_layers(2), 0);
    }
}

#[test]
fn nested_ols_deltas_and_child_offsets_share_the_original_ebsp() {
    // 10 010 1 010 010 0000 selects OLSs 0 and 2 and two SEI messages.
    // The first child's six-byte payload spans seven physical bytes.
    let ebsp = [BP_PT, &[0x80]].concat();
    let (sei, tree) = valid(Prefix, &ebsp);
    let sn = nesting(&sei, 0);
    assert_eq!(sn.ols_indices(), Some(&[0, 2][..]));
    assert!(sn.applies_to_ols(2));
    assert!(!sn.applies_to_ols(1));
    assert!(!sn.applies_to_layer(0, 0));
    assert!(sn.validate_ols_count(3).is_ok());
    assert!(sn.validate_ols_count(2).is_err());
    assert!(!sei.has_ols_timing() && sn.nested.has_ols_timing());
    assert!(!sei.has_vcl_associated() && !sn.nested.has_vcl_associated());
    assert_eq!(sei.messages[0].interpreted_bits, 104);
    assert_eq!(sn.nested.messages[0].rbsp_offset, 6);
    assert_eq!(sn.nested.messages[1].rbsp_offset, 14);
    assert_eq!(sn.nested.messages[1].data, SeiData::Opaque);
    assert_eq!(tree.ebsp_escapes, [10]);
    let delta = node(&tree, "scalable_nesting.ols[1].sn_ols_idx_delta_minus1");
    assert_eq!(delta.value, SyntaxValue::UInt(1));
    assert_eq!(
        (delta.span.start, delta.span.end),
        (BitPos::new(2, 6), BitPos::new(3, 1))
    );
    assert_eq!(tree.node_at_bit(delta.span.start), BitHit::Node(delta.id));
    assert!(
        delta
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::H266_V4 && r.clause == Some("Annex D.6.1"))
    );
    let absolute = node(&tree, "ols[1].nesting_ols_idx");
    assert_eq!(absolute.value, SyntaxValue::UInt(2));
    assert_eq!(absolute.span.effective_bits, 0);
    assert_eq!(
        node(&tree, "scalable_nesting.alignment[3].sn_zero_bit")
            .span
            .start,
        BitPos::new(3, 7)
    );
    let body = node(
        &tree,
        "scalable_nesting.message[0].payload.buffering_period.bp_cpb_removal_delay_delta_minus1",
    );
    assert_eq!(body.span.byte_range(), 8..12);
    assert_eq!(body.span.effective_bits, 16);
    assert_eq!(
        tree.node_at_bit(BitPos::new(10, 0)),
        BitHit::EmulationPreventionByte {
            byte: 10,
            enclosing_node: Some(body.id)
        }
    );
    assert_eq!(
        node(&tree, "scalable_nesting.message[1].payload_type")
            .meaning
            .as_deref(),
        Some("pic_timing")
    );
    assert_eq!(
        node(&tree, "rbsp_stop_one_bit").span.start,
        BitPos::new(16, 0)
    );

    // Step 8 is unconditional. Step 9c requires removal of an input VCL layer.
    for removed in [false, true] {
        assert_eq!(
            sei.extract_ols(&ebsp, 0, 1, &[0], removed, false).unwrap(),
            None
        );
    }
    assert!(matches!(
        sei.extract_ols(&ebsp, 0, 2, &[0, 1], false, false).unwrap(),
        Some(VvcSeiProjection::Original(_))
    ));
    let promoted = sei
        .extract_ols(&ebsp, 0, 2, &[0, 1], true, false)
        .unwrap()
        .unwrap();
    assert!(matches!(promoted, VvcSeiProjection::Promoted { .. }));
    assert_eq!(promoted.as_ref(), &ebsp[4..]);
    let (unwrapped, _) = valid(Prefix, promoted.as_ref());
    assert!(unwrapped.has_ols_timing());
    assert_eq!(unwrapped.messages.len(), 2);
    assert!(sei.extract_ols(&ebsp, 0, 2, &[0], true, true).is_err());
    assert!(
        sei.extract_ols(&ebsp[..5], 0, 2, &[0], true, false)
            .is_err()
    );
}

#[test]
fn explicit_layers_infer_index_zero_and_all_layers_start_at_the_nal_layer() {
    // Current layer 2 plus layers 4 and 3 (both greater than 2).
    let raw = [
        133, 12, 0x0c, 0x40, 0xd0, 147, 1, 16, 144, 4, 3, 0xe8, 1, 0x90, 0x80,
    ];
    let report = in_layer(Prefix, 2, &raw);
    assert!(report.tree.diagnostics.is_empty());
    let sei = report.parsed.unwrap();
    let sn = nesting(&sei, 0);
    assert_eq!(sn.additional_layer_ids(), Some(&[4, 3][..]));
    assert!(!sn.all_layers() && sn.ols_indices().is_none());
    for layer in 0..=5 {
        assert_eq!(sn.applies_to_layer(2, layer), (2..=4).contains(&layer));
    }
    assert!(sn.applies_to_subpicture(Some(12)));
    assert!(report.tree.find_by_path("layer[0]").is_none());
    let explicit = node(&report.tree, "layer[1].sn_layer_id");
    assert_eq!(explicit.span.start, BitPos::new(2, 6));
    assert_eq!(explicit.span.effective_bits, 6);
    assert_eq!(explicit.value, SyntaxValue::UInt(4));
    assert!(matches!(
        codec(&sn.nested, 0),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
    assert!(matches!(
        sn.nested.messages[1].data,
        SeiData::ContentLight(_)
    ));
    for layers in [&[2, 4][..], &[5]] {
        assert!(matches!(
            sei.extract_ols(&raw, 2, 0, layers, true, false).unwrap(),
            Some(VvcSeiProjection::Original(_))
        ));
    }
    assert_eq!(
        sei.extract_ols(&raw, 2, 0, &[4], true, false)
            .unwrap()
            .unwrap()
            .as_ref(),
        &raw[5..]
    );
    let wrong = in_layer(Prefix, 3, &raw);
    let invalid = node(&wrong.tree, "layer[2].sn_layer_id");
    assert_eq!(invalid.status, NodeStatus::Invalid);
    assert_eq!(wrong.tree.diagnostics[0].span, invalid.span);
    assert!(matches!(
        codec(&wrong.parsed.unwrap(), 0),
        VvcSeiPayload::Invalid(_)
    ));
    assert!(sei.extract_ols(&raw, 3, 0, &[4], true, false).is_err());

    for (selector, all) in [(0x18, false), (0x30, true)] {
        let body = [133, 4, selector, 147, 1, 18, 0x80];
        let (parsed, _) = valid(Prefix, &body);
        let sn = nesting(&parsed, 0);
        assert_eq!(sn.all_layers(), all);
        assert!(!parsed.has_vcl_associated() && sn.nested.has_vcl_associated());
        assert_eq!(
            sn.additional_layer_ids(),
            if all { None } else { Some(&[][..]) }
        );
        assert!(!sn.applies_to_layer(4, 3));
        assert!(sn.applies_to_layer(4, 4));
        assert_eq!(sn.applies_to_layer(4, 5), all);
    }
}

#[test]
fn subpicture_hash_is_local_until_the_selected_subpicture_is_extracted() {
    // 16-bit subpicture IDs 0x1234 and 0xabcd. The second child has a
    // bounded but short CRC and may not consume the following top-level hash.
    let raw = [
        133, 18, 0x68, 0x20, 0x24, 0x69, 0x57, 0x9a, 0x80, 132, 4, 1, 0x80, 0x12, 0x34, 132, 3, 1,
        0x80, 0x66, 132, 4, 1, 0x80, 0x56, 0x78, 0x80,
    ];
    let report = inspect(Suffix, &raw);
    let sei = report.parsed.unwrap();
    assert!(sei.picture_hashes().iter().eq([Crc(Monochrome(0x5678))]));
    let sn = nesting(&sei, 0);
    assert_eq!(sn.subpicture_id_bits(), Some(16));
    assert_eq!(sn.subpicture_ids(), Some(&[0x1234, 0xabcd][..]));
    assert!(sn.applies_to_subpicture(None));
    assert!(sn.applies_to_subpicture(Some(0xabcd)));
    assert!(!sn.applies_to_subpicture(Some(1)));
    assert!(
        sn.nested
            .picture_hashes()
            .iter()
            .eq([Crc(Monochrome(0x1234)), Invalid])
    );
    assert_eq!(
        codec(&sn.nested, 1),
        VvcSeiPayload::Invalid(VvcSeiIssue::Truncated)
    );
    let id = node(&report.tree, "subpicture[1].sn_subpic_id");
    assert_eq!(id.value, SyntaxValue::UInt(0xabcd));
    assert_eq!(id.span.effective_bits, 16);
    let bad = node(
        &report.tree,
        "scalable_nesting.message[1].payload.decoded_picture_hash.component[0].dph_sei_picture_crc",
    );
    assert_eq!(bad.status, NodeStatus::Truncated);
    assert_eq!(bad.span.byte_range(), 19..20);
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert_eq!(report.tree.diagnostics[0].node_id, bad.id);
    assert!(matches!(
        sei.extract_ols(&raw, 0, 0, &[0], true, false).unwrap(),
        Some(VvcSeiProjection::Original(_))
    ));
    // C.7 step 7a removes an entire NAL with a direct hash, including its wrappers.
    assert_eq!(
        sei.extract_subpictures(&raw, 0, 0, &[0], &[0xabcd], false)
            .unwrap(),
        None
    );
    let body = [&raw[..20], &[0x80]].concat();
    let wrapper = plain(Suffix, &body).unwrap();
    assert!(wrapper.picture_hashes().iter().next().is_none());
    assert_eq!(
        wrapper
            .extract_subpictures(&body, 0, 0, &[0], &[1], false)
            .unwrap(),
        None
    );
    let promoted = wrapper
        .extract_subpictures(&body, 0, 0, &[0], &[0x1234], false)
        .unwrap()
        .unwrap();
    assert_eq!(
        promoted.as_ref(),
        [132, 4, 1, 0x80, 0x12, 0x34, 132, 3, 1, 0x80, 0x66, 0x80]
    );
    let reparsed = inspect(Suffix, promoted.as_ref()).parsed.unwrap();
    assert_eq!(reparsed.picture_hashes(), sn.nested.picture_hashes());
}

#[test]
fn c6_replaces_the_whole_nal_and_reescapes_new_message_boundaries() {
    // The outer extension 0xb0 and the sibling ATC do not belong to the new NAL.
    // Two adjacent zero octets from one wrapper require an escape before the
    // type of the next wrapper's child after promotion.
    let raw = [
        147, 1, 16, 133, 6, 0x18, 42, 2, 0, 0, 0xb0, 133, 4, 0x30, 2, 1, 0x7e, 0x80,
    ];
    let (sei, tree) = valid(Prefix, &raw);
    assert_eq!(
        node(&tree, "reserved_payload_extension_data")
            .span
            .effective_bits,
        1
    );
    let output = sei
        .extract_ols(&raw, 0, 0, &[0], true, false)
        .unwrap()
        .unwrap();
    assert_eq!(output.as_ref(), [42, 2, 0, 0, 3, 2, 1, 0x7e, 0x80]);
    let VvcSeiProjection::Promoted { origins, .. } = &output else {
        panic!("expected promotion")
    };
    assert_eq!(
        (0..=7)
            .map(|i| origins.original_byte(i))
            .collect::<Vec<_>>(),
        [
            Some(6),
            Some(7),
            Some(8),
            Some(9),
            Some(14),
            Some(15),
            Some(16),
            None
        ]
    );
    assert_eq!(origins.original_byte(u32::MAX), None);
    let (parsed, tree) = valid(Prefix, output.as_ref());
    assert_eq!(parsed.messages.len(), 2);
    assert_eq!(tree.ebsp_escapes, [4]);
    assert_eq!(parsed.messages[1].header.kind, 2);
    assert_eq!(parsed.messages[1].rbsp_offset, 6);
    let mixed = [133, 4, 0xb8, 42, 1, 0x51, 133, 4, 0xaa, 42, 1, 0x52, 0x80];
    let (sei, _) = valid(Prefix, &mixed);
    for i in 0..3 {
        assert_eq!(
            sei.extract_ols(&mixed, 0, i, &[0], true, false).unwrap(),
            None
        );
    }
}

#[test]
fn an_empty_promoted_payload_belongs_to_its_size_field() {
    for following in [&[][..], &[133, 4, 0xb8, 1, 1, 0x80]] {
        let raw = [&[133, 3, 0xb8, 0, 0][..], following, &[0x80]].concat();
        let sei = plain(Prefix, &raw).unwrap();
        let Some(VvcSeiProjection::Promoted { ebsp, origins }) =
            sei.extract_ols(&raw, 0, 0, &[0], true, false).unwrap()
        else {
            panic!("expected OLS 0 promotion")
        };
        let promoted = plain(Prefix, &ebsp).unwrap();
        let (at, issue) = promoted
            .timing_groups()
            .next()
            .unwrap()
            .buffering_period_issue
            .unwrap();
        assert_eq!((at, issue), (2, VvcSeiIssue::Truncated));
        assert_eq!(
            origins.original_byte(at),
            (!following.is_empty()).then_some(8)
        );
        assert_eq!(origins.original_payload_start(at), Some(5));
        assert_eq!(origins.original_payload_start(0), None);
        assert_eq!(origins.original_payload_start(u32::MAX), None);
    }
}

fn invalid_wrapper(placement: VvcSei, payload: &[u8], field: &str) {
    let rbsp = [&[133, payload.len() as u8], payload, &[42, 1, 0x59, 0x80]].concat();
    let raw = rbsp_vec_to_ebsp_bytes(rbsp);
    let report = inspect(placement, &raw);
    let sei = report.parsed.unwrap();
    assert!(
        matches!(
            codec(&sei, 0),
            VvcSeiPayload::Invalid(VvcSeiIssue::Invalid(_))
        ),
        "{payload:x?}"
    );
    assert_eq!(sei.messages[1].header.kind, 42);
    assert_eq!(sei.messages[1].rbsp_offset as usize, payload.len() + 4);
    let invalid = node(&report.tree, field);
    assert_eq!(invalid.status, NodeStatus::Invalid, "{payload:x?}");
    assert_eq!(report.tree.diagnostics[0].node_id, invalid.id);
    assert_eq!(report.tree.diagnostics[0].span, invalid.span);
    assert!(matches!(
        sei.extract_ols(&raw, 0, 0, &[0], true, false),
        Err(SeiError::Message {
            index: 0,
            kind: 133,
            ..
        })
    ));
}

#[test]
fn nesting_limits_and_alignment_are_diagnosed_at_the_offending_field() {
    for (payload, field) in [
        (&[0x80, 0x20, 0x40][..], "sn_num_olss_minus1"),
        (&[0xa0, 0x10, 0x18], "ols[0].sn_ols_idx_delta_minus1"),
        (&[0x90, 0x0f, 0xf6], "ols[1].sn_ols_idx_delta_minus1"),
        (&[0, 0xe4], "sn_num_layers_minus1"),
        (&[0x08, 0x08], "layer[1].sn_layer_id"),
        (&[0x0b, 0x88], "layer[1].sn_layer_id"),
        (&[0x60, 0x0f, 0xa4], "sn_num_subpics_minus1"),
        (&[0x70, 0x88], "sn_subpic_id_len_minus1"),
        (&[0x10, 0x20, 0x80], "sn_num_seis_minus1"),
        (&[0x1c], "alignment[0].sn_zero_bit"),
    ] {
        invalid_wrapper(Prefix, payload, field);
    }

    // Eq. (1635) permits index 256 as the second OLS with a delta of 255.
    let raw = [133, 5, 0x94, 0x02, 0x01, 42, 0, 0x80];
    let (sei, _) = valid(Prefix, &raw);
    assert_eq!(nesting(&sei, 0).ols_indices(), Some(&[0, 256][..]));
    assert!(sei.validate_ols_count(257).is_ok());
    for count in [0, 1, 256, 258, usize::MAX] {
        assert!(sei.validate_ols_count(count).is_err());
    }

    let mut raw = vec![133, 131, 0x10, 0x20, 0];
    raw.extend([42, 0].repeat(64));
    raw.push(0x80);
    let (sei, tree) = valid(Prefix, &raw);
    assert_eq!(nesting(&sei, 0).nested.messages.len(), 64);
    assert_eq!(
        node(&tree, "message[63].payload_type").value,
        SyntaxValue::UInt(42)
    );
    assert!(sei.validate_ols_count(1).is_ok());
}

#[test]
fn nesting_rejects_recursion_forbidden_types_wrong_targets_and_timing_order() {
    let first = "scalable_nesting.message[0].payload_type";
    for kind in [3, 133, 179, 180, 208, 222, 223, 224, 0, 1, 130, 203] {
        invalid_wrapper(Prefix, &[0x18, kind, 0], first);
    }
    for kind in [
        19, 45, 47, 56, 129, 137, 142, 144, 145, 147, 150, 153, 156, 165, 168, 177, 200, 202, 204,
        227,
    ] {
        invalid_wrapper(Prefix, &[0xb8, kind, 0], first);
    }
    invalid_wrapper(Prefix, &[0x72, 0x3c, 132, 0], first);
    invalid_wrapper(Suffix, &[0x72, 0x3c, 147, 0], first);
    invalid_wrapper(Suffix, &[0x18, 132, 0], first);
    invalid_wrapper(Suffix, &[0xf9, 0x1e, 132, 0], first);
    invalid_wrapper(Prefix, &[0xf9, 0x1e, 203, 0], first);
    for (a, b) in [(0, 42), (42, 1), (0, 203), (1, 0), (130, 0), (130, 1)] {
        let first = [a, 1, 0x59];
        let first = if a == 0 { BP } else { &first };
        invalid_wrapper(
            Prefix,
            &[&[0xb4], first, &[b, 0]].concat(),
            "scalable_nesting.message[1].payload_type",
        );
    }
    // An SLI must precede BP. BP must precede PT and DUI. PT precedes DUI.
    let raw = [
        133, 20, 0xb2, 0, 203, 4, 1, 0, 0, 64, 0, 4, 0x80, 0, 0, 0xc8, 1, 1, 0x55, 130, 1, 0x55,
        0x80,
    ];
    let (sei, _) = valid(Prefix, &raw);
    assert!(nesting(&sei, 0).nested.has_ols_timing());
    assert!(!sei.has_ols_timing());
}

#[test]
fn nested_record_truncation_stops_at_the_wrapper_and_preserves_later_fields() {
    // Two children, with a two-octet type and a two-octet body in the second.
    let body = [0x14, 147, 1, 16, 0xff, 0x20, 2, 0x5a, 0x6b];
    for end in 0..body.len() {
        let raw = [&[133, end as u8][..], &body[..end], &[147, 1, 18, 0x80]].concat();
        let report = inspect(Prefix, &raw);
        let sei = report.parsed.unwrap();
        assert_eq!(
            codec(&sei, 0),
            VvcSeiPayload::Invalid(VvcSeiIssue::Truncated),
            "{end}"
        );
        assert!(matches!(
            codec(&sei, 1),
            VvcSeiPayload::AlternativeTransfer(_)
        ));
        assert!(!report.tree.diagnostics.is_empty());
        for d in &report.tree.diagnostics {
            assert!(d.span.end <= BitPos::new((2 + end) as u32, 0));
        }
    }
    // An invalid but bounded child may not swallow its sibling.
    let raw = [133, 7, 0x14, 148, 1, 0xab, 147, 1, 16, 0x80];
    let report = inspect(Prefix, &raw);
    let sei = report.parsed.unwrap();
    let children = &nesting(&sei, 0).nested;
    assert_eq!(
        codec(children, 0),
        VvcSeiPayload::Invalid(VvcSeiIssue::Truncated)
    );
    assert!(matches!(
        codec(children, 1),
        VvcSeiPayload::AlternativeTransfer(_)
    ));
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert_eq!(report.tree.diagnostics[0].span.byte_range(), 5..6);
}

#[test]
fn extended_nested_headers_and_unknown_payload_are_preserved_byte_for_byte() {
    let mut record = vec![0xff, 0xff, 30, 0xff, 1];
    record.extend(0..=255);
    record[5..9].copy_from_slice(&[0, 0, 1, 2]);
    let raw = rbsp_vec_to_ebsp_bytes([&[133, 0xff, 7, 0x18][..], &record, &[0x80]].concat());
    let (sei, tree) = valid(Prefix, &raw);
    let child = &nesting(&sei, 0).nested.messages[0];
    assert_eq!(child.header.kind, 540);
    assert_eq!(child.header.size, 256);
    assert_eq!(child.data, SeiData::Opaque);
    assert_eq!(child.rbsp_offset, 9);
    assert_eq!(tree.ebsp_escapes, [11]);
    assert_eq!(
        node(&tree, "scalable_nesting.message[0].payload_type")
            .span
            .effective_bits,
        24
    );
    assert_eq!(
        node(&tree, "scalable_nesting.message[0].payload_size")
            .span
            .effective_bits,
        16
    );
    record.push(0x80);
    let promoted = sei
        .extract_ols(&raw, 0, 0, &[0], true, false)
        .unwrap()
        .unwrap();
    assert_eq!(promoted.as_ref(), rbsp_vec_to_ebsp_bytes(record).as_ref());
    let (reparsed, tree) = valid(Prefix, promoted.as_ref());
    assert_eq!(reparsed.messages[0].header, child.header);
    assert_eq!(tree.ebsp_escapes, [7]);
}

#[test]
fn subpicture_scopes_survive_detail_omission_for_timing_and_non_timing_messages() {
    use crate::VvcNestingTargets::{Layers, Ols};
    let hash = [
        133, 18, 0x68, 0x20, 0x24, 0x69, 0x57, 0x9a, 0x80, 132, 4, 1, 0x80, 0x12, 0x34, 132, 3, 1,
        0x80, 0x66,
    ];
    for padding in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x59].repeat(padding);
        raw.extend(hash);
        raw.push(0x80);
        let sei = plain(Suffix, &raw).unwrap();
        assert_eq!(sei.omitted_messages, u32::from(padding != 0));
        assert!(
            sei.nesting_scopes(2)
                .eq([(Layers(u64::MAX << 2), Some((16, &[0x1234, 0xabcd][..])))])
        );
        let mut raw = [133, 4, 0xb8, 130, 1, 0x80].repeat(padding);
        raw.extend([133, 4, 0xfa, 0x60, 1, 0, 0x80]);
        let sei = plain(Prefix, &raw).unwrap();
        assert_eq!(
            sei.nesting_scopes(0).last(),
            Some((Ols(&[0]), Some((2, &[1][..]))))
        );
    }
}

#[test]
fn omitted_ols_selectors_still_constrain_the_active_vps_and_extraction() {
    let mut raw = [42, 1, 0x61].repeat(MAX_SEI_MESSAGES);
    // The first delta equals 1. It needs at least three OLSs, not two.
    raw.extend([133, 4, 0xaa, 42, 1, 0x58, 0x80]);
    let sei = inspect(Prefix, &raw).parsed.unwrap();
    assert_eq!(sei.messages.len(), MAX_SEI_MESSAGES);
    assert_eq!(sei.omitted_messages, 1);
    assert!(!sei.has_ols_timing());
    assert!(sei.validate_ols_count(2).is_err());
    assert!(sei.validate_ols_count(3).is_ok());
    assert_eq!(
        sei.extract_ols(&raw, 0, 0, &[0], false, false).unwrap(),
        None
    );
    assert_eq!(
        sei.extract_ols(&raw, 0, 1, &[0], true, false)
            .unwrap()
            .unwrap()
            .as_ref(),
        [42, 1, 0x58, 0x80]
    );
    // Later selectors cannot lower the previous requirement.
    raw.pop();
    raw.extend([133, 4, 0xb8, 42, 1, 0x51, 0x80]);
    let sei = plain(Prefix, &raw).unwrap();
    assert_eq!(sei.omitted_messages, 2);
    assert!(sei.validate_ols_count(2).is_err());
    assert!(sei.validate_ols_count(3).is_ok());
    assert_eq!(
        sei.extract_ols(&raw, 0, 1, &[0], true, false).unwrap(),
        None
    );
    // An invalid wrapper remains playable, but must not silently select a target.
    raw.pop();
    raw.extend([133, 1, 0x1c, 0x80]);
    let sei = plain(Prefix, &raw).unwrap();
    assert!(matches!(sei.extract_ols(&raw, 0, 1, &[0], true, false),
        Err(SeiError::Message { kind: 133, index, .. }) if index as usize == MAX_SEI_MESSAGES + 2));
}

#[test]
fn nested_allocations_are_capped_and_promotion_replays_only_omitted_wrappers() {
    let record = [133, 4, 0x18, 42, 1, 0x59];
    let one = plain(Prefix, &[&record[..], &[0x80]].concat()).unwrap();
    let descriptor = size_of::<SeiMessage<VvcSeiPayload>>();
    let cost =
        size_of::<VvcScalableNesting>() + nesting(&one, 0).nested.messages.capacity() * descriptor;
    let kept = MAX_SEI_DETAIL_HEAP_BYTES / cost;
    assert!(kept < MAX_SEI_MESSAGES);
    let mut raw = record.repeat(kept + 2);
    raw.push(0x80);
    let sei = plain(Prefix, &raw).unwrap();
    assert_eq!(sei.messages.len(), kept);
    assert_eq!(sei.omitted_messages, 2);
    assert_eq!(
        sei.retained_heap_bytes(),
        sei.messages.capacity() * descriptor
            + kept * cost
            + sei.omitted_pu_payloads.capacity() * size_of::<(SeiPayload, u32)>()
    );
    let mut expected = [42, 1, 0x59].repeat(kept + 2);
    expected.push(0x80);
    let promoted = sei
        .extract_ols(&raw, 0, 0, &[0], true, false)
        .unwrap()
        .unwrap();
    assert_eq!(promoted.as_ref(), expected);
}

#[test]
fn late_direct_timing_controls_layer_exemption_and_reduction_independently() {
    for kind in [0, 1, 130, 203] {
        let opaque = [kind, 1, 0x59];
        let record = if kind == 0 { BP } else { &opaque };
        let mut raw = [42, 1, 0x5a].repeat(MAX_SEI_MESSAGES);
        raw.extend_from_slice(record);
        raw.push(0x80);
        let sei = plain(Prefix, &raw).unwrap();
        assert!(sei.has_ols_timing());
        // A reserved message cannot accompany direct timing, even when
        // the first timing descriptor is beyond the detail budget.
        assert!(matches!(
            sei.extract_ols(&raw, 4, 0, &[2], true, false),
            Err(SeiError::Message { index, kind: code, .. })
                if index as usize == MAX_SEI_MESSAGES && code == u32::from(kind)
        ));
        // Isolate composition and C.6 from the independent PU copy limit.
        let one = plain(Prefix, &[record, &[0x80]].concat()).unwrap();
        let cost = detail_bytes(&one.messages[0].data);
        let kept = MAX_SEI_MESSAGES.min(MAX_SEI_DETAIL_HEAP_BYTES / cost.max(1));
        let mut raw = record.repeat(kept + 1);
        raw.push(0x80);
        let sei = plain(Prefix, &raw).unwrap();
        assert_eq!(sei.omitted_messages, 1);
        assert!(sei.has_ols_timing());
        for same in [false, true] {
            // This helper assumes step 3 already ran in the AU owner.
            assert!(matches!(
                sei.extract_ols(&raw, 4, 0, &[2], false, same).unwrap(),
                Some(VvcSeiProjection::Original(_))
            ));
            let extracted = sei.extract_ols(&raw, 4, 0, &[2], true, same).unwrap();
            assert_eq!(extracted.is_some(), same && kind == 1);
        }
    }
    let mut raw = [42, 1, 0x5a].repeat(MAX_SEI_MESSAGES);
    raw.extend([132, 1, 0x80, 0x80]);
    let sei = plain(Suffix, &raw).unwrap();
    assert!(sei.picture_hashes().iter().eq([Invalid]));
    assert_eq!(
        sei.extract_subpictures(&raw, 0, 0, &[0], &[1], false)
            .unwrap(),
        None
    );
}

#[test]
fn subpicture_extraction_distinguishes_no_partial_and_complete_matches() {
    // OLS 2, subpicture IDs 3 and 5. Both target layers have multiple subpictures.
    let raw = [133, 6, 0xed, 0x10, 0xd6, 42, 1, 0x59, 0x80];
    let (sei, _) = valid(Prefix, &raw);
    assert_eq!(nesting(&sei, 0).subpicture_ids(), Some(&[3, 5][..]));
    let select = |ids: &[u16]| sei.extract_subpictures(&raw, 0, 2, &[0, 1], ids, false);
    assert_eq!(select(&[8, 9]).unwrap(), None);
    assert!(matches!(
        select(&[3, 4]).unwrap(),
        Some(VvcSeiProjection::Original(_))
    ));
    assert_eq!(
        select(&[5, 3]).unwrap().unwrap().as_ref(),
        [42, 1, 0x59, 0x80]
    );
    assert!(select(&[5, 3, 3]).is_err());
    // A whole-picture wrapper is removed in C.7 step 6.
    let raw = [133, 4, 0x30, 42, 1, 0x59, 0x80];
    let (sei, _) = valid(Prefix, &raw);
    assert_eq!(
        sei.extract_subpictures(&raw, 0, 0, &[0], &[2], false)
            .unwrap(),
        None
    );
}

#[test]
fn incompatible_siblings_are_diagnosed_before_promoting_any_children() {
    let ordinary = [133, 4, 0x18, 42, 1, 0x55];
    let bp = NESTED_BP;
    let pt = [133, 4, 0xb8, 1, 1, 0x55];
    for (a, b) in [
        (&ordinary[..], bp),
        (&ordinary, &[1, 1, 0x55]),
        (&ordinary, &[3, 1, 0xff]),
        (bp, &[42, 1, 0x55]),
        (bp, BP),
    ] {
        for pair in [[a, b], [b, a]] {
            let raw = [pair[0], pair[1], &[0x80]].concat();
            let report = inspect(Prefix, &raw);
            let sei = report.parsed.unwrap();
            assert_eq!(sei.messages.len(), 2);
            assert_eq!(report.tree.diagnostics.len(), 1);
            let offending = node(&report.tree, "message[1].payload");
            assert_eq!(offending.status, NodeStatus::Invalid);
            assert_eq!(
                offending.span.byte_range(),
                pair[0].len() + 2..raw.len() - 1
            );
            assert_eq!(report.tree.diagnostics[0].node_id, offending.id);
            assert!(sei.extract_ols(&raw, 0, 0, &[0], true, false).is_err());
        }
    }
    let ordered = [bp, &pt, &[0x80]].concat();
    let (sei, _) = valid(Prefix, &ordered);
    assert_eq!(
        sei.extract_ols(&ordered, 0, 0, &[0], true, false)
            .unwrap()
            .unwrap()
            .as_ref(),
        [BP, &[1, 1, 0x55, 0x80]].concat()
    );
    let reversed = [&pt[..], bp, &[0x80]].concat();
    let sei = plain(Prefix, &reversed).unwrap();
    assert!(matches!(
        sei.extract_ols(&reversed, 0, 0, &[0], true, false),
        Err(SeiError::Message {
            index: 1,
            kind: 133,
            ..
        })
    ));
}

#[test]
fn direct_composition_preserves_the_invalid_message_and_its_wire_boundary() {
    let filler = &[3, 1, 0xff][..];
    let t35 = &[4, 3, 181, 0, 1][..];
    let reserved = &[0xff, 2, 1, 0x59][..];
    let transfer = &[147, 1, 18][..];
    for (a, b) in [
        (filler, reserved),
        (filler, t35),
        (filler, transfer),
        (filler, &[1, 1, 0x59]),
        (SLI, reserved),
        (&[130, 1, 0x59], t35),
    ] {
        for (first, second) in [(a, b), (b, a)] {
            let raw = [first, second, &[0x80]].concat();
            let report = inspect(Prefix, &raw);
            let messages = report.parsed.unwrap();
            assert_eq!(messages.messages.len(), 2);
            let kind = messages.messages[1].header.kind;
            let offending = node(&report.tree, "message[1].payload");
            assert_eq!(report.tree.diagnostics.len(), 1);
            assert_eq!(report.tree.diagnostics[0].node_id, offending.id);
            assert_eq!(
                offending.span.byte_range(),
                messages.messages[1].rbsp_offset as usize..raw.len() - 1
            );
            for common in [false, true] {
                assert!(matches!(
                    messages.validate_composition(common),
                    Err(SeiError::Message { index: 1, kind: code, .. }) if code == kind
                ));
                assert!(
                    messages
                        .extract_ols(&raw, 0, 0, &[0], false, common)
                        .is_err()
                );
                assert!(
                    messages
                        .extract_subpictures(&raw, 0, 0, &[0], &[1], common)
                        .is_err()
                );
            }
            // An incomplete following message remains a framing error.
            let bad = [first, second, &[42, 4, 0x59, 0x80]].concat();
            assert!(inspect(Prefix, &bad).parsed.is_err());
        }
    }
    for body in [
        [filler, filler].concat(),
        [t35, reserved, transfer].concat(),
        [t35, &[133, 4, 0x18, 42, 1, 0x59]].concat(),
    ] {
        let raw = [body.as_slice(), &[0x80]].concat();
        let (messages, _) = valid(Prefix, &raw);
        messages.validate_composition(true).unwrap();
    }
    let suffix = [filler, t35, &[0x80]].concat();
    let parsed = inspect(Suffix, &suffix).parsed.unwrap();
    assert!(parsed.validate_composition(false).is_err());
}

#[test]
fn common_picture_timing_checks_the_full_nal_before_reduction() {
    let pt = &[1, 1, 0x59][..];
    let bp = BP;
    let dui = &[130, 1, 0x59][..];
    let nested_bp = NESTED_BP;
    let nested_pt = &[133, 4, 0xb8, 1, 1, 0x59][..];
    for (earlier, last) in [(bp, pt), (pt, dui), (nested_bp, nested_pt)] {
        for before in [1, MAX_SEI_MESSAGES] {
            let raw = [earlier.repeat(before), last.to_vec(), vec![0x80]].concat();
            let messages = inspect(Prefix, &raw).parsed.unwrap();
            messages.validate_composition(false).unwrap();
            for result in [
                messages.extract_ols(&raw, 0, 1, &[1], true, true),
                messages.extract_subpictures(&raw, 0, 0, &[0], &[1], true),
            ] {
                assert!(matches!(
                    result,
                    Err(SeiError::Message { index, kind, .. })
                        if index as usize == before && kind == u32::from(last[0])
                ));
            }
        }
    }
    for raw in [[pt, pt, &[0x80]].concat(), [bp, dui, &[0x80]].concat()] {
        let (messages, _) = valid(Prefix, &raw);
        messages.validate_composition(true).unwrap();
    }
}

#[test]
fn direct_timing_checks_the_partial_order_at_the_offending_message() {
    for (a, b) in [(203, 0), (0, 1), (0, 130), (1, 130)] {
        let first = [a, 1, 0x59];
        let second = [b, 1, 0x58];
        let first: &[u8] = match a {
            0 => BP,
            203 => SLI,
            _ => &first,
        };
        let second = if b == 0 { BP } else { &second };
        let good = [first, second, &[0x80]].concat();
        valid(Prefix, &good).0.validate_composition(false).unwrap();
        let bad = [second, first, &[0x80]].concat();
        let start = second.len() + 2;
        let report = inspect(Prefix, &bad);
        let messages = report.parsed.unwrap();
        let second = node(&report.tree, "message[1].payload");
        assert_eq!(report.tree.diagnostics[0].node_id, second.id);
        assert_eq!(second.span.byte_range(), start..bad.len() - 1);
        assert!(matches!(
            messages.validate_composition(false),
            Err(SeiError::Message { index: 1, kind, .. }) if kind == u32::from(a)
        ));
    }
    for kind in [1, 130] {
        let ok = [&[kind, 1, 0x58][..], SLI, &[0x80]].concat();
        valid(Prefix, &ok).0.validate_composition(false).unwrap();
    }
}

#[test]
fn reserved_suffix_codes_remain_numeric_evidence_but_never_form_timing_groups() {
    for kind in [0, 1, 130, 203] {
        let mut bytes = [kind, 1, 0x58].repeat(MAX_SEI_MESSAGES + 1);
        bytes.push(0x80);
        let sei = plain(Suffix, &bytes).unwrap();
        assert_eq!(sei.omitted_messages, 1);
        assert!(sei.has_ols_timing()); // H.266 C.6, step 3 tests payloadType.
        assert_eq!(sei.timing_groups().count(), 0);
        if kind != 130 {
            assert_eq!(sei.pu_payloads().last().unwrap().0.kind, u32::from(kind));
        }
    }
    // The order of reserved payloads is not the order of actual BP and PT.
    let (sei, _) = valid(Suffix, &[1, 1, 0x58, 0, 1, 0x58, 0x80]);
    assert!(sei.validate_composition(false).is_ok());
    assert!(sei.validate_composition(true).is_err());
    assert_eq!(sei.timing_groups().count(), 0);
}

#[test]
fn late_ols_timing_uses_original_logical_offsets_and_keeps_dui_separate() {
    // Every DUI in the leading wrappers is below OLS 0. All are
    // ordering evidence, with no per-AU payload to compare.
    let mut ebsp = [133, 4, 0xb8, 130, 1, 0x80].repeat(MAX_SEI_MESSAGES);
    let start = ebsp.len() as u32;
    // OLS 0 and 2, BP and PT, one emulation prevention byte in the BP.
    ebsp.extend(BP_PT);
    ebsp.extend([133, 7, 0xaa, 203, 4, 1, 0, 0, 64, 0x80]);
    let messages = plain(Prefix, &ebsp).unwrap();
    assert!(messages.omitted_messages >= 2);
    messages.validate_composition(false).unwrap();
    let mut groups = messages.timing_groups();
    let mut order = crate::VvcSeiTiming::default();
    for _ in 0..MAX_SEI_MESSAGES {
        let group = groups.next().unwrap();
        assert_eq!(group.ols_indices.unwrap(), [0]);
        assert_eq!(group.payloads().count(), 0);
        order.append(group.timing).unwrap();
    }
    let group = groups.next().unwrap();
    assert_eq!(group.ols_indices.unwrap(), [0, 2]);
    assert!(group.timing.has_picture_timing());
    assert!(order.append(group.timing).is_err());
    assert!(
        group
            .payloads()
            .map(|(h, off)| (h.kind, off - start))
            .eq([(0, 6), (1, 14)])
    );
    let group = groups.next().unwrap();
    assert_eq!(group.ols_indices.unwrap(), [1]);
    assert!(
        group
            .payloads()
            .map(|(h, off)| (h.kind, off - start))
            .eq([(203, 20)])
    );
    assert!(groups.next().is_none());
}

#[test]
fn explicit_ols_target_budget_is_inclusive() {
    use wire_codec::{BitWrite, MsbBitWriter};
    let mut bits = MsbBitWriter::new();
    bits.write_bits(2, 2).unwrap(); // OLSs, no subpictures
    bits.write_ue(255).unwrap();
    for _ in 0..256 {
        bits.write_ue(0).unwrap();
    }
    bits.write_ue(0).unwrap();
    while !bits.bits_written().is_multiple_of(8) {
        bits.write_bit(false);
    }
    let mut inner = bits.into_bytes().to_vec();
    inner.extend([130, 1, 0x80]);
    let wrapper = [&[133, inner.len() as u8][..], &inner].concat();
    let n = VvcSeiMessages::MAX_LAYER_TARGETS;
    let mut body = wrapper.repeat(n / 256);
    let parse = |mut raw: Vec<u8>| {
        raw.push(0x80);
        plain(Prefix, &wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(raw))
    };
    let messages = parse(body.clone()).unwrap();
    assert_eq!(
        messages
            .timing_groups()
            .map(|group| group.ols_indices.unwrap().len())
            .sum::<usize>(),
        n
    );
    body.extend([133, 4, 0xb8, 130, 1, 0x80]);
    assert!(
        matches!(parse(body), Err(SeiError::Framing(WireCodecError::LengthOverflow { value, max }))
            if value == n + 1 && max == n)
    );
}

#[test]
fn omitted_wrappers_own_a_final_empty_payload_but_no_following_message() {
    let mut raw = [42, 1, 0x59].repeat(MAX_SEI_MESSAGES);
    raw.extend([
        133, 3, 0x30, 227, 0, // all layers
        227, 0, // direct sibling
        133, 4, 0x18, 227, 1, 0x58, // local wrapper
        0x80,
    ]);
    let sei = plain(Prefix, &raw).unwrap();
    let targets = sei.layer_payloads(0).map(|(h, _, mask, _)| (h.size, mask));
    assert!(targets.eq([(0, u64::MAX), (0, 1), (1, 1)]));

    let mut raw = [133, 4, 0xb8, 130, 1, 0x80].repeat(MAX_SEI_MESSAGES);
    let start = raw.len() as u32;
    raw.extend([
        133, 4, 0xfa, 0x60, 1, 0, // OLS 0, subpicture ID 1
        133, 4, 0xaa, 1, 1, 0x58, // OLS 1
        0x80,
    ]);
    let sei = plain(Prefix, &raw).unwrap();
    let mut last = sei.timing_groups().skip(MAX_SEI_MESSAGES);
    let current = last.next().unwrap();
    assert_eq!(current.subpicture_ids, [1]);
    assert_eq!(current.ols_indices.unwrap(), [0]);
    assert!(
        current
            .payloads()
            .map(|(h, off)| (h.size, off - start))
            .eq([(0, 6)])
    );
    let current = last.next().unwrap();
    assert!(current.subpicture_ids.is_empty());
    assert_eq!(current.ols_indices.unwrap(), [1]);
    assert!(
        current
            .payloads()
            .map(|(h, off)| (h.size, off - start))
            .eq([(1, 11)])
    );
    assert!(last.next().is_none());
}

#[test]
fn dui_wire_prefix_preserves_the_context_dependent_tail() {
    // ue(v) with 22 leading zeroes spans an EPB. The last three bits
    // and next byte are uninterpreted without an applicable BP.
    let raw = [130, 7, 0, 0, 3, 2, 0, 0, 5, 0xee, 130, 1, 0x40, 0x80];
    let (sei, tree) = valid(Prefix, &raw);
    let field = node(
        &tree,
        "message[0].payload.decoding_unit_info.dui_decoding_unit_idx",
    );
    assert_eq!(field.value, SyntaxValue::UInt((1 << 22) - 1));
    assert_eq!(field.span.start, BitPos::new(2, 0));
    assert_eq!(field.span.end, BitPos::new(8, 5));
    assert_eq!(field.span.effective_bits, 45);
    assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
    assert_eq!(tree.ebsp_escapes, [4]);
    assert_eq!(
        node(&tree, "message[0].payload.payload_bits").span.start,
        field.span.end
    );
    assert_eq!(
        node(&tree, "message[0].payload.payload_bytes")
            .span
            .byte_range(),
        9..10
    );
    assert_eq!(sei.messages[0].interpreted_bits, 45);
    assert_eq!(sei.messages[1].interpreted_bits, 3);
    assert_eq!(sei.messages[1].rbsp_offset, 11);
    assert!(matches!(
        sei.messages[1].data,
        SeiData::Codec(VvcSeiPayload::DecodingUnitInfo(VvcDecodingUnitInfo {
            dui_decoding_unit_idx: 1,
            delays: None,
            ..
        }))
    ));
    let group = sei.timing_groups().next().unwrap();
    assert!(
        group
            .decoding_units()
            .map(|r| {
                let (h, off, d) = r.unwrap();
                (h.size, off, d.dui_decoding_unit_idx)
            })
            .eq([(7, 2, (1 << 22) - 1), (1, 11, 1)])
    );
    let (suffix, _) = valid(Suffix, &raw);
    assert_eq!(suffix.messages[0].data, SeiData::Opaque);
    assert_eq!(suffix.timing_groups().count(), 0);
}

#[test]
fn dui_truncation_does_not_borrow_the_next_message() {
    let report = inspect(Prefix, &[130, 1, 0, 130, 1, 0x80, 0x80]);
    let sei = report.parsed.unwrap();
    let field = node(
        &report.tree,
        "message[0].payload.decoding_unit_info.dui_decoding_unit_idx",
    );
    assert_eq!(field.span.byte_range(), 2..3);
    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
    assert_eq!(
        sei.messages[0].data,
        SeiData::Codec(VvcSeiPayload::Invalid(VvcSeiIssue::Truncated))
    );
    let group = sei.timing_groups().next().unwrap();
    let mut duis = group.decoding_units();
    assert!(duis.next().unwrap().is_err());
    assert_eq!(duis.next().unwrap().unwrap().2.dui_decoding_unit_idx, 0);
    assert!(duis.next().is_none());
}

#[test]
fn duis_in_omitted_wrappers_are_kept_separate_across_zero_length_records() {
    let mut raw = [133, 4, 0xb8, 130, 1, 0x80].repeat(MAX_SEI_MESSAGES);
    let start = raw.len() as u32;
    raw.extend([
        133, 6, 0xb4, 130, 1, 0x40, 130, 0, // OLS 0, indices 1 and malformed
        133, 4, 0xaa, 130, 1, 0x60, // OLS 1, index 2
        0x80,
    ]);
    let sei = plain(Prefix, &raw).unwrap();
    assert!(sei.omitted_messages >= 2);
    let mut groups = sei.timing_groups().skip(MAX_SEI_MESSAGES);
    let first = groups.next().unwrap();
    assert_eq!(first.ols_indices.unwrap(), [0]);
    let mut duis = first.decoding_units();
    let (_, pos, info) = duis.next().unwrap().unwrap();
    assert_eq!((pos - start, info.dui_decoding_unit_idx), (5, 1));
    assert!(duis.next().unwrap().is_err());
    assert!(duis.next().is_none());
    let second = groups.next().unwrap();
    assert_eq!(second.ols_indices.unwrap(), [1]);
    let mut duis = second.decoding_units();
    let (_, pos, info) = duis.next().unwrap().unwrap();
    assert_eq!((pos - start, info.dui_decoding_unit_idx), (13, 2));
    assert!(duis.next().is_none());
    assert!(groups.next().is_none());
}

#[test]
fn dui_index_budget_is_inclusive_and_independent_of_the_pu_limit() {
    let n = VvcSeiMessages::MAX_LAYER_TARGETS;
    let mut raw = [130, 1, 0x80].repeat(n);
    raw.push(0x80);
    let sei = plain(Prefix, &raw).unwrap();
    assert_eq!(sei.pu_payload_count(), 0);
    assert_eq!(
        sei.timing_groups().next().unwrap().decoding_units().count(),
        n
    );
    assert_eq!(
        sei.retained_heap_bytes(),
        buffer_bytes(&sei.messages) + sei.duis.heap_bytes()
    );
    raw.pop();
    raw.extend([130, 1, 0x80, 0x80]);
    assert!(matches!(
        plain(Prefix, &raw),
        Err(SeiError::Framing(WireCodecError::LengthOverflow { value, max }))
            if max == n && value == n + 1
    ));
}
