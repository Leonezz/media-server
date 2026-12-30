use super::buffering::{DU_BP, positive};
use super::picture_timing::inspect_timing;
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

fn layout(bp: &VvcBufferingPeriod) -> VvcDecodingUnitLayout {
    VvcDecodingUnitLayout::from_buffering_period(bp)
        .unwrap()
        .unwrap()
}

fn info(messages: &VvcSeiMessages, i: usize) -> &VvcDecodingUnitInfo {
    let SeiData::Codec(VvcSeiPayload::DecodingUnitInfo(info)) = &messages.messages[i].data else {
        panic!()
    };
    info
}

fn parse(
    body: &[u8],
    layout: VvcDecodingUnitLayout,
    tid: u8,
) -> (VvcDecodingUnitDelays, SyntaxTree) {
    let mut rbsp = vec![130, body.len() as u8];
    rbsp.extend_from_slice(body);
    rbsp.push(0x80);
    let ebsp = rbsp_vec_to_ebsp_bytes(rbsp);
    let (full, tree) = valid_report(
        inspect_timing(&ebsp, tid, |offset| {
            assert_eq!(offset, 2);
            Some(VvcTimingLayout::DecodingUnit(layout))
        }),
        &ebsp,
    );
    let (base, _) = valid(Prefix, &ebsp);
    let (_, _, prefix) = base
        .timing_groups()
        .next()
        .unwrap()
        .decoding_units()
        .next()
        .unwrap()
        .unwrap();
    let delays = prefix.decode_delays(body, layout, tid).unwrap();
    assert_eq!(
        info(&full, 0).dui_decoding_unit_idx,
        prefix.dui_decoding_unit_idx
    );
    assert_eq!(info(&full, 0).delays.as_deref(), Some(&delays));
    assert!(info(&base, 0).delays.is_none());
    (delays, tree)
}

#[test]
fn vtm_dui_index_and_delays_share_the_original_payload() {
    // VTM 24.0, two DUs with increments 50 and 0. Only the first
    // carries the 16-bit output delay.
    let bp = positive(DU_BP).0;
    let layout = layout(&bp);
    let raw = [130, 4, 0xb2, 0x80, 0, 0x40, 130, 2, 0x40, 0x10, 0x80];
    let (base, _) = valid(Prefix, &raw);
    assert_eq!(base.messages[0].interpreted_bits, 1);
    assert_eq!(base.messages[1].interpreted_bits, 3);
    assert_eq!(
        valid_report(inspect_timing(&raw, 0, |_| None), &raw).0,
        base
    );
    let (sei, tree) = valid_report(
        inspect_timing(&raw, 0, |_| Some(VvcTimingLayout::DecodingUnit(layout))),
        &raw,
    );
    for (i, expected) in [50, 0].into_iter().enumerate() {
        let du = info(&sei, i);
        assert_eq!(du.dui_decoding_unit_idx, i as u32);
        let delays = du.delays.as_deref().unwrap();
        assert_eq!(delays.removal_delay_increment(0), Some(expected));
        assert_eq!(delays.removal_delay_increment(1), None);
        assert_eq!(delays.dui_dpb_output_du_delay, (i == 0).then_some(0));
        assert_eq!(sei.messages[i].interpreted_bits, [25, 11][i]);
    }
    let field = node(
        &tree,
        "message[0].payload.decoding_unit_info.delays.sublayer[0].dui_du_cpb_removal_delay_increment",
    );
    assert_eq!(field.span.start, BitPos::new(2, 1));
    assert_eq!(field.span.end, BitPos::new(3, 0));
    assert_eq!(field.value, SyntaxValue::UInt(50));
    assert_eq!(tree.node_at_bit(field.span.start), BitHit::Node(field.id));
    let n = node(&tree, "dui_dpb_output_du_delay");
    assert_eq!(n.span.start, BitPos::new(3, 1));
    assert_eq!(n.span.end, BitPos::new(5, 1));
    assert!(
        tree.find_by_path("dui_sublayer_delays_present_flag")
            .is_none()
    );
    let partial = valid_report(
        inspect_timing(&raw, 0, |at| {
            (at == 8).then_some(VvcTimingLayout::DecodingUnit(layout))
        }),
        &raw,
    )
    .0;
    assert_eq!(partial.messages[0], base.messages[0]);
    assert_eq!(partial.messages[1], sei.messages[1]);
}

fn aligned(mut b: MsbBitWriter) -> Vec<u8> {
    if !b.bits_written().is_multiple_of(8) {
        b.write_bit(true);
    }
    b.into_vec()
}

