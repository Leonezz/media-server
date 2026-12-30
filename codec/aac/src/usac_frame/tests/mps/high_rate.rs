//! Independently packed MPS fragments after a minimal FD and eSBR prefix.
//! The two-set Huffman values are cross-checked with FDK's entropy reader.
use super::*;

const HIGH: &[u8] = &[0x1b, 0x10, 0x24, 0x59, 0x22, 3, 4];
const LONG: &[u8] = &[0x1c, 0x10, 0x24, 0x59, 0x22, 3, 4];
const FIRST: &[u8] = &[0x80, 0, 0, 0, 0, 1, 0xa0, 0, 0, 0, 0, 0, 0, 0];

fn huffman(data: &MpsParameterData) -> &MpsHuffman {
    let MpsCoding::Huffman(h) = &data.groups[0].coding else {
        panic!()
    };
    h
}

#[test]
fn mixed_time_pair_in_an_independent_frame_predicts_forwards() {
    let (frame, t) = checked(
        HIGH,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3f, 0x4e,
            0x01, 0x4e, 0x74, 0xef, 0x00, 0x00,
        ],
    );
    let m = spatial(&frame);
    assert_eq!(m.bits, 95..153);
    assert_eq!(m.framing.bs_param_slot, [15, 31]);
    let h = huffman(&m.cld);
    let MpsDifferences::TimePairs(v) = &h.differences else {
        panic!()
    };
    assert_eq!(v.diff_type, [Direction::Time, Direction::Frequency]);
    assert_eq!(h.bs_diff_time_direction, Some(TimeReference::Forwards));
    assert_eq!(v.huff_part0, Some([14, 20]));
    assert_eq!(v.paired.pairs.len(), 5);
    assert_eq!(v.paired.pairs[4].deltas(), Some([1, -2]));
    // Both first bands are absolute, followed by forward time differences.
    assert_eq!(
        m.cld.indices[0].values().unwrap(),
        [
            -1, -1, -1, -1, 5, 5, 5, 5, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 4, 4, 4, 4, 4
        ]
    );
    assert_eq!(
        m.cld.indices[1].values().unwrap(),
        [
            5, 5, 5, 5, 5, 5, 5, 5, 6, 6, 6, 6, 6, 5, 5, 5, 5, 5, 7, 7, 7, 7, 7, 5, 5, 5, 5, 5
        ]
    );
    span(&t, "direction[0].diff_type", 108, 109);
    assert!(t.find_by_path("direction[1]").is_none());
    span(&t, "bs_pairing", 110, 111);
    span(&t, "initial_set[1].huff_part0", 116, 120);
    assert!(t.find_by_path("bs_diff_time_direction").is_none());
}

#[test]
fn frequency_pairing_keeps_separate_lav_and_remainders() {
    let (frame, t) = checked(
        HIGH,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3f, 0x46,
            0x00, 0x49, 0x17, 0x80, 0x00,
        ],
    );
    let h = huffman(&spatial(&frame).cld);
    let MpsDifferences::FrequencyPairs(v) = &h.differences else {
        panic!()
    };
    assert_eq!(v.len(), 2);
    assert_eq!(v[0].diff_type, Direction::Frequency);
    assert_eq!(v[1].diff_type, Direction::Time);
    assert_eq!(v[0].huff_part0, Some(14));
    assert_eq!(v[1].huff_part0, None);
    assert_eq!(v[0].singles.len(), 1);
    assert!(v[1].singles.is_empty());
    assert_eq!(v[1].paired.pairs.len(), 3);
    span(&t, "direction[1].diff_type", 109, 110);
    span(&t, "bs_pairing", 111, 112);
    span(&t, "vectors[0].lav_idx", 112, 113);
}

