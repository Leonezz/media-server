use std::sync::Arc;

use bytes::Bytes;
use codec_h26x::{ParameterEffect, ParameterKey, ParameterKind};
use wire_codec::{
    BitEncode, BitHit, BitPos, BitWrite, MsbBitWriter, NodeStatus, WireDecode, WireEncode,
    WireInspect, WireInspectWith,
};

use super::{parameters::valid_sps, *};
use crate::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, avcc::AvccNaluStream,
    nalu::NalUnit, pps::Pps,
};

const SPS: &[u8] = &[
    0x67, 0x64, 0, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 1, 0x10, 0, 0, 3, 0, 0x10, 0, 0, 3, 3,
    0xc0, 0xf1, 0x83, 0x19, 0x60,
];
const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

fn params() -> (Sps, Pps) {
    let mut s = Sps::try_from(&NalUnit::decode_exact(SPS).unwrap()).unwrap();
    let mut p = Pps::try_from((
        ChromaFormatIdc::Chroma420,
        &NalUnit::decode_exact(PPS).unwrap(),
    ))
    .unwrap();
    s.log2_max_frame_num_minus4 = 0;
    s.log2_max_pic_order_cnt_lsb_minus4 = Some(0);
    s.pic_order_cnt_type = 0;
    p.entropy_coding_mode_flag = true;
    p.pic_init_qp_minus26 = -3;
    p.num_ref_idx_10_default_active_minus1 = 0;
    p.num_ref_idx_11_default_active_minus1 = 0;
    p.weighted_pred_flag = false;
    p.weighted_bipred_idc = 1;
    p.deblocking_filter_control_present_flag = true;
    (s, p)
}

fn avcc(sps: &Sps, pps: &Pps) -> AvcDecoderConfigurationRecord {
    AvcDecoderConfigurationRecord::try_from((sps, pps)).unwrap()
}

fn sets() -> AvcParameterSets {
    let (s, p) = params();
    AvcParameterSets::from_avcc(&avcc(&s, &p))
}

fn coded(kind: u64) -> (Bytes, usize) {
    let mut w = MsbBitWriter::new();
    w.write_ue(0).unwrap();
    w.write_ue(kind).unwrap();
    w.write_ue(0).unwrap();
    w.write_bits(4, 0).unwrap();
    if kind == 7 {
        w.write_ue(3).unwrap();
    }
    w.write_bits(4, 5).unwrap();
    if kind == 1 {
        w.write_bit(true);
    }
    if kind < 2 {
        w.write_bit(false); // default reference counts
        w.write_bit(true);
        for op in [0, 1, 3] {
            w.write_ue(op).unwrap();
        } // modify L0 then stop
        if kind == 1 {
            w.write_bit(false); // no L1 modifications
            w.write_ue(0).unwrap();
            w.write_ue(0).unwrap();
            for _ in 0..2 {
                w.write_bit(true);
                w.write_se(1).unwrap();
                w.write_se(-1).unwrap();
                w.write_bit(false);
            }
        }
    }
    if kind == 7 {
        w.write_bits(2, 0).unwrap();
    } else if kind == 0 {
        w.write_bit(true);
        for op in [3, 0, 2, 0] {
            w.write_ue(op).unwrap();
        }
    }
    if kind < 2 {
        w.write_ue(2).unwrap();
    }
    w.write_se(-2).unwrap();
    w.write_ue(0).unwrap();
    w.write_se(1).unwrap();
    w.write_se(-3).unwrap();
    let end = w.bits_written();
    w.write_bits(16, 0xffff).unwrap(); // slice data is not part of the header
    let h = match kind {
        7 => 0x65,
        0 => 0x41,
        _ => 0x01,
    };
    (Bytes::from([&[h][..], &w.into_ebsp_bytes()].concat()), end)
}

#[test]
fn slice_type_aliases_retain_their_picture_constraint_and_exp_golomb_span() {
    use SliceType::*;
    use wire_codec::{RefOrigin, RefRole, ValueKey};

    // Non-reference slices with PPS 0, four-bit zero frame_num and POC, and
    // no weighting, CABAC or deblocking syntax. Each header starts at bit 8.
    let (sps, mut pps) = params();
    pps.entropy_coding_mode_flag = false;
    pps.weighted_bipred_idc = 0;
    pps.deblocking_filter_control_present_flag = false;
    let sets = AvcParameterSets::from_avcc(&avcc(&sps, &pps));
    for (code, expected, width, raw) in [
        (0, P, 1, &[0x01, 0xe0, 0x06][..]),
        (1, B, 3, &[0x01, 0xa8, 0x00, 0x60]),
        (2, I, 3, &[0x01, 0xb8, 0x06]),
        (3, SP, 5, &[0x01, 0x92, 0x00, 0x58]),
        (4, SI, 5, &[0x01, 0x96, 0x01, 0xc0]),
        (5, P, 5, &[0x01, 0x9a, 0x00, 0x60]),
        (6, B, 5, &[0x01, 0x9e, 0x00, 0x18]),
        (7, I, 7, &[0x01, 0x88, 0x80, 0x60]),
        (8, SP, 7, &[0x01, 0x89, 0x80, 0x16]),
        (9, SI, 7, &[0x01, 0x8a, 0x80, 0x70]),
    ] {
        let (parsed, _) = sets.parse_slice(raw).unwrap();
        let traced = SliceHeader::inspect_ebsp(
            NaluHeader::try_from(raw[0]).unwrap(),
            &raw[1..],
            Some(&sets),
        );
        assert_eq!(traced.parsed.unwrap(), parsed);
        assert_eq!(parsed.slice_type, expected);
        assert_eq!(parsed.requires_uniform_slice_type, code >= 5);
        assert_eq!(parsed.slice_type_code(), code);
        let report = NalUnit::inspect_slice_with(raw, &sets);
        assert!(report.is_ok());
        let node = report.tree.find_by_path("slice_header.slice_type").unwrap();
        assert_eq!(node.span.start.to_wire_bits(), 9);
        assert_eq!(node.span.effective_bits, width);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        let info = node.value_info().unwrap();
        assert_eq!(info.key, ValueKey::Exact(code.into()));
        assert_eq!(info.label, expected.inspect_label().unwrap());
        assert_eq!(info.summary.unwrap().contains("other slices"), code >= 5);
        assert!(
            node.semantics()
                .sources()
                .any(|(origin, source)| origin == RefOrigin::Table
                    && *source
                        == media_standards::H264_V15
                            .reference(RefRole::ValueTable, Some("Table 7-6")))
        );
    }
}

