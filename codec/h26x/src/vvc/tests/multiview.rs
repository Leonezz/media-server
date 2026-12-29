use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

// H.274 §§8.19.1, 8.21.1. Layer 3 describes two later primary layers.
// IDs [5, 2, 5, 1] give ViewId [5, 2, 1]. Left-to-right order [2, 1, 5].
const VIEWS: &[u8] = &[
    208, 14, 0x0f, 0x20, 0xe8, 0x08, 0x21, 0x02, 0x3a, 0x00, 0x4e, 0x80, 0x38, 0x7e, 0x80, 0x06,
    180, 2, 0x6e, 0xa0, 0x80,
];

#[test]
fn alpha_declarations_keep_only_effective_targets_after_detail_omission() {
    // Cancellation for the NAL layer, an additional layer, or all
    // layers. A reserved use and a malformed message supply no targets.
    for skip in [0, MAX_SEI_MESSAGES] {
        let mut raw = [42, 1, 0x59].repeat(skip);
        raw.extend([165, 1, 0xc0]);
        raw.extend([133, 5, 0x08, 0x58, 165, 1, 0xc0]);
        raw.extend([133, 7, 0x30, 165, 4, 4, 0, 32, 5]);
        raw.extend([165, 4, 0x70, 0, 0x7f, 0xd0]);
        raw.extend([165, 0, 0x80]);
        let sei = plain(Prefix, &raw).unwrap();
        let signals = sei
            .layer_payloads(2)
            .filter_map(|(h, off, _, _)| Some((off, sei.alpha_channel_at(h, off)?)))
            .collect::<Vec<_>>();
        let base = 3 * skip as u32;
        let ten = VvcAlphaSignal::Signalled(VvcAlphaChannel {
            alpha_channel_use_idc: VvcAlphaUse::Straight,
            alpha_channel_bit_depth_minus8: 2,
            alpha_transparent_value: 0,
            alpha_opaque_value: 1024,
            alpha_channel_incr_flag: true,
            alpha_channel_clip_type_flag: None,
        });
        assert_eq!(
            signals,
            [
                (base + 2, VvcAlphaSignal::Cancelled),
                (base + 9, VvcAlphaSignal::Cancelled),
                (base + 15, ten),
            ]
        );
        assert_eq!(
            sei.declarations()
                .filter_map(|(_, _, d)| d.auxiliary_layers(2))
                .collect::<Vec<_>>(),
            [1 << 2, (1 << 2) | (1 << 5), u64::MAX << 2]
        );
    }
    let suffix = valid(Suffix, &[165, 1, 0xc0, 208, 1, 0, 180, 1, 0xe0, 0x80]).0;
    assert!(suffix.declarations().next().is_none());
}

#[test]
fn dimensions_and_positions_only_belong_in_prefix_messages() {
    let (sei, tree) = valid(Prefix, VIEWS);
    let VvcSeiPayload::ScalabilityDimensionInfo(sdi) = codec(&sei, 0) else {
        panic!()
    };
    let VvcSeiPayload::MultiviewViewPosition(mvp) = codec(&sei, 1) else {
        panic!()
    };
    assert_eq!(sdi.sdi_max_layers_minus1, 3);
    assert_eq!(sdi.sdi_view_id_len_minus1, Some(2));
    assert_eq!(sdi.num_views(), 3);
    assert!(sdi.view_ids().eq([5, 2, 1]));
    assert!(sdi.layers.iter().map(|l| l.sdi_layer_id).eq([3, 7, 19, 28]));
    assert_eq!(sdi.layers[0].auxiliary_id(), VvcAuxiliaryId::Alpha);
    assert_eq!(&*sdi.layers[0].sdi_associated_primary_layer_idx, &[2, 1]);
    assert_eq!(sdi.layers[3].auxiliary_id(), VvcAuxiliaryId::Reserved(250));
    assert_eq!(
        sdi.layer_role(3),
        VvcLayerRole::Known(VvcAuxiliaryId::Alpha)
    );
    assert_eq!(
        sdi.layer_role(28),
        VvcLayerRole::Known(VvcAuxiliaryId::Reserved(250))
    );
    assert_eq!(sdi.layer_role(0), VvcLayerRole::Unknown);
    assert_eq!(&*mvp.view_position, &[2, 0, 1]);
    assert_eq!(sei.messages[0].interpreted_bits, 110);
    assert_eq!(sei.messages[1].interpreted_bits, 10);
    assert_eq!(
        sei.retained_heap_bytes(),
        buffer_bytes(&sei.messages) + 2 * size_of::<usize>() + 4 * size_of::<VvcSdiLayer>() + 6
    );
    for (path, start, n, clause) in [
        (
            "layer[0].association[1].sdi_associated_primary_layer_idx",
            BitPos::new(7, 1),
            6,
            "8.19.1",
        ),
        ("view[2].view_position", BitPos::new(18, 7), 3, "8.21.1"),
    ] {
        let item = node(&tree, path);
        assert_eq!(item.span.start, start);
        assert_eq!(item.span.effective_bits, n);
        assert_eq!(item.value, SyntaxValue::UInt(1));
        assert_eq!(tree.node_at_bit(start), BitHit::Node(item.id));
        assert!(
            item.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some(clause))
        );
    }
    let (reserved, _) = valid(Suffix, VIEWS);
    assert!(
        reserved
            .messages
            .iter()
            .all(|m| matches!(m.data, SeiData::Opaque))
    );
}