#[test]
fn consecutive_cld_escapes_keep_both_components_in_pair_order() {
    let (prior, _) = checked(HIGH, FIRST);
    // Five LAV-7 escapes. The ten following nibbles contain the two
    // components of each pair in turn, biased by seven.
    let (frame, t) = after(
        HIGH,
        &prior,
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x7d, 0x0f,
            0x3c, 0x5f, 0xfb, 0xfe, 0xff, 0xdf, 0xf7, 0xfe, 0xff, 0xbf, 0xf7, 0xfd, 0xff, 0xbf,
            0xe2, 0xc6, 0xc5, 0x79, 0x11, 0x40, 0x00,
        ],
    );
    let m = spatial(&frame);
    let MpsDifferences::TimePairs(v) = &huffman(&m.cld).differences else {
        panic!()
    };
    assert_eq!(v.lav_idx, 2);
    assert_eq!(v.huff_part0, Some([18, 17]));
    assert_eq!(v.paired.pairs.len(), 5);
    assert!(
        v.paired
            .pairs
            .iter()
            .all(|p| p.huff_2d == PairSymbol::Escape)
    );
    assert_eq!(
        v.paired.escape_pcm,
        [[1, 4], [-6, 4], [-6, -2], [7, -3], [-3, -2]]
    );
    assert_eq!(
        m.cld.indices[0].values().unwrap(),
        [
            3, 3, 3, 3, 4, 4, 4, 4, -2, -2, -2, -2, -2, -8, -8, -8, -8, -8, -1, -1, -1, -1, -1, -4,
            -4, -4, -4, -4
        ]
    );
    assert_eq!(
        m.cld.indices[1].values().unwrap(),
        [
            2, 2, 2, 2, 6, 6, 6, 6, 10, 10, 10, 10, 10, 8, 8, 8, 8, 8, 5, 5, 5, 5, 5, 3, 3, 3, 3, 3
        ]
    );
    span(&t, "time_pairs.escape_group[0].escape_pcm", 226, 230);
    span(&t, "time_pairs.escape_group[9].escape_pcm", 262, 266);
    assert_eq!(m.bits, 92..275);
}

#[test]
fn time_reference_precedes_both_low_bit_sets() {
    let (prior, _) = checked(HIGH, FIRST);
    let (frame, t) = after(
        HIGH,
        &prior,
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x7f,
            0x4b, 0x25, 0x40,
        ],
    );
    let h = huffman(&spatial(&frame).phase.as_ref().unwrap().ipd);
    let MpsDifferences::TimePairs(v) = &h.differences else {
        panic!()
    };
    assert_eq!(v.huff_part0, Some([0, 7]));
    assert_eq!(v.diff_type, [Direction::Time, Direction::Frequency]);
    assert_eq!(h.bs_diff_time_direction, Some(TimeReference::Forwards));
    assert_eq!(h.bs_lsb, [vec![false, true], vec![false, true]]);
    span(&t, "bs_diff_time_direction", 125, 126);
    span(&t, "lsb_set[0].lsb_band[1].bs_lsb", 127, 128);
    span(&t, "lsb_set[1].lsb_band[0].bs_lsb", 128, 129);
    span(&t, "smoothing[0].bs_smooth_mode", 130, 132);
}

#[test]
fn pairing_skips_default_sets_but_can_refer_to_a_default_predecessor() {
    let (frame, t) = checked(
        LONG,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0xe0, 0x02,
            0x32, 0x32, 0x4d, 0x8f, 0xe0, 0x00, 0x00, 0x00, 0x19, 0x80, 0x1e, 0xbd, 0x83, 0x13,
            0x1b, 0x26, 0x60, 0x00, 0x00,
        ],
    );
    let m = spatial(&frame);
    assert_eq!(m.framing.bs_framing_type, Framing::Variable);
    assert_eq!(m.framing.bs_param_slot, [0, 1, 6, 17, 36, 38, 49, 63]);
    assert_eq!(m.smoothing.len(), 8);
    use DataMode::{Default, New};
    let data = &m.phase.as_ref().unwrap().ipd;
    assert_eq!(
        data.bs_data_mode,
        [
            Default, New, Default, Default, Default, Default, Default, New
        ]
    );
    assert_eq!(data.groups.len(), 1);
    let h = huffman(data);
    let MpsDifferences::TimePairs(v) = &h.differences else {
        panic!()
    };
    assert_eq!(v.diff_type, [Direction::Time; 2]);
    assert_eq!(v.huff_part0, None);
    assert_eq!(h.bs_diff_time_direction, Some(TimeReference::Backwards));
    assert_eq!(v.paired.pairs[0].deltas(), Some([2, 0]));
    for i in [0, 2, 3, 4, 5, 6] {
        assert_eq!(data.indices[i].values().unwrap(), [0; 10]);
    }
    assert_eq!(data.indices[1].values().unwrap()[0], 4);
    assert_eq!(data.indices[7].values().unwrap()[0], 4);
    assert!(h.bs_lsb.is_empty());
    span(&t, "parameter_set[7].bs_param_slot", 141, 147);
    assert!(t.find_by_path("initial_set[0]").is_none());
    assert_eq!(m.bits, 95..262);
}

