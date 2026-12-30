use super::*;

fn payload(data: &[u8]) -> Vec<u8> {
    let mut raw = vec![203];
    raw.extend(std::iter::repeat_n(255, data.len() / 255));
    raw.push((data.len() % 255) as u8);
    raw.extend_from_slice(data);
    raw.push(0x80);
    rbsp_vec_to_ebsp_bytes(raw).to_vec()
}

#[test]
fn subpicture_level_rows_keep_wire_order_and_physical_fraction_coordinates() {
    let ebsp = payload(&[
        0x3a, 0x30, // two levels, CBR, two subpictures and both sublayers
        0, 64, 0, 0, 1, 32, 2, 3, 0, 64, 3, 4, 1, 35, 0, 255,
    ]);
    let (sei, tree) = valid(Prefix, &ebsp);
    assert_eq!(sei.messages[0].interpreted_bits, 18 * 8);
    let VvcSeiPayload::SubpictureLevelInfo(info) = codec(&sei, 0) else {
        panic!()
    };
    assert!(info.sli_cbr_constraint_flag && info.sli_sublayer_info_present_flag);
    assert_eq!(info.sli_max_sublayers_minus1, 1);
    assert_eq!(info.sublayers.len(), 2);
    let group = sei.timing_groups().next().unwrap();
    let (offset, summary) = group.subpicture_level.unwrap();
    assert_eq!(offset, 2);
    let summary = summary.unwrap();
    assert!(summary.nonzero_single_layer_fraction);
    assert_eq!(summary.general_level_idc, VvcLevelIdc::L4);
    assert_eq!(summary.explicit_subpictures, Some(2));
    assert_eq!(summary.sli_max_sublayers_minus1, 1);
    for (tid, level) in [(0, VvcLevelIdc::L2), (1, VvcLevelIdc::L2_1)] {
        let row = info.levels_for(tid).unwrap();
        assert_eq!(row.len(), 2);
        assert_eq!(row[0].sli_ref_level_idc, VvcLevelIdc::L4);
        assert_eq!(row[1].sli_ref_level_idc, level);
        assert_eq!(row[1].sli_non_subpic_layers_fraction, 1);
    }
    assert_eq!(info.sublayers[1][1].sli_ref_level_fraction_minus1, [0, 255]);
    let fraction = node(
        &tree,
        "sublayer[1].level[1].subpicture[1].sli_ref_level_fraction_minus1",
    );
    assert_eq!(fraction.span.byte_range(), 20..21);
    assert_eq!(fraction.value, SyntaxValue::UInt(255));
    assert_eq!(
        tree.node_at_bit(fraction.span.start),
        BitHit::Node(fraction.id)
    );
    assert!(
        fraction
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::H266_V4 && r.clause == Some("Annex D.7.1"))
    );
    assert_eq!(node(&tree, "sli_num_subpics_minus1").span.effective_bits, 3);
    assert_eq!(tree.ebsp_escapes.as_slice(), [8]);
}

#[test]
fn a_single_sli_row_can_be_inferred_or_explicit() {
    for (header, explicit) in [([1, 0], false), ([0, 0x80], true)] {
        let ebsp = payload(&[header[0], header[1], 0, 64]);
        let (sei, tree) = valid(Prefix, &ebsp);
        let VvcSeiPayload::SubpictureLevelInfo(info) = codec(&sei, 0) else {
            panic!()
        };
        assert_eq!(info.sli_sublayer_info_present_flag, explicit);
        assert_eq!(info.sublayers.len(), 1);
        let max = info.sli_max_sublayers_minus1;
        assert_eq!(max, header[0]);
        assert_eq!(info.levels_for(0), info.levels_for(max));
        assert!(info.levels_for(max + 1).is_none());
        assert!(
            info.levels_for(0).unwrap()[0]
                .sli_ref_level_fraction_minus1
                .is_empty()
        );
        assert_eq!(
            node(
                &tree,
                &format!("sublayer[{max}].level[0].sli_ref_level_idc")
            )
            .meaning
            .as_deref(),
            Some("Level 4.0")
        );
    }
}