#[test]
fn inferred_values_and_full_width_view_ids_preserve_physical_coordinates() {
    let raw = [
        208, 10, 0x0a, 0xf0, 0, 0, 3, 1, 0, 0, 0x8b, 0xff, 0xfe, 208, 1, 0xfc, 0x80,
    ];
    let (sei, tree) = valid(Prefix, &raw);
    let VvcSeiPayload::ScalabilityDimensionInfo(sdi) = codec(&sei, 0) else {
        panic!()
    };
    assert!(sdi.view_ids().eq([0, u16::MAX]));
    assert_eq!(sdi.layers[0].sdi_aux_id, None);
    assert_eq!(sdi.layers[0].auxiliary_id(), VvcAuxiliaryId::Primary);
    let view = node(&tree, "layer[0].sdi_view_id_val");
    assert_eq!(view.span.start, BitPos::new(4, 2));
    assert_eq!(view.span.end, BitPos::new(7, 2));
    assert_eq!(view.span.effective_bits, 16);
    assert_eq!(
        tree.node_at_bit(BitPos::new(6, 0)),
        BitHit::EmulationPreventionByte {
            byte: 6,
            enclosing_node: Some(view.id)
        }
    );
    assert_eq!(sei.messages[1].rbsp_offset, 14);
    let VvcSeiPayload::ScalabilityDimensionInfo(empty) = codec(&sei, 1) else {
        panic!()
    };
    assert_eq!(empty.sdi_max_layers_minus1, 63);
    assert!(empty.layers.is_empty() && empty.view_ids().next().is_none());
    assert_eq!(empty.num_views(), 1);
    assert_eq!(
        empty.layer_role(55),
        VvcLayerRole::Known(VvcAuxiliaryId::Primary)
    );
    assert_eq!(empty.layer_role(64), VvcLayerRole::Unknown);
}

#[test]
fn conflicting_sdi_layer_ids_do_not_establish_an_auxiliary_role() {
    // The auxiliary declaration references a primary by index, with
    // both entries claiming the same layer identifier.
    let raw = [208, 6, 5, 0, 8, 0, 0x40, 0, 0x80];
    let (sei, _) = valid(Prefix, &rbsp_vec_to_ebsp_bytes(raw.to_vec()));
    let VvcSeiDeclaration::ScalabilityDimensionInfo(sdi) = sei.declarations().next().unwrap().2
    else {
        panic!()
    };
    assert_eq!(sdi.layer_role(0), VvcLayerRole::Conflicting);
    assert_eq!(sdi.layer_role(1), VvcLayerRole::Unknown);
}

#[test]
fn auxiliary_kind_preserves_reserved_and_unspecified_ranges() {
    use VvcAuxiliaryId::*;
    for (id, expected) in [
        (1, Alpha),
        (2, Depth),
        (3, ObjectMask),
        (4, Reserved(4)),
        (127, Reserved(127)),
        (128, Unspecified(128)),
        (159, Unspecified(159)),
        (160, Reserved(160)),
        (255, Reserved(255)),
    ] {
        let raw = [208, 6, 5, 0, 0, 0x10 | id >> 4, id << 4, 0, 0x80];
        let (sei, tree) = valid(Prefix, &raw);
        let VvcSeiPayload::ScalabilityDimensionInfo(sdi) = codec(&sei, 0) else {
            panic!()
        };
        assert_eq!(sdi.layers[0].sdi_aux_id, Some(Primary));
        assert_eq!(sdi.layers[1].sdi_aux_id, Some(expected));
        assert_eq!(&*sdi.layers[1].sdi_associated_primary_layer_idx, &[0]);
        assert_eq!(
            node(&tree, "layer[1].sdi_aux_id").value,
            SyntaxValue::UInt(id.into())
        );
        assert_eq!(sdi.num_views(), 1);
    }
}