#[test]
fn invalid_and_truncated_slice_type_do_not_resolve_to_a_valid_alias() {
    let sets = sets();
    for (body, expected) in [(0x8b, NodeStatus::Invalid), (0x80, NodeStatus::Truncated)] {
        let raw = [0x01, body];
        let plain = sets.parse_slice(&raw).unwrap_err();
        let report = SliceHeader::inspect_ebsp(
            NaluHeader::try_from(raw[0]).unwrap(),
            &raw[1..],
            Some(&sets),
        );
        let error = report.parsed.unwrap_err();
        assert_eq!(
            std::mem::discriminant(&plain),
            std::mem::discriminant(&error)
        );
        let node = report.tree.find_by_path("slice_type").unwrap();
        assert_eq!(node.status, expected);
        assert_eq!(node.span.start.to_wire_bits(), 1);
        assert!(node.value_info().is_none());
        if expected == NodeStatus::Invalid {
            assert_eq!(node.value, SyntaxValue::UInt(10));
        }
    }
}

#[test]
fn idr_p_b_and_non_idr_i_stop_before_slice_data() {
    let sets = sets();
    for kind in [7, 0, 1, 2] {
        let (raw, bits) = coded(kind);
        let (slice, sps) = sets.parse_slice(&raw).unwrap();
        assert!(std::ptr::eq(sps, sets.sequences().next().unwrap()));
        let traced = SliceHeader::inspect_ebsp(
            NaluHeader::try_from(raw[0]).unwrap(),
            &raw[1..],
            Some(&sets),
        );
        assert_eq!(traced.parsed.unwrap(), slice);
        assert_eq!(slice.nal_ref_idc, raw[0] >> 5);
        assert_eq!(slice.active_refs, [u8::from(kind < 2), u8::from(kind == 1)]);
        assert_eq!(slice.delta_pic_order_cnt_bottom, 0);
        assert_eq!(slice.delta_pic_order_cnt, [0; 2]);
        assert_eq!(slice.bottom_field_flag, None);
        assert_eq!(slice.cabac_init_idc, (kind < 2).then_some(2));
        assert_eq!(
            slice.direct_spatial_mv_pred_flag,
            (kind == 1).then_some(true)
        );
        assert_eq!(
            slice.no_output_of_prior_pics_flag,
            (kind == 7).then_some(false)
        );
        if kind == 1 {
            let weights = slice.prediction_weights.as_ref().unwrap();
            assert_eq!((weights.luma_denom, weights.chroma_denom), (0, Some(0)));
            for list in &weights.lists {
                assert_eq!(
                    list,
                    &[[
                        Some(Weight {
                            scale: 1,
                            offset: -1
                        }),
                        None,
                        None
                    ]]
                );
            }
        } else {
            assert!(slice.prediction_weights.is_none());
        }
        let report = NalUnit::inspect_bytes_with(raw, &sets);
        assert!(
            report.tree.diagnostics.is_empty(),
            "{kind}: {:?}",
            report.tree.diagnostics
        );
        let node = |path| report.tree.find_by_path(path).unwrap();
        assert_eq!(node("slice_header").span.effective_bits, bits as u32);
        assert_eq!(node("slice_qp_delta").value, SyntaxValue::Int(-2));
        assert_eq!(node("slice_qp_y").value, SyntaxValue::Int(21));
        assert_eq!(node("slice_beta_offset_div2").value, SyntaxValue::Int(-3));
        let field = node("frame_num");
        assert_eq!(
            report.tree.node_at_bit(field.span.start),
            BitHit::Node(field.id)
        );
        match kind {
            7 => {
                assert_eq!(node("idr_pic_id").value, SyntaxValue::UInt(3));
                assert_eq!(slice.marking, RefMarking::Idr { long_term: false });
            }
            0 => {
                for (path, label) in [
                    ("list0[0].modification_of_pic_nums_idc", "Subtract"),
                    ("list0[1].modification_of_pic_nums_idc", "End"),
                    ("adaptive_ref_pic_marking_mode_flag", "Adaptive"),
                    (
                        "operation[0].memory_management_control_operation",
                        "Assign long-term index",
                    ),
                    ("operation[1].memory_management_control_operation", "End"),
                    ("cabac_init_idc", "Initialization set 2"),
                    ("disable_deblocking_filter_idc", "Enabled"),
                ] {
                    assert_eq!(node(path).value_info().unwrap().label, label, "{path}");
                }
                assert_eq!(node("long_term_frame_idx").value, SyntaxValue::UInt(2));
                assert_eq!(node("abs_diff_pic_num_minus1").value, SyntaxValue::UInt(1));
                assert_eq!(slice.modifications[0], [RefModification::Subtract(2)]);
                assert_eq!(
                    slice.marking,
                    RefMarking::Adaptive(vec![Mmco::AssignLong {
                        difference: 1,
                        index: 2,
                    }])
                );
            }
            1 => assert_eq!(node("luma_offset_l1").value, SyntaxValue::Int(-1)),
            _ => assert!(report.tree.find_by_path("idr_pic_id").is_none()),
        }
    }
}

#[test]
fn b_slice_retains_ordered_overrides_both_lists_and_mmco_operands() {
    let (mut s, mut p) = params();
    s.max_num_ref_frames = 4;
    p.weighted_bipred_idc = 0;
    p.bottom_field_pic_order_in_frame_present_flag = true;
    let sets = AvcParameterSets::from_avcc(&avcc(&s, &p));
    let build = |difference: u64, operations: Option<&[u64]>| {
        let mut w = MsbBitWriter::new();
        for value in [0, 1, 0] {
            w.write_ue(value).unwrap();
        }
        w.write_bits(8, 0x65).unwrap(); // frame 6, POC LSB 5
        w.write_se(-2).unwrap();
        w.write_bit(true); // direct prediction
        w.write_bit(true); // override counts
        w.write_ue(1).unwrap();
        w.write_ue(0).unwrap();
        w.write_bit(true);
        for value in [1, difference, 2, 1, 3] {
            w.write_ue(value).unwrap();
        }
        w.write_bit(true);
        for value in [0, 2, 3] {
            w.write_ue(value).unwrap();
        }
        w.write_bit(operations.is_some());
        for &op in operations.unwrap_or_default() {
            w.write_ue(op).unwrap();
        }
        w.write_ue(1).unwrap(); // CABAC
        w.write_se(0).unwrap();
        w.write_ue(1).unwrap(); // no deblocking
        w.write_rbsp_trailing_bits();
        [&[0x41][..], &w.into_ebsp_bytes()].concat()
    };
    let nal = build(15, Some(&[4, 3, 1, 0, 2, 1, 3, 1, 1, 6, 2, 0]));
    let (slice, _) = sets.parse_slice(&nal).unwrap();
    assert_eq!(slice.active_refs, [2, 1]);
    assert_eq!(slice.delta_pic_order_cnt_bottom, -2);
    assert_eq!(
        slice.modifications[0],
        [RefModification::Add(16), RefModification::LongTerm(1)]
    );
    assert_eq!(slice.modifications[1], [RefModification::Subtract(3)]);
    assert_eq!(
        slice.marking,
        RefMarking::Adaptive(vec![
            Mmco::SetMaxLongPlusOne(3),
            Mmco::ForgetShort(1),
            Mmco::ForgetLong(1),
            Mmco::AssignLong {
                difference: 2,
                index: 1
            },
            Mmco::MarkLong(2),
        ])
    );
    assert_eq!(
        sets.parse_slice(&build(0, None)).unwrap().0.marking,
        RefMarking::Sliding
    );
    assert_eq!(
        sets.parse_slice(&build(0, Some(&[5, 0])))
            .unwrap()
            .0
            .marking,
        RefMarking::Adaptive(vec![Mmco::Reset])
    );
    assert!(sets.parse_slice(&build(16, None)).is_err());
    for ops in [
        [1, u64::MAX - 1, 0],
        [1, 15, 0],
        [2, 4, 0],
        [4, 5, 0],
        [6, 4, 0],
    ] {
        assert!(sets.parse_slice(&build(0, Some(&ops))).is_err());
    }
}