#[test]
fn time_pairing_of_two_frequency_vectors_uses_frequency_codes() {
    let (frame, t) = checked(
        HIGH,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3f, 0x43,
            0x00, 0xa7, 0x78, 0xeb, 0x00, 0x00,
        ],
    );
    let h = huffman(&spatial(&frame).cld);
    let MpsDifferences::TimePairs(v) = &h.differences else {
        panic!()
    };
    assert_eq!(v.diff_type, [Direction::Frequency; 2]);
    assert_eq!(h.bs_diff_time_direction, None);
    assert_eq!(v.huff_part0, Some([14, 20]));
    assert_eq!(
        v.paired
            .pairs
            .iter()
            .map(|p| p.deltas().unwrap())
            .collect::<Vec<_>>(),
        [[0, 0], [0, 1], [-1, -1], [2, 2], [-2, -3]]
    );
    span(&t, "initial_set[0].huff_part0", 113, 117);
    assert!(t.find_by_path("bs_diff_time_direction").is_none());
}

#[test]
fn one_dimensional_pair_reads_time_direction_after_both_vectors() {
    // The first time-differential ICC vector cannot be applied to zero
    // (-1 at band four). A stride-five PCM predecessor supplies 0,1,2,3,3,5.
    let bytes = &[
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x07, 0xd2, 0x2e,
        0x77, 0xcf, 0xa2, 0xe7, 0x7c, 0x00,
    ];
    let (zero, _) = checked(HIGH, FIRST);
    let config = UsacConfig::decode_exact(HIGH).unwrap();
    let (_, bad) = rejected_with(FrameContext::new(&config).with_previous(&zero), bytes);
    let group = bad.find_by_path("icc.groups[0]").unwrap();
    assert_eq!(bad.diagnostics.len(), 1);
    assert_eq!(bad.diagnostics[0].node_id, group.id);
    assert_eq!(bad.diagnostics[0].span, group.span);
    assert_eq!(group.span.wire_bits(), 56);
    assert_eq!(group.status, NodeStatus::Invalid);
    assert!(bad.find_by_path("smoothing").is_none());
    let (prior, _) = checked(
        HIGH,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x50,
            0x53, 0x74, 0x00,
        ],
    );
    let (frame, t) = after(HIGH, &prior, bytes);
    let rows = &spatial(&frame).icc.indices;
    assert_eq!(
        rows[0].values().unwrap(),
        [
            0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 4, 0, 0, 0, 0, 0, 7, 7, 7, 7, 7, 0, 0, 0, 0, 0
        ]
    );
    assert_eq!(
        rows[1].values().unwrap(),
        [
            3, 3, 3, 3, 3, 3, 3, 3, 2, 2, 2, 2, 2, 4, 4, 4, 4, 4, 1, 1, 1, 1, 1, 5, 5, 5, 5, 5
        ]
    );
    let h = huffman(&spatial(&frame).icc);
    let MpsDifferences::Singles(v) = &h.differences else {
        panic!()
    };
    assert_eq!(v.len(), 2);
    assert_eq!(v[0].diff_type, Direction::Time);
    assert_eq!(v[0].huff_part0, None);
    assert_eq!(v[1].diff_type, Direction::Frequency);
    assert_eq!(v[1].huff_part0, Some(3));
    let deltas = |v: &MpsVector| v.singles.iter().map(|s| s.delta()).collect::<Vec<_>>();
    assert_eq!(deltas(&v[0]), [0, -1, 2, -3, 4, -5]);
    assert_eq!(deltas(&v[1]), [0, -1, 2, -3, 4]);
    assert_eq!(h.bs_diff_time_direction, Some(TimeReference::Backwards));
    assert!(t.find_by_path("bs_pairing").is_none());
    span(&t, "bs_diff_time_direction", 160, 161);
}

#[test]
fn coarse_pcm_pairs_alternate_sets_at_every_frequency_step() {
    let (frame, t) = checked(
        HIGH,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x22, 0x70,
            0x7f, 0x67, 0x2c, 0xd6, 0x00,
        ],
    );
    let g = &spatial(&frame).icc.groups[0];
    assert_eq!(g.bs_freq_res_stride, Stride::Five);
    assert!(g.bs_quant_coarse);
    let MpsCoding::Pcm(p) = &g.coding else {
        panic!()
    };
    assert_eq!(
        p.pcm_value,
        [vec![2, 3, 2, 0, 1, 2], vec![1, 0, 3, 3, 1, 0]]
    );
    span(&t, "band[0].set[1].pcm_value", 124, 126);
    span(&t, "band[1].set[0].pcm_value", 126, 128);
    span(&t, "band[5].set[1].pcm_value", 144, 146);
}