#[test]
fn maximum_primary_set_and_detail_limit_use_the_actual_allocations() {
    let mut b = MsbBitWriter::new();
    b.write_bits(8, 0xfd).unwrap(); // 64 layers, auxiliary only
    for i in 0..64 {
        b.write_bits(6, i).unwrap();
        b.write_bits(8, u64::from(i == 63)).unwrap();
    }
    b.write_bits(6, 62).unwrap();
    for i in 0..63 {
        b.write_bits(6, i).unwrap();
    }
    let data = b.into_vec();
    let mut msg = vec![208, u8::try_from(data.len()).unwrap()];
    msg.extend(data);
    let size = 2 * size_of::<usize>() + 64 * size_of::<VvcSdiLayer>() + 63;
    let n = MAX_SEI_DETAIL_HEAP_BYTES / size;
    let mut raw = msg.repeat(n + 1);
    raw.push(0x80);
    let sei = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    assert_eq!(sei.messages.len(), n);
    assert_eq!(sei.omitted_messages, 1);
    assert_eq!(
        sei.retained_heap_bytes(),
        buffer_bytes(&sei.messages)
            + (n + 1) * size
            + buffer_bytes(&sei.omitted_pu_payloads)
            + buffer_bytes(&sei.omitted_declarations)
    );
    assert_eq!(sei.omitted_declarations.len(), 1);
    assert_eq!(sei.declarations().count(), n + 1);
    let VvcSeiPayload::ScalabilityDimensionInfo(sdi) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(sdi.layers.len(), 64);
    let VvcSeiDeclaration::ScalabilityDimensionInfo(first) = sei.declarations().next().unwrap().2
    else {
        panic!()
    };
    assert!(std::sync::Arc::ptr_eq(&sdi.layers, &first.layers));
    let VvcSeiDeclaration::ScalabilityDimensionInfo(last) = sei.declarations().last().unwrap().2
    else {
        panic!()
    };
    assert_eq!(
        last.layer_role(63),
        VvcLayerRole::Known(VvcAuxiliaryId::Alpha)
    );
    assert!(
        sdi.layers[63]
            .sdi_associated_primary_layer_idx
            .iter()
            .copied()
            .eq(0..63)
    );
    let mut b = MsbBitWriter::new();
    b.write_ue(62).unwrap();
    for i in 0..63 {
        b.write_ue(i).unwrap();
    }
    if !b.bits_written().is_multiple_of(8) {
        b.write_bit(true);
    }
    let data = b.into_vec();
    let mut raw = vec![180, u8::try_from(data.len()).unwrap()];
    raw.extend(data);
    raw.push(0x80);
    let (sei, _) = valid(Prefix, &rbsp_vec_to_ebsp_bytes(raw));
    let VvcSeiPayload::MultiviewViewPosition(mvp) = codec(&sei, 0) else {
        panic!()
    };
    assert!(mvp.view_position.iter().copied().eq(0..=62));
}

#[test]
fn the_same_parser_checks_indication_boundaries_and_truncated_messages() {
    for (kind, end, first) in [(208, 6, 0x0f), (180, 3, 0x7f)] {
        for (bits, ok) in [(end, true), (end - 1, false)] {
            let raw = [201, 6, 0, kind, 0, 0, bits - 1, first, 0x80];
            let sei = inspect(Prefix, &raw).parsed.unwrap();
            assert_eq!(
                matches!(codec(&sei, 0), VvcSeiPayload::PrefixIndication(_)),
                ok
            );
        }
        let raw = [
            kind,
            1,
            if kind == 208 { 0x0f } else { 0x6e },
            147,
            1,
            18,
            0x80,
        ];
        let sei = inspect(Prefix, &raw).parsed.unwrap();
        assert!(matches!(
            codec(&sei, 0),
            VvcSeiPayload::Invalid(VvcSeiIssue::Truncated)
        ));
        assert!(matches!(
            codec(&sei, 1),
            VvcSeiPayload::AlternativeTransfer(_)
        ));
    }
}

#[test]
fn multiview_invalid_dimensions_remain_local_to_the_message() {
    for (kind, data, field) in [
        (
            208,
            &[5, 0, 0, 0x10, 0x10, 2][..],
            "sdi_associated_primary_layer_idx",
        ),
        (
            208,
            &[5, 0, 0, 0x10, 0x10, 1],
            "sdi_associated_primary_layer_idx",
        ),
        (
            208,
            &[5, 0, 0, 0x10, 0x10, 0x40, 2],
            "sdi_num_associated_primary_layers_minus1",
        ),
        (
            208,
            &[9, 0, 0, 0x10, 0x10, 2, 8, 4, 0, 0x20],
            "layer[2].sdi_aux_id",
        ),
        (
            208,
            &[9, 0, 0, 0x10, 0x10, 0x40, 0, 0x20, 0x10, 0],
            "layer[2].sdi_aux_id",
        ),
        (
            208,
            &[9, 0, 0, 0x10, 0x10, 0, 8, 4, 0, 0x60],
            "layer[2].association[0].sdi_associated_primary_layer_idx",
        ),
        (180, &[0x81, 2], "view_position"),
        (180, &[2, 12], "num_views_minus1"),
    ] {
        let mut raw = vec![kind, data.len() as u8];
        raw.extend(data);
        raw.extend([147, 1, 18, 0x80]);
        let report = inspect(Prefix, &rbsp_vec_to_ebsp_bytes(raw));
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
}