#[test]
fn first_vcl_test_compares_picture_identity_not_macroblock_or_reference_priority() {
    let (mut s, mut p) = params();
    s.pic_order_cnt_type = 1;
    s.log2_max_pic_order_cnt_lsb_minus4 = None;
    s.pic_order_cnt_type_1 = Some(
        crate::sps::PicOrderCntType1::decode_bits_cursor(&mut OwnedRbspBitReader::new([0x70]))
            .unwrap(),
    );
    p.bottom_field_pic_order_in_frame_present_flag = true;
    let sets = AvcParameterSets::from_avcc(&avcc(&s, &p));
    let mut w = MsbBitWriter::new();
    for value in [0, 2, 0] {
        w.write_ue(value).unwrap();
    }
    w.write_bits(4, 5).unwrap();
    w.write_se(-5).unwrap();
    w.write_se(4).unwrap();
    w.write_bit(false);
    w.write_se(0).unwrap();
    w.write_ue(1).unwrap();
    w.write_rbsp_trailing_bits();
    let nal = [&[0x41][..], &w.into_ebsp_bytes()].concat();
    let (slice, _) = sets.parse_slice(&nal).unwrap();
    assert_eq!(slice.delta_pic_order_cnt, [-5, 4]);
    let mut next = slice.clone();
    next.first_mb_in_slice = 7;
    next.nal_ref_idc = 1;
    next.slice_type = SliceType::P;
    assert!(slice.same_picture(&next));
    let changes: &[fn(&mut SliceHeader)] = &[
        |s| s.nal_ref_idc = 0,
        |s| s.frame_num += 1,
        |s| s.pic_parameter_set_id += 1,
        |s| s.field_pic_flag = Some(true),
        |s| s.delta_pic_order_cnt[0] += 1,
        |s| s.delta_pic_order_cnt[1] += 1,
        |s| s.idr_pic_id = Some(0),
    ];
    for change in changes {
        let mut changed = next.clone();
        change(&mut changed);
        assert!(!slice.same_picture(&changed));
    }
    let sets = self::sets();
    let (idr, _) = sets.parse_slice(&coded(7).0).unwrap();
    let mut changed = idr.clone();
    changed.idr_pic_id = Some(4);
    assert!(!idr.same_picture(&changed));
    changed = idr.clone();
    changed.pic_order_cnt_lsb = Some(6);
    assert!(!idr.same_picture(&changed));
    changed = idr.clone();
    changed.delta_pic_order_cnt_bottom = 1;
    assert!(!idr.same_picture(&changed));
    changed.field_pic_flag = Some(true);
    changed.bottom_field_flag = Some(true);
    let mut top = changed.clone();
    top.bottom_field_flag = Some(false);
    assert!(!top.same_picture(&changed));
}

#[test]
fn fast_parser_rejects_invalid_prefixes_but_does_not_scan_slice_data() {
    let sets = sets();
    for bytes in [&[][..], SPS, PPS, &[0x81], &[0x65, 0x80], &[0x05, 0xff]] {
        assert!(sets.parse_slice(bytes).is_err());
    }
    let error = sets.parse_slice(&[0x41, 0, 0, 3, 8, 0xff]).unwrap_err();
    assert!(error.to_string().contains("EBSP"));
    let (nal, _) = coded(0);
    let with_tail = [nal.as_ref(), &[0, 0, 3, 8]].concat();
    assert_eq!(
        sets.parse_slice(&nal).unwrap().0,
        sets.parse_slice(&with_tail).unwrap().0
    );
}

#[test]
fn missing_context_and_truncation_keep_readable_fields() {
    let (raw, _) = coded(7);
    let report = NalUnit::inspect_bytes(raw.clone());
    assert!(report.tree.find_by_path("pic_parameter_set_id").is_some());
    assert!(report.tree.find_by_path("frame_num").is_none());
    assert!(
        report.tree.diagnostics[0]
            .message
            .contains("missing H.264 PPS #0")
    );
    for len in 1..=3 {
        let report = NalUnit::inspect_bytes_with(raw.slice(..len), &sets());
        assert_eq!(
            report.tree.find_by_path("slice_header").unwrap().status,
            NodeStatus::Truncated
        );
        assert!(report.tree.diagnostics[0].span.byte_range().end <= len);
    }
}

#[test]
fn decoder_configuration_replays_every_parameter_set_in_dependency_order() {
    let mut sets = AvcParameterSets::default();
    let (mut s, mut p) = params();
    s.seq_parameter_set_id = 1;
    p.seq_parameter_set_id = 1;
    p.pic_parameter_set_id = 9;
    let another_sps = NalUnit::from(&s).encode_to_bytes().unwrap();
    let another_pps = NalUnit::from(&p).encode_to_bytes().unwrap();
    assert!(sets.observe_bytes(another_sps.clone()));
    assert!(sets.observe_bytes(another_pps.clone()));
    assert!(sets.observe_bytes(Bytes::from_static(SPS)));
    assert!(sets.observe_bytes(Bytes::from_static(PPS)));
    let mut expected = Vec::new();
    for nal in [SPS, &another_sps, PPS, &another_pps] {
        expected.extend_from_slice(&[0, 0, 0, 1]);
        expected.extend_from_slice(nal);
    }
    assert_eq!(sets.annex_b(), expected);
}