#[test]
fn escaped_index_and_delay_keep_their_physical_coordinates() {
    let mut bp = positive(DU_BP).0;
    bp.bp_max_sublayers_minus1 = 3;
    let du = bp.du_hrd.as_mut().unwrap();
    du.bp_du_cpb_removal_delay_increment_length_minus1 = 31;
    du.bp_dpb_output_delay_du_length_minus1 = 31;
    let mut b = MsbBitWriter::new();
    b.write_ue((1 << 22) - 1).unwrap();
    b.write_bit(false);
    b.write_bit(true);
    b.write_bits(32, 0).unwrap();
    b.write_bits(32, 1).unwrap();
    b.write_bit(true);
    b.write_bits(32, u32::MAX.into()).unwrap();
    let (delays, tree) = parse(&aligned(b), layout(&bp), 1);
    assert_eq!(
        delays.dui_du_cpb_removal_delay_increment,
        [None, None, Some(0), Some(1), None, None, None]
    );
    assert_eq!(delays.removal_delay_increment(1), Some(1));
    assert_eq!(delays.removal_delay_increment(2), Some(0));
    assert_eq!(delays.dui_dpb_output_du_delay, Some(u32::MAX));
    let index = node(&tree, "dui_decoding_unit_idx");
    assert_eq!(index.span.effective_bits, 45);
    assert_eq!(&tree.ebsp_escapes[..2], &[4, 8]);
    assert_eq!(index.span.end, BitPos::new(9, 5));
    let n = node(&tree, "sublayer[1].dui_sublayer_delays_present_flag");
    assert_eq!(n.span.start, index.span.end);
    let increment = node(&tree, "sublayer[3].dui_du_cpb_removal_delay_increment");
    assert_eq!(increment.span.effective_bits, 32);
    assert!(increment.span.byte_range().len() > 5);
    assert_eq!(increment.value, SyntaxValue::UInt(1));
    assert!(
        tree.find_by_path("sublayer[3].dui_sublayer_delays_present_flag")
            .is_none()
    );
}

#[test]
fn cpb_and_dpb_have_independent_bp_placement_and_widths() {
    let mut bp = positive(DU_BP).0;
    let mut du = bp.du_hrd.unwrap();
    du.bp_du_dpb_params_in_pic_timing_sei_flag = true;
    bp.du_hrd = Some(du);
    let (d, t) = parse(&[0x8c], layout(&bp), 0);
    assert_eq!(d.removal_delay_increment(0), Some(12));
    assert!(
        t.find_by_path("dui_dpb_output_du_delay_present_flag")
            .is_none()
    );
    du.bp_du_dpb_params_in_pic_timing_sei_flag = false;
    du.bp_du_cpb_params_in_pic_timing_sei_flag = true;
    du.bp_dpb_output_delay_du_length_minus1 = 0;
    bp.du_hrd = Some(du);
    let (d, t) = parse(&[0xf0], layout(&bp), 0);
    assert_eq!(d.dui_dpb_output_du_delay, Some(1));
    assert!(t.find_by_path("sublayer[0]").is_none());
    du.bp_dpb_output_delay_du_length_minus1 = 32;
    bp.du_hrd = Some(du);
    assert!(VvcDecodingUnitLayout::from_buffering_period(&bp).is_err());
    du.bp_du_dpb_params_in_pic_timing_sei_flag = true;
    bp.du_hrd = Some(du);
    assert_eq!(
        VvcDecodingUnitLayout::from_buffering_period(&bp).unwrap(),
        None
    );
    bp.du_hrd = None;
    assert_eq!(
        VvcDecodingUnitLayout::from_buffering_period(&bp).unwrap(),
        None
    );
}

#[test]
fn malformed_delay_cannot_consume_the_next_index_or_hide_bad_alignment() {
    let layout = layout(&positive(DU_BP).0);
    for (body, name) in [
        ([0x80, 0x80], "dui_dpb_output_du_delay"),
        ([0x80, 0], "payload_bit_equal_to_one"),
    ] {
        let raw = [130, 2, body[0], body[1], 130, 2, 0x40, 0x10, 0x80];
        let report = inspect_timing(&raw, 0, |_| Some(VvcTimingLayout::DecodingUnit(layout)));
        let sei = report.parsed.unwrap();
        assert!(matches!(codec(&sei, 0), VvcSeiPayload::Invalid(_)));
        assert_eq!(info(&sei, 1).dui_decoding_unit_idx, 1);
        assert_eq!(report.tree.diagnostics.len(), 1);
        let n = node(&report.tree, name);
        assert_eq!(report.tree.diagnostics[0].node_id, n.id);
        assert!(n.span.end <= BitPos::new(4, 0));
        assert_eq!(
            node(&report.tree, "message[1].payload_type").span.start,
            BitPos::new(4, 0)
        );
        let (base, _) = valid(Prefix, &raw);
        let (_, _, prefix) = base
            .timing_groups()
            .next()
            .unwrap()
            .decoding_units()
            .next()
            .unwrap()
            .unwrap();
        assert!(prefix.decode_delays(&body, layout, 0).is_err());
    }
}