#[test]
fn paired_direct_indices_are_interleaved_by_band() {
    let (frame, t) = checked(
        LONG,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x34, 0x7c,
            0x1f, 0xf4, 0x00,
        ],
    );
    let m = spatial(&frame);
    assert_eq!(m.framing.bs_param_slot, [40, 62]);
    let MpsCoding::Pcm(p) = &m.icc.groups[0].coding else {
        panic!()
    };
    assert_eq!(p.pcm_value, [vec![1], vec![0]]);
    span(&t, "band[0].set[1].pcm_value", 126, 128);
}

#[test]
fn smoothing_has_its_own_stride_after_all_ott_data() {
    let bytes = &[
        0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x60, 0x00, 0x03,
        0x7b, 0x52,
    ];
    let (frame, t) = checked(&[0x1b, 0x10, 0x24, 0x59, 0x22, 2, 4], bytes);
    let smg = &spatial(&frame).smoothing;
    use SmoothMode::*;
    assert_eq!(
        smg.iter().map(|s| s.bs_smooth_mode).collect::<Vec<_>>(),
        [Off, Previous, All, Selected]
    );
    assert_eq!(smg[2].bs_smooth_time, Some(3));
    assert_eq!(smg[3].bs_smooth_time, Some(1));
    assert_eq!(smg[3].bs_freq_res_stride_smg, Some(Stride::Five));
    assert_eq!(smg[3].bs_smg_data, [true, false, true, false, false, true]);
    span(&t, "smoothing[3].smooth_group[5].bs_smg_data", 134, 135);
    let (_, t) = rejected(&[0x1b, 0x10, 0x24, 0x59, 0x22, 2, 4], &bytes[..16]);
    let n = t
        .find_by_path("smoothing[3].bs_freq_res_stride_smg")
        .unwrap();
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}

#[test]
fn interpolation_requires_a_non_residual_frame_and_a_later_set() {
    let mono = &[0x1b, 0x10, 0x20, 0x59, 0x12, 2, 0];
    let (frame, t) = checked(
        mono,
        &[
            0x80, 0x00, 0x04, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x44, 0x00, 0x00,
        ],
    );
    assert_eq!(spatial(&frame).cld.bs_data_mode[1], DataMode::Interpolate);
    span(&t, "cld.set_mode[1].bs_data_mode", 77, 79);
    let (_, t) = rejected(
        mono,
        &[
            0x80, 0x00, 0x04, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x24, 0x00,
        ],
    );
    let n = t.find_by_path("cld.set_mode[1].bs_data_mode").unwrap();
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, n.id);
    let (_, t) = rejected(
        &[0x1b, 0x10, 0x24, 0x59, 0x22, 2, 4],
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x44, 0x00,
            0x00,
        ],
    );
    let n = t.find_by_path("cld.set_mode[1].bs_data_mode").unwrap();
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}

#[test]
fn grouped_cld_predicts_at_the_coded_stride_then_recovers_after_a_missing_reference() {
    let cfg = &[0x1b, 0x10, 0x24, 0x59, 0x2a, 0x03, 0x04];
    let (mut prior, _) = checked(
        cfg,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x1f, 0xda,
            0x1c, 0x40,
        ],
    );
    // Seven bands at stride five display as 3+4 and predict as 4+3.
    assert_eq!(
        spatial(&prior).cld.indices[0].values().unwrap(),
        [-15, -15, -15, 15, 15, 15, 15]
    );
    let time = &[
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0xfb, 0x05, 0x24,
        0x9b, 0xba, 0x40,
    ];
    let (next, _) = after(cfg, &prior, time);
    assert_eq!(
        spatial(&next).cld.indices[0].values().unwrap(),
        [-14, -14, -14, -14, 13, 13, 13]
    );

    // Simulate a public, edited predecessor. Neither history form may
    // retain a malformed predictor or let its values reach the adder.
    let FrameElement::Channel {
        mps: Some(data), ..
    } = &mut prior.elements[0]
    else {
        panic!()
    };
    data.cld.indices[0] = BandIndices::Values {
        stride: Stride::One,
        bands: Box::new([i8::MAX; 7]),
    };
    let (lost, tree) = after(cfg, &prior, time);
    assert_eq!(spatial(&lost).cld.indices, [BandIndices::MissingReference]);
    assert_eq!(
        tree.find_by_path("cld.resolved_set[0].missing_reference")
            .unwrap()
            .value,
        wire_codec::SyntaxValue::Bool(true)
    );
    assert!(tree.find_by_path("cld.resolved_set[0].band[0]").is_none());
    let (recovered, _) = after(
        cfg,
        &lost,
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x5f, 0xce,
            0x73, 0x04, 0x00,
        ],
    );
    let sets = &spatial(&recovered).cld.indices;
    assert_eq!(sets[0], BandIndices::MissingReference);
    assert_eq!(sets[1].values().unwrap(), [-9; 7]);
}