#[test]
fn in_band_config_suspends_incompatible_pps_until_their_parsing_context_returns() {
    let mut active = sets();
    let initial = active.clone();
    let (mut s, mut p) = params();
    p.pic_parameter_set_id = 9;
    active.update_from_avcc(&avcc(&s, &p));
    assert!(active.decoder_ebsp(0).is_some());
    assert!(active.decoder_ebsp(9).is_some());
    assert!(initial.decoder_ebsp(9).is_none());
    let base = avcc(&s, &p);
    let record = active.decoder_record(Some(&base)).unwrap().unwrap();
    assert_eq!(record.num_of_picture_parameter_sets, 2);
    assert_eq!(
        record.picture_parameter_sets[0]
            .parameter_set
            .pic_parameter_set_id,
        9
    );

    // Changing chroma suspends the old parse. Only PPS 9 is transmitted again.
    s.profile_idc_related.as_mut().unwrap().chroma_format_idc = ChromaFormatIdc::Chroma422;
    let mut effects = Vec::new();
    active.update_from_avcc_with(&avcc(&s, &p), |ordinal, effect| {
        effects.push((ordinal, effect))
    });
    let pps0 = ParameterKey::new(ParameterKind::Pps, 0);
    let pps9 = ParameterKey::new(ParameterKind::Pps, 9);
    let sps0 = ParameterKey::new(ParameterKind::Sps, 0);
    assert_eq!(
        effects,
        [
            (0, ParameterEffect::Suspended(pps0)),
            (0, ParameterEffect::Suspended(pps9)),
            (0, ParameterEffect::Installed(sps0)),
            (1, ParameterEffect::Installed(pps9)),
        ]
    );
    assert!(active.decoder_ebsp(0).is_none());
    assert!(active.decoder_ebsp(9).is_some());
    assert!(initial.decoder_ebsp(0).is_some());

    // PPS 0 is still bound to the original parse. The repeated PPS 9
    // now belongs to the new chroma context despite identical bytes.
    let (s, _) = params();
    assert_eq!(
        observe_effects(&mut active, &NalUnit::from(&s)),
        [
            ParameterEffect::Resumed(pps0),
            ParameterEffect::Suspended(pps9),
            ParameterEffect::Installed(sps0),
        ]
    );
    assert_eq!(active.decoder_ebsp(0), initial.decoder_ebsp(0));
    assert!(active.decoder_ebsp(9).is_none());
}

const CAVLC: &[u8] = include_bytes!("../../../../analyzer/decode/tests/avc_cavlc.h264");
const CABAC: &[u8] = include_bytes!("../../../../analyzer/decode/tests/avc_cabac.h264");
// #890: High, SPS 0, explicit 8-bit 4:2:0, same 64×64 map as CAVLC.
const HIGH_420: &[u8] = &[
    0x67, 0x64, 0x00, 0x0a, 0xac, 0xb4, 0x21, 0x34, 0x20, 0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00,
    0x06, 0x41, 0xe2, 0x44, 0xd4,
];

fn first_nals<const N: usize>(data: &[u8]) -> [&[u8]; N] {
    let mut ranges = wire_codec::nalu::find_annexb_nalu_ranges(data);
    std::array::from_fn(|_| &data[ranges.next().unwrap().1])
}

fn observe_effects(sets: &mut AvcParameterSets, nal: &NalUnit) -> Vec<ParameterEffect> {
    let mut effects = Vec::new();
    let changed = sets.try_observe_with(nal, |e| effects.push(e)).unwrap();
    assert_eq!(changed, effects.iter().any(|e| e.changed()));
    effects
}

const INSTALLED_SPS_0: ParameterEffect =
    ParameterEffect::Installed(ParameterKey::new(ParameterKind::Sps, 0));
const PPS_0: ParameterKey = ParameterKey::new(ParameterKind::Pps, 0);
const SUSPENDED_PPS_0: ParameterEffect = ParameterEffect::Suspended(PPS_0);

#[test]
fn sps_replacement_preserves_the_original_pps_across_implicit_and_explicit_420() {
    let [baseline, pps, idr] = first_nals(CAVLC);
    let pps = NalUnit::decode_exact(pps).unwrap();
    for (first, next) in [(baseline, HIGH_420), (HIGH_420, baseline)] {
        let mut sets = AvcParameterSets::default();
        assert_eq!(
            observe_effects(&mut sets, &NalUnit::decode_exact(first).unwrap()),
            [INSTALLED_SPS_0]
        );
        assert_eq!(
            observe_effects(&mut sets, &pps),
            [ParameterEffect::Installed(PPS_0)]
        );
        let original = sets.clone();
        let (slice, old) = original.parse_slice(idr).unwrap();
        assert_eq!(slice.idr_pic_id, Some(0));

        let replacement = NalUnit::decode_exact(next).unwrap();
        assert_eq!(observe_effects(&mut sets, &replacement), [INSTALLED_SPS_0]);
        assert!(Arc::ptr_eq(&original.pictures, &sets.pictures));
        assert_eq!(
            original.decoder_ebsp(0),
            Some((&first[1..], pps.body.as_ref()))
        );
        assert_eq!(sets.decoder_ebsp(0), Some((&next[1..], pps.body.as_ref())));
        let (second, new) = sets.parse_slice(idr).unwrap();
        assert_eq!(slice, second);
        assert_ne!(old.get_chroma_format_idc(), new.get_chroma_format_idc());
        assert_eq!(old.effective_chroma_format(), new.effective_chroma_format());
        assert_eq!(sets.pps_chroma(&pps.body), Some(ChromaFormatIdc::Chroma420));
        let report = NalUnit::inspect_slice_with(idr, &sets);
        assert!(report.tree.diagnostics.is_empty());
        assert_eq!(report.parsed.unwrap(), NalUnit::decode_exact(idr).unwrap());
        assert_eq!(
            sets.decoder_record(None)
                .unwrap()
                .unwrap()
                .avc_profile_indication,
            next[1]
        );

        // An incremental avcC with just the new SPS has the same effect.
        let update = AvcDecoderConfigurationRecord::try_from_parameter_sets(
            next[1..4].try_into().unwrap(),
            std::slice::from_ref(new),
            &[],
        )
        .unwrap();
        let mut from_record = original.clone();
        let mut effects = Vec::new();
        from_record.update_from_avcc_with(&update, |i, e| effects.push((i, e)));
        assert_eq!(effects, [(0, INSTALLED_SPS_0)]);
        assert!(Arc::ptr_eq(&original.pictures, &from_record.pictures));
        assert_eq!(from_record.decoder_ebsp(0), sets.decoder_ebsp(0));

        // Only a physical PPS repeat is an unchanged declaration.
        assert_eq!(
            observe_effects(&mut sets, &pps),
            [ParameterEffect::Unchanged(PPS_0)]
        );
    }
}

