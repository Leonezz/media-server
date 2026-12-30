use super::buffering::{DU_BP, positive};
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

fn inspect_pt(
    ebsp: &[u8],
    tid: u8,
    resolve: impl Fn(u32) -> Option<VvcPictureTimingLayout>,
) -> InspectReport<VvcSeiMessages, SeiError> {
    inspect_timing(ebsp, tid, |at| resolve(at).map(VvcTimingLayout::Picture))
}

pub(super) fn inspect_timing(
    ebsp: &[u8],
    tid: u8,
    resolve: impl Fn(u32) -> Option<VvcTimingLayout>,
) -> InspectReport<VvcSeiMessages, SeiError> {
    let mut c = ByteReader::from_slice(ebsp);
    let ordinary = Prefix.read_in_layer_with_layouts(
        &mut c,
        Sei::<()>::F.payload_bytes,
        0,
        tid,
        &resolve,
        |_| None,
    );
    assert!(c.is_empty());
    let report = inspect_rbsp(Sei::<()>::SCHEMA.root, ebsp, |b| {
        Prefix.read_rbsp(
            b,
            ebsp,
            Some(0),
            Some(super::super::Lookup {
                face: &|_| None,
                temporal_id: tid,
                resolve: &resolve,
            }),
        )
    });
    assert_eq!(
        ordinary.as_ref().map_err(ToString::to_string),
        report.parsed.as_ref().map_err(ToString::to_string)
    );
    report
}

fn message(mut b: MsbBitWriter) -> Vec<u8> {
    if !b.bits_written().is_multiple_of(8) {
        b.write_bit(true);
    }
    let body = b.into_vec();
    let mut rbsp = vec![1];
    rbsp.extend(std::iter::repeat_n(255, body.len() / 255));
    rbsp.push((body.len() % 255) as u8);
    rbsp.extend(body);
    rbsp.push(0x80);
    rbsp_vec_to_ebsp_bytes(rbsp).to_vec()
}

fn parsed(
    bytes: &[u8],
    tid: u8,
    layout: VvcPictureTimingLayout,
) -> (Box<VvcPictureTiming>, SyntaxTree) {
    let (sei, tree) = valid_report(inspect_pt(bytes, tid, |_| Some(layout)), bytes);
    let VvcSeiPayload::PictureTiming(pt) = codec(&sei, 0) else {
        panic!()
    };
    let descriptor = sei.timing_groups().next().unwrap().picture_timing.unwrap();
    assert_eq!(descriptor.decode(bytes, layout, tid).unwrap(), *pt);
    assert_eq!(descriptor.rbsp_offset(), sei.messages[0].rbsp_offset);
    assert_eq!(descriptor.size(), sei.messages[0].header.size);
    (pt, tree)
}

fn bp() -> Box<VvcBufferingPeriod> {
    positive(DU_BP).0
}

#[test]
fn vtm_du_pt_preserves_escapes_and_waits_for_the_applicable_bp() {
    // VTM 24.0 two-DU bitstream. Both PTs have 9 + 9 + 8 bits.
    let bytes = [1, 4, 0, 0, 3, 0, 0x20, 0x80];
    let layout = VvcPictureTimingLayout::try_from(&*bp()).unwrap();
    let opaque = valid(Prefix, &bytes).0;
    assert_eq!(opaque.messages[0].data, SeiData::Opaque);
    assert_eq!(opaque.messages[0].interpreted_bits, 0);
    assert_eq!(
        valid_report(inspect_pt(&bytes, 0, |_| None), &bytes).0,
        opaque
    );
    let (pt, tree) = parsed(&bytes, 0, layout);
    assert_eq!(pt.pt_cpb_removal_delay_minus1, 0);
    assert_eq!(pt.pt_dpb_output_delay, 0);
    assert_eq!(pt.pt_display_elemental_periods_minus1, 0);
    assert!(pt.du_cpb.is_none() && pt.pt_dpb_output_du_delay.is_none());
    assert_eq!(tree.ebsp_escapes, [4]);
    let n = node(&tree, "pic_timing.pt_dpb_output_delay");
    assert_eq!(
        (n.span.start, n.span.end, n.span.effective_bits),
        (BitPos::new(3, 1), BitPos::new(5, 2), 9)
    );
    assert_eq!(tree.node_at_bit(BitPos::new(5, 1)), BitHit::Node(n.id));
    assert_eq!(
        node(&tree, "pic_timing.pt_display_elemental_periods_minus1")
            .span
            .start,
        n.span.end
    );
    // Logical 00 00 03 must not be unescaped twice.
    let (pt, _) = parsed(&[1, 4, 0, 0, 3, 3, 0x20, 0x80], 0, layout);
    assert_eq!(pt.pt_display_elemental_periods_minus1, 12);
    assert!(
        valid(Suffix, &bytes)
            .0
            .timing_groups()
            .all(|g| g.picture_timing.is_none())
    );
}