#[test]
fn interpolation_uses_signed_slot_distances_before_holding_the_last_set() {
    let (frame, _) = checked(
        &[0x1b, 0x10, 0x20, 0x59, 0x18, 0x03, 0x00],
        &[
            0x80, 0x00, 0x04, 0x10, 0x00, 0x00, 0x00, 0x00, 0x01, 0x81, 0x3b, 0xb7, 0xfe, 0xb7,
            0xfc, 0x00, 0x04, 0x00, 0x00, 0x00,
        ],
    );
    let m = spatial(&frame);
    assert_eq!(m.framing.bs_param_slot, [1, 7, 14, 27, 31]);
    for (set, expected) in m.cld.indices.iter().zip([15, 9, 0, -15, -15]) {
        assert_eq!(set.values().unwrap(), [expected; 10]);
    }
}

#[test]
fn phase_interpolation_wraps_both_ways_and_uses_the_previous_set_at_time_zero() {
    let cfg = &[0x1b, 0x10, 0x20, 0x59, 0x18, 0x03, 0x00];
    let (frame, _) = checked(
        cfg,
        &[
            0x80, 0x00, 0x04, 0x10, 0x00, 0x00, 0x00, 0x00, 0x01, 0x61, 0x32, 0xea, 0x00, 0x01,
            0x75, 0xc7, 0x88, 0xb8, 0x66, 0x47, 0xc0, 0x00,
        ],
    );
    let m = spatial(&frame);
    assert_eq!(m.framing.bs_param_slot, [1, 6, 11, 21]);
    let rows = &m.phase.as_ref().unwrap().ipd.indices;
    // The first two bands cross zero. The next two are exactly half a
    // turn apart. Each intermediate set starts at the original endpoint.
    assert_eq!(rows[0].values().unwrap(), [14, 2, 1, 9, 15]);
    assert_eq!(rows[1].values().unwrap(), [15, 1, 3, 7, 15]);
    assert_eq!(rows[2].values().unwrap(), [0, 0, 5, 5, 15]);
    assert_eq!(rows[3].values().unwrap(), [2, 14, 9, 1, 0]);
    let (next, _) = after(
        cfg,
        &frame,
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x32, 0x58, 0x00, 0x0a, 0x80,
            0x00,
        ],
    );
    let m = spatial(&next);
    assert_eq!(m.framing.bs_param_slot, [6, 9, 12]);
    let rows = &m.phase.as_ref().unwrap().ipd.indices;
    assert_eq!(rows[0].values().unwrap(), [1, 15, 12, 1, 0]);
    assert_eq!(rows[1].values().unwrap(), [1, 15, 14, 1, 0]);
    assert_eq!(rows[2].values().unwrap(), [0; 5]);
}

#[test]
fn forward_phase_differences_are_unsigned_before_low_bits() {
    let (frame, _) = checked(
        HIGH,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x2a, 0xf8,
            0x05, 0xf6, 0xbe, 0xa0,
        ],
    );
    let data = &spatial(&frame).phase.as_ref().unwrap().ipd;
    let h = huffman(data);
    assert_eq!(h.bs_diff_time_direction, Some(TimeReference::Forwards));
    // ISO/IEC 23003-3:2020 §7.11.2.1. (7 + 3) modulo 8, followed
    // by a one in the low bit of the first encoded group.
    assert_eq!(data.indices[0].values().unwrap(), [5; 10]);
    assert_eq!(data.indices[1].values().unwrap(), [14; 10]);
}

#[test]
fn invalid_slot_or_unmatched_pair_stops_before_the_next_field() {
    for (bytes, path, status) in [
        (
            &[
                0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x21, 0x08,
                0x00, 0x00,
            ]
            .as_slice(),
            "parameter_set[1].bs_param_slot",
            NodeStatus::Invalid,
        ),
        (
            &[
                0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x20,
            ]
            .as_slice(),
            "parameter_set[1].bs_param_slot",
            NodeStatus::Truncated,
        ),
        (
            &[
                0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x58, 0xc0,
                0x00,
            ]
            .as_slice(),
            "cld.groups[0].bs_data_pair",
            NodeStatus::Invalid,
        ),
    ] {
        let (_, t) = rejected(HIGH, bytes);
        let n = t.find_by_path(path).unwrap();
        assert_eq!(n.status, status);
        assert_eq!(t.diagnostics[0].node_id, n.id);
    }
}