#[test]
fn sps_replacement_checks_the_referenced_profile_and_leaves_other_ids_alone() {
    let [baseline, cavlc] = first_nals(CAVLC);
    let [main, cabac] = first_nals(CABAC);
    let [high_422] = first_nals(include_bytes!("../../tests/fixtures/422-cavlc.264"));
    let (mut other_sps, mut other_pps) = params();
    other_sps.seq_parameter_set_id = 1;
    other_pps.seq_parameter_set_id = 1;
    other_pps.pic_parameter_set_id = 9;
    let other = AvcParameterSets::from_avcc(&avcc(&other_sps, &other_pps));
    for (pps, next, keep) in [
        (cabac, main, true),
        (cabac, baseline, false),
        (PPS, main, false), // Main allows CABAC but forbids the PPS extension.
        (cavlc, high_422, false),
    ] {
        let mut sets = other.clone();
        assert!(sets.observe_bytes(Bytes::from_static(HIGH_420)));
        assert!(sets.observe_bytes(Bytes::from_static(pps)));
        let effects = observe_effects(&mut sets, &NalUnit::decode_exact(next).unwrap());
        if keep {
            assert_eq!(effects, [INSTALLED_SPS_0]);
            assert_eq!(sets.decoder_ebsp(0), Some((&next[1..], &pps[1..])));
        } else {
            assert_eq!(effects, [SUSPENDED_PPS_0, INSTALLED_SPS_0]);
            assert!(sets.decoder_ebsp(0).is_none());
        }
        assert_eq!(sets.decoder_ebsp(9), other.decoder_ebsp(9));
    }
}

#[test]
fn a_suspended_pps_has_one_owner_until_replaced_or_removed() {
    let [main, cabac, idr] = first_nals(CABAC);
    let [baseline, cavlc] = first_nals(CAVLC);
    let mut sets = AvcParameterSets::default();
    assert!(sets.observe_bytes(Bytes::from_static(main)));
    assert!(sets.observe_bytes(Bytes::from_static(cabac)));
    let original = sets.clone();
    let mut effects = Vec::new();
    let update = |nal: &'static [u8]| {
        let sps = Sps::from_complete_ebsp(&nal[1..]).unwrap();
        AvcDecoderConfigurationRecord::try_from_parameter_sets(
            nal[1..4].try_into().unwrap(),
            &[sps],
            &[],
        )
        .unwrap()
    };
    sets.update_from_avcc_with(&update(baseline), |i, e| effects.push((i, e)));
    assert_eq!(effects, [(0, SUSPENDED_PPS_0), (0, INSTALLED_SPS_0)]);
    assert!(sets.decoder_ebsp(0).is_none());
    assert!(sets.decoder_record(None).unwrap().is_none());
    assert_eq!(sets.annex_b(), [&[0, 0, 0, 1][..], baseline].concat());
    assert!(matches!(
        sets.parse_slice(idr),
        Err(H264CodecError::IncompatiblePps { id: 0, sps_id: 0 })
    ));
    let traced = SliceHeader::inspect_ebsp(
        NaluHeader::try_from(idr[0]).unwrap(),
        &idr[1..],
        Some(&sets),
    );
    assert!(matches!(
        traced.parsed,
        Err(H264CodecError::IncompatiblePps { id: 0, sps_id: 0 })
    ));
    assert!(traced.tree.find_by_path("pic_parameter_set_id").is_some());
    assert!(traced.tree.find_by_path("frame_num").is_none());

    // The repeat has the same syntax context. It cannot make CABAC usable
    // under Baseline or transfer ownership from the earlier declaration.
    assert_eq!(
        observe_effects(&mut sets, &NalUnit::decode_exact(cabac).unwrap()),
        [ParameterEffect::Unchanged(PPS_0)]
    );
    assert!(sets.decoder_ebsp(0).is_none());
    let suspended = sets.clone();
    effects.clear();
    sets.update_from_avcc_with(&update(main), |i, e| effects.push((i, e)));
    assert_eq!(
        effects,
        [(0, ParameterEffect::Resumed(PPS_0)), (0, INSTALLED_SPS_0)]
    );
    assert!(Arc::ptr_eq(&sets.pictures, &original.pictures));
    assert_eq!(sets.decoder_ebsp(0), original.decoder_ebsp(0));
    assert_eq!(sets.annex_b(), original.annex_b());
    assert_eq!(
        sets.parse_slice(idr).unwrap().0,
        original.parse_slice(idr).unwrap().0
    );
    assert!(suspended.decoder_ebsp(0).is_none());

    let main = NalUnit::decode_exact(main).unwrap();
    let mut replaced = suspended.clone();
    assert_eq!(
        observe_effects(&mut replaced, &NalUnit::decode_exact(cavlc).unwrap()),
        [ParameterEffect::Installed(PPS_0)]
    );
    assert_eq!(observe_effects(&mut replaced, &main), [INSTALLED_SPS_0]);
    assert_eq!(replaced.decoder_ebsp(0).unwrap().1, &cavlc[1..]);
    let mut removed = suspended;
    removed.remove_picture(0);
    assert_eq!(observe_effects(&mut removed, &main), [INSTALLED_SPS_0]);
    assert!(removed.decoder_ebsp(0).is_none());
    assert!(matches!(
        removed.parse_slice(idr),
        Err(H264CodecError::MissingPps { id: 0 })
    ));
}

#[test]
fn sps_replacement_rechecks_luma_qp_at_the_new_bit_depth() {
    let [high10] = first_nals(include_bytes!("../../tests/fixtures/high10-cavlc.264"));
    let mut sets = AvcParameterSets::default();
    assert!(sets.observe_bytes(Bytes::from_static(high10)));
    let (_, mut pps) = params();
    // §7.4.2.2: both fit at 10 bits, only -26 still fits at 8 bits.
    for (id, qp) in [(0, -27), (1, -26)] {
        pps.pic_parameter_set_id = id;
        pps.pic_init_qp_minus26 = qp;
        assert!(sets.try_observe(&NalUnit::from(&pps)).unwrap());
    }
    assert_eq!(
        observe_effects(&mut sets, &NalUnit::decode_exact(HIGH_420).unwrap()),
        [SUSPENDED_PPS_0, INSTALLED_SPS_0]
    );
    assert!(sets.decoder_ebsp(0).is_none());
    assert!(sets.decoder_ebsp(1).is_some());
    assert_eq!(
        observe_effects(&mut sets, &NalUnit::decode_exact(high10).unwrap()),
        [ParameterEffect::Resumed(PPS_0), INSTALLED_SPS_0]
    );
    assert!(sets.decoder_ebsp(0).is_some());
}

