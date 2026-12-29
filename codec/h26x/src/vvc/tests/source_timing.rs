use super::picture_timing::inspect_timing;
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

// VTM 24.0, 128x96 random access, TIDs 0/4/5. The elemental interval
// crosses an emulation prevention byte in the source EBSP.
const VTM: &[u8] = &[
    216, 17, 0x50, 1, 0x10, 0, 5, 0xdc, 0, 0, 3, 0, 0x3e, 0x9d, 4, 0x20, 0x88, 0x48, 0xa6, 0x48,
    0x80,
];

fn info(sei: &VvcSeiMessages) -> VvcSourcePictureTiming {
    let VvcSeiPayload::SourcePictureTimingInfo(Some(info)) = codec(sei, 0) else {
        panic!()
    };
    info
}

#[test]
fn vtm_source_intervals_use_the_source_clock_and_keep_physical_positions() {
    let (sei, tree) = valid_report(inspect_timing(VTM, 0, |_| None), VTM);
    assert_eq!(sei.messages[0].interpreted_bits, 132);
    assert_eq!(sei, valid(Prefix, VTM).0);
    let timing = info(&sei);
    assert!(timing.spti_persistence_flag);
    let intervals = timing.intervals.unwrap();
    assert_eq!(intervals.spti_source_type, Some(17));
    assert!(intervals.indicates(VvcSourceCharacteristic::SlowMotion));
    assert!(intervals.indicates(VvcSourceCharacteristic::TemporalReversal));
    assert!(intervals.spti_direction_flag);
    assert_eq!(intervals.spti_time_scale, 24000);
    assert_eq!(intervals.spti_num_units_in_elemental_interval, 1001);
    assert_eq!(intervals.spti_max_sublayers_minus1, Some(5));
    for (i, factor) in [32, 16, 8, 4, 2, 1].into_iter().enumerate() {
        let sub = intervals.sublayer(i as u8).unwrap();
        assert_eq!(sub.spti_sublayer_interval_scale_factor, factor);
        assert!(!sub.spti_sublayer_synthesized_picture_flag);
        assert_eq!(
            intervals.signed_ticks(i as u8),
            Some(-1001 * i128::from(factor))
        );
        let field = node(
            &tree,
            &format!("sublayer[{i}].spti_sublayer_interval_scale_factor"),
        );
        assert_eq!(field.value, SyntaxValue::UInt(factor.into()));
        assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
    }
    assert_eq!(intervals.signed_ticks(6), None);
    let field = node(&tree, "spti_num_units_in_elemental_interval");
    assert_eq!(field.span.start, BitPos::new(8, 4));
    assert_eq!(field.span.end, BitPos::new(13, 4));
    assert_eq!(field.span.effective_bits, 32);
    assert_eq!(
        tree.node_at_bit(BitPos::new(10, 0)),
        BitHit::EmulationPreventionByte {
            byte: 10,
            enclosing_node: Some(field.id),
        }
    );
    assert!(
        field
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::H274_V4 && r.clause == Some("8.32.1"))
    );
    assert_eq!(valid(Suffix, VTM).0.messages[0].data, SeiData::Opaque);
}

// Explicit interval for one picture, or all sublayers through the given maximum.
fn body(kind: Option<u16>, max: Option<u8>, scale: u32, units: u32, factor: u32) -> Vec<u8> {
    let mut w = MsbBitWriter::new();
    w.write_bit(false);
    w.write_bit(max.is_some());
    w.write_bit(false);
    w.write_bit(kind.is_some());
    if let Some(raw) = kind {
        w.write_bits(16, raw.into()).unwrap();
    }
    w.write_bits(32, scale.into()).unwrap();
    w.write_bits(32, units.into()).unwrap();
    w.write_bit(false);
    if let Some(n) = max {
        w.write_bits(3, n.into()).unwrap();
    }
    for _ in 0..=max.unwrap_or(0) {
        w.write_ue(factor.into()).unwrap();
        w.write_bit(true);
    }
    if !w.bits_written().is_multiple_of(8) {
        w.write_bit(true);
    }
    w.into_vec()
}

#[test]
fn reserved_source_types_only_affect_their_own_mask_and_ticks_fit_beyond_i64() {
    for (raw, interpreted, negative) in [
        (None, None, false),
        (Some(0), Some(0), false),
        (Some(0xab00), None, false),
        (Some(0xab03), Some(3), false),
        (Some(0xff10), Some(16), true),
    ] {
        let payload = body(raw, None, 1, u32::MAX, u32::MAX - 1);
        let bytes = frame_then_transfer(216, &payload);
        let (sei, tree) = valid_report(inspect_timing(&bytes, 6, |_| None), &bytes);
        let t = info(&sei);
        assert!(!t.spti_persistence_flag);
        let p = t.intervals.unwrap();
        assert_eq!(p.spti_source_type, raw);
        assert_eq!(p.effective_source_type(), interpreted);
        assert_eq!(p.spti_max_sublayers_minus1, None);
        assert!(!p.spti_direction_flag);
        let expected = i128::from(u32::MAX) * i128::from(u32::MAX - 1);
        assert_eq!(
            p.signed_ticks(6),
            Some(if negative { -expected } else { expected })
        );
        assert_eq!(p.signed_ticks(7), None);
        assert!(
            p.sublayer(6)
                .unwrap()
                .spti_sublayer_synthesized_picture_flag
        );
        assert_eq!(
            node(&tree, "sublayer[6].spti_sublayer_interval_scale_factor")
                .span
                .effective_bits,
            63
        );
        let (standalone, tree) = valid(Prefix, &bytes);
        assert_eq!(info(&standalone), t);
        assert!(tree.find_by_path("sublayer[0]").is_none());
    }
    let zero = frame_then_transfer(216, &body(None, Some(6), 1, 1, 0));
    let (all, _) = valid_report(inspect_timing(&zero, 6, |_| None), &zero);
    assert_eq!(info(&all).intervals.unwrap().signed_ticks(6), Some(0));
}