#[test]
fn nested_layout_resolution_uses_original_rbsp_offsets_after_escapes_and_budget_cutoff() {
    let layout = VvcPictureTimingLayout::try_from(&*bp()).unwrap();
    let bytes = [
        133, 7, 0xb8, 1, 4, 0, 0, 3, 0, 0x20, 133, 7, 0xaa, 1, 4, 0, 0, 3, 3, 0x20, 0x80,
    ];
    let (sei, tree) = valid_report(
        inspect_pt(&bytes, 0, |offset| (offset == 14).then_some(layout)),
        &bytes,
    );
    let VvcSeiPayload::ScalableNesting(first) = codec(&sei, 0) else {
        panic!()
    };
    assert_eq!(first.nested.messages[0].data, SeiData::Opaque);
    let VvcSeiPayload::ScalableNesting(second) = codec(&sei, 1) else {
        panic!()
    };
    assert_eq!(second.nested.messages[0].interpreted_bits, 26);
    let n = node(&tree, "pic_timing.pt_display_elemental_periods_minus1");
    assert_eq!(
        (n.value.clone(), n.span.start),
        (SyntaxValue::UInt(12), BitPos::new(18, 2))
    );
    for count in [0, MAX_SEI_MESSAGES] {
        let mut ebsp = [133, 4, 0xb8, 130, 1, 0x80].repeat(count);
        let start = ebsp.len() as u32;
        ebsp.extend(bytes);
        let sei = plain(Prefix, &ebsp).unwrap();
        let mut groups = sei.timing_groups().skip(count);
        for (offset, value) in [(5, 0), (14, 12)] {
            let pt = groups.next().unwrap().picture_timing.unwrap();
            assert_eq!(pt.rbsp_offset(), start + offset);
            assert_eq!(
                pt.decode(&ebsp, layout, 0)
                    .unwrap()
                    .pt_display_elemental_periods_minus1,
                value
            );
        }
        assert!(groups.next().is_none());
    }
}

#[test]
fn cpb_alternatives_are_ordered_by_domain_then_sublayer_then_schedule() {
    let mut bp = bp();
    bp.du_hrd = None;
    bp.bp_use_alt_cpb_params_flag = Some(false);
    bp.bp_max_sublayers_minus1 = 1;
    bp.sublayers = vec![vec![bp.sublayers[0][0]; 2]; 2];
    let layout = VvcPictureTimingLayout::try_from(&*bp).unwrap();
    let mut b = MsbBitWriter::new();
    b.write_bits(9, 6).unwrap();
    b.write_bits(9, 8).unwrap();
    b.write_bit(true);
    for i in 0..4 {
        for j in 0..4 {
            b.write_bits(16, 100 * i + j).unwrap();
        }
        b.write_bits(9, 400 + i).unwrap();
        b.write_bits(9, 500 + i).unwrap();
    }
    b.write_bits(8, 197).unwrap();
    let (pt, tree) = parsed(&message(b), 1, layout);
    assert!(pt.sublayers.is_empty());
    assert_eq!(pt.alternatives.len(), 2);
    for (i, row) in pt.alternatives.iter().enumerate() {
        let i = i as u32;
        assert_eq!(
            row.schedules[0].pt_nal_cpb_alt_initial_removal_delay_delta,
            Some(i * 100)
        );
        assert_eq!(
            row.schedules[1].pt_vcl_cpb_alt_initial_removal_offset_delta,
            Some(i * 100 + 203)
        );
        assert_eq!(row.pt_nal_cpb_delay_offset, Some(400 + i));
        assert_eq!(row.pt_vcl_dpb_delay_offset, Some(502 + i));
    }
    assert_eq!(pt.pt_display_elemental_periods_minus1, 197);
    assert_eq!(
        node(
            &tree,
            "vcl[1].schedules[1].pt_vcl_cpb_alt_initial_removal_offset_delta"
        )
        .value,
        SyntaxValue::UInt(303)
    );
}