#[test]
fn sps_replacement_rechecks_fmo_against_the_map_grid_and_profile() {
    // JM 19 Baseline 4×4 map units. Type 6 only needs the same count.
    // Type 2's second rectangle spans addresses 5..=11: columns 1..=3
    // at width 4, but invalid columns 5..=3 at width 8 (§7.4.2.2).
    let [sps, map] = first_nals(include_bytes!("../../tests/fixtures/fmo-6.264"));
    let [_, rects] = first_nals(include_bytes!("../../tests/fixtures/fmo-2.264"));
    let mut sets = AvcParameterSets::default();
    assert!(sets.observe_bytes(Bytes::from_static(sps)));
    assert!(sets.observe_bytes(Bytes::from_static(map)));
    let [constrained_baseline] = first_nals(CAVLC);
    for next in [constrained_baseline, HIGH_420] {
        assert_eq!(
            observe_effects(&mut sets.clone(), &NalUnit::decode_exact(next).unwrap()),
            [SUSPENDED_PPS_0, INSTALLED_SPS_0]
        );
    }

    let mut rectangles = Pps::try_from((
        ChromaFormatIdc::Chroma420,
        &NalUnit::decode_exact(rects).unwrap(),
    ))
    .unwrap();
    rectangles.pic_parameter_set_id = 1;
    assert!(sets.try_observe(&NalUnit::from(&rectangles)).unwrap());
    let mut resized = Sps::from_complete_ebsp(&sps[1..]).unwrap();
    resized.pic_width_in_mbs_minus1 = 7;
    resized.pic_height_in_map_units_minus1 = 1;
    assert_eq!(
        observe_effects(&mut sets, &NalUnit::from(&resized)),
        [
            ParameterEffect::Suspended(ParameterKey::new(ParameterKind::Pps, 1)),
            INSTALLED_SPS_0
        ]
    );
    assert_eq!(sets.decoder_ebsp(0).unwrap().1, &map[1..]);
    resized.pic_height_in_map_units_minus1 = 2;
    assert_eq!(
        observe_effects(&mut sets, &NalUnit::from(&resized)),
        [SUSPENDED_PPS_0, INSTALLED_SPS_0]
    );
    assert!(sets.decoder_record(None).unwrap().is_none());
    assert_eq!(
        observe_effects(&mut sets, &NalUnit::decode_exact(sps).unwrap()),
        [
            ParameterEffect::Resumed(PPS_0),
            ParameterEffect::Resumed(ParameterKey::new(ParameterKind::Pps, 1)),
            INSTALLED_SPS_0
        ]
    );
}

#[cfg(feature = "decode")]
#[test]
fn preflight_decode_and_inspection_distinguish_incompatible_and_missing_pps() {
    use crate::decode::{Capture, DecodeError, Decoder, Slice};

    let [main, cabac, idr] = first_nals(CABAC);
    let [baseline] = first_nals(CAVLC);
    let mut sets = AvcParameterSets::default();
    for nal in [main, cabac, baseline] {
        assert!(sets.observe_bytes(Bytes::from_static(nal)));
    }
    let failures = |parameters: &AvcParameterSets| {
        let slice = Slice {
            nal: idr,
            parameters,
        };
        let mut decoder = Decoder::default();
        [
            slice.check_configuration().unwrap_err(),
            decoder
                .decode(0, &[slice], Capture::default(), || false)
                .unwrap_err(),
            decoder
                .inspect(0, &[slice], 0, Capture::default(), || false)
                .parsed
                .unwrap_err(),
        ]
    };
    for error in failures(&sets) {
        assert!(error.is_unsupported());
        assert!(matches!(
            error,
            DecodeError::Header(H264CodecError::IncompatiblePps { id: 0, sps_id: 0 })
        ));
    }
    assert!(sets.observe_bytes(Bytes::from_static(main)));
    let restored = Slice {
        nal: idr,
        parameters: &sets,
    };
    assert_eq!(restored.check_configuration().unwrap(), None);
    sets.remove_picture(0);
    for error in failures(&sets) {
        assert!(!error.is_unsupported());
        assert!(matches!(
            error,
            DecodeError::Header(H264CodecError::MissingPps { id: 0 })
        ));
    }
}

#[cfg(feature = "decode")]
#[test]
fn returning_to_main_decodes_the_original_cabac_pps_without_retransmission() {
    use crate::decode::{Capture, Decoder, Slice};
    use crate::nalu_type::NALUType;

    let [main, cabac, idr, predicted, b] = first_nals(CABAC);
    let [baseline] = first_nals(CAVLC);
    // libx264 64×64 gray, Baseline, QP 24. PPS 1 and both slices use
    // pic_parameter_set_id = 1. The intervening SPS still replaces SPS 0.
    let cavlc = &[0x68, 0x53, 0x82, 0xcb, 0x20][..];
    let gray = &[
        0x65, 0x88, 0x41, 0x0e, 0x89, 0x8a, 0x03, 0x27, 0x27, 0x27, 0x5d, 0x75, 0xd7, 0x5d, 0x75,
        0xd7, 0x5d, 0x75, 0xd7, 0x80,
    ][..];
    let repeat = &[0x41, 0x99, 0x08, 0xa0, 0x8c][..];
    for middle in [&[baseline][..], &[baseline, cavlc, gray, repeat]] {
        let mut sets = AvcParameterSets::default();
        let mut decoder = Decoder::default();
        let mut pictures = Vec::new();
        for nal in [main, cabac, idr, predicted, b]
            .into_iter()
            .chain(middle.iter().copied())
            .chain([main, idr, predicted, b])
        {
            if NALUType::from_header_byte(nal[0])
                .parameter_kind()
                .is_some()
            {
                assert!(sets.observe_bytes(Bytes::from_static(nal)));
            } else {
                let input = Slice {
                    nal,
                    parameters: &sets,
                };
                let picture = decoder
                    .decode(pictures.len() as u32, &[input], Capture::default(), || {
                        false
                    })
                    .unwrap();
                pictures.push(picture.pixels);
            }
        }
        assert_eq!(pictures[..3], pictures[pictures.len() - 3..]);
    }
}

