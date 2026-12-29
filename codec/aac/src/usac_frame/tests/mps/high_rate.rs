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
    let (prior, _) = checked(HIGH, FIRST);
    let (frame, t) = after(
        HIGH,
        &prior,
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x07, 0xd2,
            0x2e, 0x77, 0xcf, 0xa2, 0xe7, 0x7c, 0x00,
        ],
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