fn du_layout() -> VvcPictureTimingLayout {
    let mut bp = bp();
    bp.bp_max_sublayers_minus1 = 3;
    bp.bp_cpb_removal_delay_delta_val = vec![1, 2, 3];
    bp.bp_max_initial_removal_delay_for_concatenation = Some(1);
    let du = bp.du_hrd.as_mut().unwrap();
    du.bp_du_cpb_params_in_pic_timing_sei_flag = true;
    du.bp_du_dpb_params_in_pic_timing_sei_flag = true;
    VvcPictureTimingLayout::try_from(&*bp).unwrap()
}

fn du_prefix(count: usize, delta: u64) -> MsbBitWriter {
    let mut b = MsbBitWriter::new();
    b.write_bits(9, 511).unwrap();
    b.write_bits(2, 3).unwrap(); // TID 1 present, delta enabled
    b.write_bits(2, delta).unwrap();
    b.write_bit(false); // TID 2 absent
    b.write_bits(9, 510).unwrap();
    b.write_bits(16, 0xabcd).unwrap();
    b.write_ue(count as u64 - 1).unwrap();
    b
}

#[test]
fn sparse_du_delay_slots_skip_only_absent_sublayers_and_the_final_unit() {
    for common in [true, false] {
        let mut b = du_prefix(3, 2);
        b.write_bit(common);
        if common {
            b.write_bits(7, 2).unwrap();
            b.write_bits(7, 3).unwrap();
        }
        for i in 0..3 {
            b.write_ue(i).unwrap();
            if !common && i < 2 {
                b.write_bits(7, 4 + i).unwrap();
                b.write_bits(7, 6 + i).unwrap();
            }
        }
        b.write_bit(true);
        b.write_bits(8, 123).unwrap();
        let (pt, tree) = parsed(&message(b), 1, du_layout());
        assert_eq!(
            pt.sublayers[0].unwrap().pt_cpb_removal_delay_delta_idx,
            Some(2)
        );
        assert_eq!(pt.sublayers[1], None);
        assert_eq!(pt.pt_dpb_output_du_delay, Some(0xabcd));
        assert_eq!(pt.pt_delay_for_concatenation_ensured_flag, Some(true));
        assert_eq!(pt.pt_display_elemental_periods_minus1, 123);
        let du = pt.du_cpb.unwrap();
        assert_eq!(du.units.len(), 3);
        assert_eq!(du.units[2].pt_num_nalus_in_du_minus1, 2);
        assert_eq!(
            du.units[2].pt_du_cpb_removal_delay_increment_minus1,
            [None; 7]
        );
        if common {
            let inc = du.pt_du_common_cpb_removal_delay_increment_minus1.unwrap();
            assert_eq!((inc[1], inc[2], inc[3]), (Some(2), None, Some(3)));
            assert_eq!(
                du.units[0].pt_du_cpb_removal_delay_increment_minus1,
                [None; 7]
            );
        } else {
            let inc = du.units[1].pt_du_cpb_removal_delay_increment_minus1;
            assert_eq!((inc[1], inc[2], inc[3]), (Some(5), None, Some(7)));
            assert_eq!(
                node(
                    &tree,
                    "decoding_unit[1].sublayer[3].pt_du_cpb_removal_delay_increment_minus1"
                )
                .value,
                SyntaxValue::UInt(7)
            );
        }
    }
}