#[cfg(feature = "decode")]
#[test]
fn sps_replacement_decodes_the_next_idr_without_repeating_the_pps() {
    use crate::decode::{Capture, Decoder, Slice};

    // §7.4.3: separate the two identical IDRs in #890 by the source P
    // picture, since consecutive IDR access units must differ in idr_pic_id.
    let [baseline, pps, idr, predicted] = first_nals(CAVLC);
    for (first, next) in [(baseline, HIGH_420), (HIGH_420, baseline)] {
        let mut sets = AvcParameterSets::default();
        let mut decoder = Decoder::default();
        let mut decode = |id, nal, parameters| {
            decoder
                .decode(id, &[Slice { nal, parameters }], Capture::default(), || {
                    false
                })
                .unwrap()
                .pixels
        };
        assert!(sets.observe_bytes(Bytes::from_static(first)));
        assert!(sets.observe_bytes(Bytes::from_static(pps)));
        let original = sets.clone();
        let pixels = decode(0, idr, &original);
        assert_ne!(pixels, decode(1, predicted, &original));
        assert!(sets.observe_bytes(Bytes::from_static(next)));
        assert_eq!(pixels, decode(2, idr, &sets));
    }
}

#[test]
fn avcc_reports_skipped_and_repeated_entries_without_moving_their_ordinals() {
    let (s, p) = params();
    let mut record = avcc(&s, &p);
    let mut invalid = record.sequence_parameter_sets[0].clone();
    invalid.parameter_set.log2_max_frame_num_minus4 = 13;
    record.sequence_parameter_sets.insert(0, invalid);
    record.num_of_sequence_parameter_sets += 1;
    record
        .picture_parameter_sets
        .push(record.picture_parameter_sets[0].clone());
    record.num_of_picture_parameter_sets += 1;

    let mut active = AvcParameterSets::default();
    let mut effects = Vec::new();
    active.update_from_avcc_with(&record, |ordinal, effect| effects.push((ordinal, effect)));
    let pps = ParameterKey::new(ParameterKind::Pps, 0);
    assert_eq!(
        effects,
        [
            (
                0,
                ParameterEffect::Rejected {
                    kind: ParameterKind::Sps,
                    id: Some(0)
                }
            ),
            (
                1,
                ParameterEffect::Installed(ParameterKey::new(ParameterKind::Sps, 0))
            ),
            (2, ParameterEffect::Installed(pps)),
            (3, ParameterEffect::Unchanged(pps)),
        ]
    );
    assert_eq!(
        active.annex_b(),
        AvcParameterSets::from_avcc(&record).annex_b()
    );
}

#[test]
fn invalid_crop_cannot_replace_an_active_sps() {
    let (mut s, _) = params();
    let mut sets = sets();
    let before = sets.annex_b();
    for (left, bottom) in [(0x7fff_ffff, 0), (0, 360)] {
        s.frame_cropping = Some(crate::sps::FrameCropping {
            frame_crop_left_offset: left,
            frame_crop_right_offset: 1,
            frame_crop_top_offset: 0,
            frame_crop_bottom_offset: bottom,
        });
        assert!(!valid_sps(&s));
        assert!(!sets.observe_bytes(NalUnit::from(&s).encode_to_bytes().unwrap()));
        assert_eq!(sets.annex_b(), before);
    }
    s.profile_idc_related.as_mut().unwrap().chroma_format_idc = ChromaFormatIdc::Chroma422;
    assert!(valid_sps(&s));
    assert_eq!(s.get_video_height(), 360);
}

#[test]
fn strict_parameters_distinguish_missing_dependencies_from_invalid_bytes() {
    use crate::errors::H264CodecError;
    let mut sets = AvcParameterSets::default();
    let pps = NalUnit::decode_exact(PPS).unwrap();
    let mut effects = Vec::new();
    assert!(matches!(
        sets.try_observe_with(&pps, |effect| effects.push(effect)),
        Err(H264CodecError::MissingSps { id: 0 })
    ));
    assert_eq!(
        effects,
        [ParameterEffect::Rejected {
            kind: ParameterKind::Pps,
            id: Some(0)
        }]
    );
    assert!(
        sets.try_observe(&NalUnit::decode_exact(SPS).unwrap())
            .unwrap()
    );
    assert!(sets.try_observe(&pps).unwrap());
    assert!(!sets.try_observe(&pps).unwrap());
    let snapshot = sets.annex_b();
    let no_ref = NalUnit::decode_exact(Bytes::from_static(&[0x08, 0x80])).unwrap();
    assert!(matches!(
        sets.try_observe(&no_ref),
        Err(H264CodecError::ParameterField {
            field: "nal_ref_idc"
        })
    ));
    let bad_escape = NalUnit::decode_exact(Bytes::from_static(&[0x68, 0, 0, 3, 4])).unwrap();
    assert!(matches!(
        sets.try_observe(&bad_escape),
        Err(H264CodecError::ParameterEscape { .. })
    ));
    assert!(!sets.observe(&bad_escape));
    assert_eq!(sets.annex_b(), snapshot);
}

#[test]
fn context_is_id_scoped_complete_and_copy_on_write() {
    let mut sets = AvcParameterSets::default();
    assert!(!sets.observe_bytes(Bytes::from_static(PPS)));
    assert!(sets.observe_bytes(Bytes::from_static(SPS)));
    assert_eq!(sets.pps_chroma(&PPS[1..]), Some(ChromaFormatIdc::Chroma420));
    assert!(sets.observe_bytes(Bytes::from_static(PPS)));
    assert!(!sets.observe_bytes(Bytes::from_static(PPS)));
    assert!(!sets.observe_bytes(Bytes::from_static(SPS)));
    assert!(!sets.observe_bytes(Bytes::copy_from_slice(&SPS[..SPS.len() - 1])));
    assert!(!sets.observe_bytes(Bytes::copy_from_slice(&PPS[..PPS.len() - 1])));
    let before = sets.clone();
    let (s, mut p) = params();
    p.seq_parameter_set_id = 1;
    assert!(!sets.observe_bytes(NalUnit::from(&p).encode_to_bytes().unwrap()));
    assert!(sets.observe_bytes(NalUnit::from(&s).encode_to_bytes().unwrap()));
    assert!(!Arc::ptr_eq(&before.sequences, &sets.sequences));
    assert!(Arc::ptr_eq(&before.pictures, &sets.pictures));
}

#[test]
fn avcc_only_applies_in_band_parameters_to_subsequent_nalus() {
    let (s, p) = params();
    let (raw, _) = coded(7);
    let mut sample = Vec::new();
    for nalu in [
        raw.clone(),
        NalUnit::from(&s).encode_to_bytes().unwrap(),
        NalUnit::from(&p).encode_to_bytes().unwrap(),
        raw,
    ] {
        sample.push(nalu.len() as u8);
        sample.extend_from_slice(&nalu);
    }
    let sets = AvcParameterSets::default();
    let report = AvccNaluStream::inspect_bytes_with(sample.into(), (1, &sets));
    assert!(report.parsed.is_ok());
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert!(
        report
            .tree
            .find_by_path("entry[0].nalu.body.slice_header.frame_num")
            .is_none()
    );
    assert!(
        report
            .tree
            .find_by_path("entry[3].nalu.body.slice_header.slice_qp_delta")
            .is_some()
    );
    assert!(sets.pictures.is_empty());
}