#[test]
fn invalid_spti_fields_are_local_and_the_nal_tid_applies_inside_nesting() {
    for (data, field) in [
        (body(None, None, 0, 1, 0), "spti_time_scale"),
        (
            body(None, None, 1, 0, 0),
            "spti_num_units_in_elemental_interval",
        ),
        (body(None, Some(7), 1, 1, 0), "spti_max_sublayers_minus1"),
        (
            body(None, None, 1, 1, u32::MAX),
            "spti_sublayer_interval_scale_factor",
        ),
    ] {
        malformed_field(216, &data, field, false);
    }
    let explicit = body(None, Some(3), 1000, 40, 2);
    let mut nested = vec![0x30, 216, explicit.len() as u8];
    nested.extend(&explicit);
    for (kind, payload) in [(216, &explicit), (133, &nested)] {
        let bytes = frame_then_transfer(kind, payload);
        valid_report(inspect_timing(&bytes, 3, |_| None), &bytes);
        let report = inspect_timing(&bytes, 4, |_| None);
        let field = node(&report.tree, "spti_max_sublayers_minus1");
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.effective_bits, 3);
        assert_eq!(field.id, report.tree.diagnostics[0].node_id);
        let messages = report.parsed.unwrap();
        assert!(matches!(
            codec(&messages, 1),
            VvcSeiPayload::AlternativeTransfer(_)
        ));
    }
    malformed_field(
        216,
        &explicit[..9],
        "spti_sublayer_interval_scale_factor",
        true,
    );
    // D.9.2 accepts a prefix ending on the source clock boundary, not inside it.
    check_prefix(216, &explicit, 36, true);
    check_prefix(216, &explicit, 35, false);
}

#[test]
fn output_equivalence_is_distinct_from_cancellation() {
    let (sei, _) = valid(Prefix, &[216, 1, 0xc0, 216, 1, 0x30, 216, 1, 0x70, 0x80]);
    assert_eq!(codec(&sei, 0), VvcSeiPayload::SourcePictureTimingInfo(None));
    for i in 1..=2 {
        assert_eq!(
            codec(&sei, i),
            VvcSeiPayload::SourcePictureTimingInfo(Some(VvcSourcePictureTiming {
                spti_persistence_flag: i == 2,
                intervals: None,
            }))
        );
    }
}

#[test]
fn omitted_nested_intervals_remain_indexed_and_charged_under_the_shared_limit() {
    let limit = VvcSeiMessages::MAX_PU_PAYLOADS;
    let mut raw = [42, 1, 0x55].repeat(MAX_SEI_MESSAGES);
    let offset = raw.len() as u32 + 5;
    let data = body(None, Some(6), 24_000, 1001, 2);
    raw.extend([133, (data.len() + 3) as u8, 0x30, 216, data.len() as u8]);
    raw.extend(data);
    raw.extend([216, 1, 0xc0, 0x80]);
    let messages = plain(Prefix, &rbsp_vec_to_ebsp_bytes(raw)).unwrap();
    let updates: Vec<_> = messages
        .layer_payloads(0)
        .filter_map(|(h, at, ..)| Some((at, messages.source_picture_timing_at(h, at)?)))
        .collect();
    let [
        (at, VvcDisplayUpdate::Signalled(t)),
        (_, VvcDisplayUpdate::Cancelled),
    ] = updates.as_slice()
    else {
        panic!()
    };
    assert_eq!(*at, offset);
    assert_eq!(t.intervals.unwrap().signed_ticks(6), Some(2002));
    assert_eq!(messages.omitted_arrays.len(), 2);
    assert_eq!(
        messages.retained_heap_bytes(),
        buffer_bytes(&messages.messages)
            + buffer_bytes(&messages.omitted_arrays)
            + buffer_bytes(&messages.omitted_pu_payloads)
            + messages.omitted_targets.as_ref().unwrap().heap_bytes()
    );

    let mut raw = [216, 1, 0x70].repeat(limit);
    raw.push(0x80);
    assert_eq!(
        plain(Prefix, &raw).unwrap().omitted_arrays.len(),
        limit - MAX_SEI_MESSAGES
    );
    raw.pop();
    raw.extend([216, 1, 0xc0, 0x80]);
    assert!(matches!(plain(Prefix,&raw), Err(SeiError::Framing(
        WireCodecError::LengthOverflow {value, max}
    )) if value == limit + 1 && max == limit));
}