#[test]
fn single_du_and_single_delta_do_not_consume_inferred_fields() {
    let mut period = bp();
    period.bp_max_sublayers_minus1 = 2;
    period.bp_cpb_removal_delay_delta_val = vec![7];
    period
        .du_hrd
        .as_mut()
        .unwrap()
        .bp_du_cpb_params_in_pic_timing_sei_flag = true;
    let layout = VvcPictureTimingLayout::try_from(&*period).unwrap();
    let mut b = MsbBitWriter::new();
    b.write_bits(9, 500).unwrap();
    b.write_bits(2, 3).unwrap(); // delta selected, index 0 is inferred
    b.write_bits(2, 2).unwrap(); // explicit delay
    b.write_bits(9, 370).unwrap();
    b.write_bits(9, 144).unwrap();
    b.write_ue(0).unwrap();
    b.write_bits(8, 241).unwrap();
    let (pt, tree) = parsed(&message(b), 0, layout);
    assert_eq!(
        pt.sublayers[0]
            .unwrap()
            .pt_cpb_removal_delay_delta_enabled_flag,
        Some(true)
    );
    assert_eq!(
        pt.sublayers[1].unwrap().pt_cpb_removal_delay_minus1,
        Some(370)
    );
    assert_eq!(pt.pt_dpb_output_delay, 144);
    assert!(pt.du_cpb.unwrap().units.is_empty());
    assert_eq!(pt.pt_display_elemental_periods_minus1, 241);
    for field in [
        "pt_cpb_removal_delay_delta_idx",
        "pt_du_common_cpb_removal_delay_flag",
        "pt_num_nalus_in_du_minus1",
    ] {
        assert!(tree.find_by_path(field).is_none());
    }
}

fn invalid(bytes: &[u8], layout: VvcPictureTimingLayout, name: &str) {
    let mut raw = bytes[..bytes.len() - 1].to_vec();
    // The next PT has no layout and remains independently inspectable.
    let next = raw.len();
    raw.extend([1, 1, 0x60, 0x80]);
    let report = inspect_pt(&raw, 1, |offset| (offset == 2).then_some(layout));
    let sei = report.parsed.unwrap();
    assert!(matches!(codec(&sei, 0), VvcSeiPayload::Invalid(_)));
    assert_eq!(sei.messages[1].data, SeiData::Opaque);
    assert_eq!(
        node(&report.tree, "message[1].payload_type").span.start,
        BitPos::new(next as u32, 0)
    );
    let field = node(&report.tree, name);
    assert_eq!(report.tree.diagnostics.len(), 1, "{}", report.tree);
    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
    let pt = sei.timing_groups().next().unwrap().picture_timing.unwrap();
    assert!(pt.decode(&raw, layout, 1).is_err());
}

#[test]
fn malformed_pt_stops_at_the_physical_field_without_losing_the_next_message() {
    invalid(
        &message(du_prefix(1, 3)),
        du_layout(),
        "pt_cpb_removal_delay_delta_idx",
    );
    let layout = VvcPictureTimingLayout::try_from(&*bp()).unwrap();
    invalid(&[1, 1, 0x77, 0x80], layout, "pt_cpb_removal_delay_minus1");
    invalid(
        &[1, 4, 0, 0, 3, 0, 0x40, 0x80],
        layout,
        "payload_bit_equal_to_one",
    );
    let mut bp = bp();
    bp.du_hrd = None;
    bp.bp_use_alt_cpb_params_flag = Some(false);
    invalid(
        &[1, 3, 0, 0, 0x20, 0x80],
        VvcPictureTimingLayout::try_from(&*bp).unwrap(),
        "pt_cpb_alt_timing_info_present_flag",
    );
}

#[test]
fn du_counts_require_both_payload_bits_and_the_inclusive_detail_budget() {
    let cap = VvcPtDuCpb::MAX_UNITS;
    let layout = du_layout();
    for count in [cap, cap + 1] {
        let mut b = du_prefix(count, 2);
        b.write_bit(true);
        b.write_bits(14, 0x37).unwrap();
        invalid(&message(b.clone()), layout, "pt_num_decoding_units_minus1");
        for _ in 0..count {
            b.write_ue(0).unwrap();
        }
        b.write_bit(false);
        b.write_bits(8, 1).unwrap();
        let ebsp = message(b);
        let mut reader = ByteReader::from_slice(&ebsp);
        let parsed = Prefix
            .read_in_layer_with_layouts(
                &mut reader,
                Sei::<()>::F.payload_bytes,
                0,
                1,
                |_| Some(VvcTimingLayout::Picture(layout)),
                |_| None,
            )
            .unwrap();
        if count == cap {
            let VvcSeiPayload::PictureTiming(pt) = codec(&parsed, 0) else {
                panic!()
            };
            assert!(pt.heap_bytes() <= MAX_SEI_DETAIL_HEAP_BYTES);
            assert_eq!(pt.du_cpb.unwrap().units.len(), count);
        } else {
            assert!(matches!(codec(&parsed, 0), VvcSeiPayload::Invalid(_)));
        }
    }
}