#[test]
fn maximum_sli_arrays_charge_the_shared_sei_detail_budget() {
    // Eight levels, ue(999), all seven sublayers.
    let mut data = vec![0xe8, 3, 0xe8, 0xd0];
    for _ in 0..8 * 7 {
        data.extend([0, 64]);
        data.extend([255; 1000]);
    }
    let mut raw = payload(&data);
    raw.pop();
    let mut input = raw.repeat(10);
    input.push(0x80);
    let sei = plain(Prefix, &input).unwrap();
    assert_eq!(sei.omitted_messages, 1);
    assert_eq!(sei.messages.len(), 9);
    let VvcSeiPayload::SubpictureLevelInfo(info) = codec(&sei, 8) else {
        panic!()
    };
    assert_eq!(
        info.levels_for(6).unwrap()[7]
            .sli_ref_level_fraction_minus1
            .len(),
        1000
    );
}

#[test]
fn subpicture_level_errors_remain_inside_their_own_message() {
    for (data, name) in [
        (&[0x08, 3, 0xe9, 0][..], "sli_num_subpics_minus1"),
        (&[7, 0, 0, 64], "sli_max_sublayers_minus1"),
        (&[0, 0x40, 0, 64], "sli_alignment_zero_bit"),
        (&[0, 0, 0, 33], "sli_ref_level_idc"),
        (&[0x40, 0, 0, 64, 0, 48, 0, 32], "sli_ref_level_idc"),
        (&[1, 0x80, 0, 64, 0, 35], "sli_ref_level_idc"),
        (&[0x0a, 0, 0, 64, 1], "sli_ref_level_fraction_minus1"),
    ] {
        let mut input = payload(data);
        input.pop();
        input.extend([203, 4, 1, 0, 0, 64, 0x80]);
        let InspectReport { parsed, tree } = inspect(Prefix, &input);
        let messages = parsed.unwrap();
        assert!(
            matches!(codec(&messages, 0), VvcSeiPayload::Invalid(_)),
            "{data:?}"
        );
        assert_eq!(messages.messages[1].interpreted_bits, 32);
        assert_eq!(
            messages.timing_groups().next().unwrap().subpicture_level,
            Some((2, None))
        );
        assert!(
            tree.diagnostics
                .iter()
                .any(|d| tree.node_path(d.node_id).contains(name)),
            "{tree}"
        );
    }
}

#[test]
fn sli_binding_survives_omitted_message_and_wrapper_detail() {
    for nested in [false, true] {
        let mut body = if nested {
            [133, 4, 0xb8, 130, 1, 0xc0].repeat(MAX_SEI_MESSAGES)
        } else {
            [130, 1, 0xc0].repeat(MAX_SEI_MESSAGES)
        };
        if nested {
            body.extend([133, 7, 0xb8]);
        }
        let offset = body.len() as u32 + 2;
        body.extend([203, 4, 1, 0, 0, 64, 0x80]);
        let messages = plain(Prefix, &rbsp_vec_to_ebsp_bytes(body)).unwrap();
        assert!(messages.omitted_messages > 0);
        let group = messages.timing_groups().last().unwrap();
        let (actual, summary) = group.subpicture_level.unwrap();
        assert_eq!(actual, offset);
        assert_eq!(group.ols_indices.is_some(), nested);
        let summary = summary.unwrap();
        assert_eq!(summary.explicit_subpictures, None);
        assert_eq!(summary.sli_max_sublayers_minus1, 1);
        assert_eq!(summary.general_level_idc, VvcLevelIdc::L4);
        assert!(!summary.nonzero_single_layer_fraction);
    }
}

#[test]
fn subpicture_levels_accept_exactly_assigned_annex_a_codes() {
    use wire_codec::{InspectValues, ValueStatus};
    for raw in u8::MIN..=u8::MAX {
        let entry = media_standards::VvcLevelIdc::TABLE
            .lookup(u64::from(raw))
            .unwrap();
        let level = VvcLevelIdc::try_from(raw);
        assert_eq!(level.is_ok(), entry.status == ValueStatus::Assigned);
        if let Ok(level) = level {
            assert_eq!(u8::from(level), raw);
        }
    }
}