#[test]
fn avcc_committed_picture_keeps_its_pps_for_all_slices() {
    use crate::avcc::AvccSampleParameters;
    use wire_codec::ByteReader;

    let (s, mut p) = params();
    let current = AvcParameterSets::from_avcc(&avcc(&s, &p));
    p.pic_init_qp_minus26 += 1;
    let next = AvcParameterSets::from_avcc(&avcc(&s, &p));
    let (slice, _) = coded(7);
    let replacement = p.try_to_nalu().unwrap().encode_to_bytes().unwrap();
    let mut sample = Vec::new();
    for nal in [&slice, &replacement, &slice] {
        sample.push(nal.len() as u8);
        sample.extend_from_slice(nal);
    }
    let ctx = AvccSampleParameters {
        picture: &current,
        deferred: Some((1, &next)),
    };
    let mut plain = ByteReader::from_slice(&sample);
    let parsed = AvccNaluStream::decode_wire_with(&mut plain, (1, ctx)).unwrap();
    assert_eq!(plain.remaining(), 0);
    let report = AvccNaluStream::inspect_slice_with(&sample, (1, ctx));
    assert_eq!(report.parsed.unwrap(), parsed);
    assert!(report.tree.diagnostics.is_empty());
    let qp = |tree: &wire_codec::SyntaxTree, index| {
        tree.find_by_path(&format!("entry[{index}].nalu.body.slice_header.slice_qp_y"))
            .unwrap()
            .value
            .clone()
    };
    assert_eq!(qp(&report.tree, 0), SyntaxValue::Int(21));
    assert_eq!(qp(&report.tree, 2), SyntaxValue::Int(21));
    let sequential = AvccNaluStream::inspect_slice_with(&sample, (1, &current));
    assert_eq!(sequential.parsed.unwrap(), parsed);
    assert_eq!(qp(&sequential.tree, 2), SyntaxValue::Int(22));
}

#[test]
fn avcc_uses_the_referenced_sps_for_high_444_scaling_lists() {
    let (mut s, mut p) = params();
    s.seq_parameter_set_id = 1;
    let profile = s.profile_idc_related.as_mut().unwrap();
    profile.chroma_format_idc = ChromaFormatIdc::Chroma444;
    profile.separate_colour_plane_flag = Some(false);
    let sps = NalUnit::from(&s).encode_to_bytes().unwrap();
    p.seq_parameter_set_id = 1;
    p.more_data = None;
    let mut w = MsbBitWriter::new();
    p.encode_bits(&mut w).unwrap();
    w.write_bit(true); // transform_8x8_flag
    w.write_bit(true); // pic_scaling_matrix_present_flag
    w.write_bits(12, 0).unwrap();
    w.write_se(2).unwrap();
    w.write_rbsp_trailing_bits();
    let pps = [&[0x68][..], &w.into_ebsp_bytes()].concat();
    let missing = NalUnit::inspect_slice(&pps);
    assert!(
        missing.tree.diagnostics[0]
            .message
            .contains("missing SPS chroma")
    );
    assert!(
        missing
            .tree
            .find_by_path("second_chroma_qp_index_offset")
            .is_none()
    );
    let mut config = vec![1, 100, 0, 31, 0xff, 0xe2];
    for nal in [SPS, sps.as_ref()] {
        config.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        config.extend_from_slice(nal);
    }
    config.push(1);
    config.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    config.extend_from_slice(&pps);
    let report = AvcDecoderConfigurationRecord::inspect_slice(&config);
    assert_eq!(
        report
            .tree
            .find_by_path("second_chroma_qp_index_offset")
            .unwrap()
            .value,
        SyntaxValue::Int(2)
    );
    let record = report.parsed.unwrap();
    let decoded = &record.picture_parameter_sets[0].parameter_set;
    assert_eq!(
        decoded
            .more_data
            .as_ref()
            .unwrap()
            .second_chroma_qp_index_offset,
        2
    );
    let mut state = AvcParameterSets::from_avcc(&record);
    assert_eq!(
        state.pps_chroma(&pps[1..]),
        Some(ChromaFormatIdc::Chroma444)
    );
    assert!(!state.observe_bytes(pps.into()));
}

#[test]
fn bad_or_missing_headers_do_not_change_plain_nal_decoding() {
    for raw in [&[][..], &[0x81], &[0xe5, 0x80]] {
        assert!(NalUnit::decode_exact(raw).is_err());
        assert!(NalUnit::inspect_slice_with(raw, &sets()).parsed.is_err());
    }
    let slice = [0x65, 0x80];
    assert_eq!(
        NalUnit::decode_exact(slice.as_slice())
            .unwrap()
            .body
            .as_ref(),
        &slice[1..]
    );
    let report = NalUnit::inspect_slice_with(&slice, &sets());
    assert_eq!(
        report.tree.find_by_path("slice_type").unwrap().status,
        NodeStatus::Truncated
    );
    let aud = NalUnit::inspect_slice(&[9, 0xf0]);
    assert_eq!(
        aud.tree
            .find_by_path("primary_pic_type")
            .unwrap()
            .span
            .start,
        BitPos::from_byte(1)
    );
    let sei = NalUnit::inspect_slice(&[
        6, 5, 16, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0x80,
    ]);
    assert_eq!(
        sei.tree.find_by_path("payload_type").unwrap().span.start,
        BitPos::from_byte(1)
    );
}

#[test]
fn escaped_prefix_maps_back_to_physical_byte_and_rejects_bad_escape() {
    let mut w = MsbBitWriter::new();
    w.write_ue(1 << 22).unwrap();
    w.write_ue(2).unwrap();
    w.write_ue(0).unwrap();
    let ebsp = w.into_ebsp_bytes();
    let header = NaluHeader::try_from(0x41).unwrap();
    let report = SliceHeader::inspect_ebsp(header, &ebsp, None);
    assert!(matches!(
        report.tree.node_at_bit(BitPos::new(2, 0)),
        BitHit::EmulationPreventionByte { .. }
    ));
    let node = report.tree.find_by_path("slice_type").unwrap();
    assert_eq!(node.value, SyntaxValue::UInt(2));
    assert_eq!(node.span.start.to_wire_bits(), 45 + 8);
    assert_eq!(node.value_info().unwrap().label, "I");
    let bad = SliceHeader::inspect_ebsp(header, &[0, 0, 3, 8, 0xff], None);
    assert!(bad.tree.diagnostics[0].message.contains("EBSP"));
}
