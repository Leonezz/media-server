//! IPD uses a modulo-eight Huffman alphabet without the CLD/ICC sign bits.
use super::*;

const PHASE: &[u8] = &[0x1b, 0x10, 0x24, 0x59, 0x22, 1, 4];
const FIRST: &[u8] = &[0x80, 0, 0, 0, 0, 1, 0xa0, 0, 0, 0, 0, 0, 0];

fn ipd(frame: &UsacFrame) -> &MpsGroup {
    &spatial(frame).phase.as_ref().unwrap().ipd.groups[0]
}

#[test]
fn fine_phase_reads_low_bits_after_unsigned_differences_and_coarse_omits_them() {
    let fine = &[
        0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x16, 0x05, 0x6e,
        0x75, 0xdf, 0xbe, 0x95, 0xb0,
    ];
    let (frame, t) = checked(PHASE, fine);
    let m = spatial(&frame);
    assert_eq!(m.bits, 95..156);
    assert!(!m.phase.as_ref().unwrap().bs_opd_smoothing_mode);
    let MpsCoding::Huffman(h) = &ipd(&frame).coding else {
        panic!()
    };
    let MpsDifferences::Singles(sets) = &h.differences else {
        panic!()
    };
    let v = &sets[0];
    assert_eq!(v.huff_part0, Some(7));
    assert_eq!(
        v.singles.iter().map(MpsSingle::delta).collect::<Vec<_>>(),
        [7, 1, 5, 3, 4, 2, 6, 0, 7]
    );
    assert!(v.singles.iter().all(|s| s.sign.is_none()));
    assert_eq!(
        h.bs_lsb,
        [vec![
            false, true, false, true, false, true, true, false, true, true
        ]]
    );
    assert_eq!(
        m.phase.as_ref().unwrap().ipd.indices[0].values().unwrap(),
        [14, 13, 14, 9, 14, 7, 11, 6, 7, 5]
    );
    span(&t, "bs_phase_mode", 99, 100);
    span(&t, "bs_opd_smoothing_mode", 100, 101);
    span(&t, "vectors[0].huff_part0", 109, 111);
    span(&t, "lsb_set[0].lsb_band[9].bs_lsb", 155, 156);
    let (_, t) = rejected(PHASE, &fine[..19]);
    let n = t.find_by_path("lsb_set[0].lsb_band[6].bs_lsb").unwrap();
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(t.diagnostics[0].node_id, n.id);

    let (frame, t) = checked(
        PHASE,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x16, 0x85,
            0x6e, 0x75, 0xdf, 0xbe, 0x80,
        ],
    );
    let MpsCoding::Huffman(coarse) = &ipd(&frame).coding else {
        panic!()
    };
    assert_eq!(h.differences, coarse.differences);
    assert!(coarse.bs_lsb.is_empty());
    assert!(t.find_by_path("bs_lsb").is_none());
    assert_eq!(spatial(&frame).bits, 95..146);
}

#[test]
fn temporal_differences_use_the_phase_lav_order_and_preserve_packed_escape_values() {
    let (prior, t) = checked(PHASE, FIRST);
    assert!(spatial(&prior).phase.is_none());
    assert!(t.find_by_path("bs_opd_smoothing_mode").is_none());
    // The dependent AU reuses the SBR header. Its five IPD escape
    // codewords are followed by ten radix-15 digits and ten low bits.
    let (frame, t) = after(
        PHASE,
        &prior,
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x58, 0x37,
            0xef, 0xff, 0x7f, 0xfb, 0xff, 0xdf, 0xfe, 0xff, 0x49, 0xd7, 0x2d, 0x52, 0xfb, 0xa3,
        ],
    );
    assert!(!spatial(&frame).bs_independency_flag);
    let MpsCoding::Huffman(h) = &ipd(&frame).coding else {
        panic!()
    };
    let MpsDifferences::FrequencyPairs(sets) = &h.differences else {
        panic!()
    };
    let v = &sets[0];
    assert_eq!(v.diff_type, Direction::Time);
    assert_eq!(v.lav_idx, Some(0));
    assert_eq!(v.huff_part0, None);
    assert_eq!(
        v.paired.escape_pcm,
        [[6, -5], [0, -2], [5, 4], [-2, -3], [4, 7]]
    );
    assert!(
        v.paired
            .pairs
            .iter()
            .all(|p| p.huff_2d == PairSymbol::Escape)
    );
    span(&t, "bs_independency_flag", 92, 93);
    span(&t, "direction[0].diff_type", 106, 107);
    span(&t, "lav_idx", 108, 109);
    // The preceding phase-off frame explicitly reset all phase predictors.
    assert_eq!(
        spatial(&frame).phase.as_ref().unwrap().ipd.indices[0]
            .values()
            .unwrap(),
        [13, 7, 1, 12, 11, 8, 12, 10, 9, 15]
    );
    span(&t, "escape_group[0].escape_pcm", 174, 178);
    span(&t, "lsb_set[0].lsb_band[9].bs_lsb", 223, 224);
    let config = UsacConfig::decode_exact(PHASE).unwrap();
    let (_, t) = rejected_with(
        FrameContext::new(&config).with_previous(&prior),
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x58, 0x37,
            0xef, 0xff, 0x7f, 0xfb, 0xff, 0xdf, 0xfe, 0xff, 0xc9, 0xd7, 0x2d, 0x52, 0xfb, 0xa3,
        ],
    );
    let n = t.find_by_path("escape_group[0].escape_pcm").unwrap();
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}

#[test]
fn direct_phase_uses_the_residual_band_floor_before_applying_stride() {
    // Two explicit phase bands and six residual bands, stride two.
    let bytes = &[
        0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1e, 0x31, 0x23,
    ];
    let (frame, t) = checked(&[0x1b, 0x10, 0x24, 0x59, 0x22, 0x01, 0x88, 0xc0], bytes);
    let m = spatial(&frame);
    assert!(m.phase.as_ref().unwrap().bs_opd_smoothing_mode);
    let MpsCoding::Pcm(pcm) = &ipd(&frame).coding else {
        panic!()
    };
    assert_eq!(pcm.pcm_value, [vec![1, 2, 3]]);
    assert!(t.find_by_path("bs_lsb").is_none());
    span(&t, "band[2].set[0].pcm_value", 116, 120);
    let (_, t) = rejected(&[0x1b, 0x10, 0x24, 0x59, 0x22, 0x01, 0x80, 0x00], bytes);
    let n = t.find_by_path("ipd.set_mode[0].bs_data_mode").unwrap();
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}

#[test]
fn spatial_independence_overrides_a_dependent_au_before_the_first_mode() {
    let (prior, _) = checked(PHASE, FIRST);
    let (held, t) = after(
        PHASE,
        &prior,
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x80,
        ],
    );
    assert_eq!(spatial(&held).cld.bs_data_mode, [DataMode::Keep]);
    assert_eq!(spatial(&held).icc.bs_data_mode, [DataMode::Keep]);
    span(&t, "bs_independency_flag", 92, 93);
    let (reset, t) = after(
        PHASE,
        &prior,
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00,
        ],
    );
    assert!(spatial(&reset).bs_independency_flag);
    assert!(t.find_by_path("diff_type").is_none());
    let config = UsacConfig::decode_exact(PHASE).unwrap();
    let (_, t) = rejected_with(
        FrameContext::new(&config).with_previous(&prior),
        &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x80,
        ],
    );
    let n = t.find_by_path("cld.set_mode[0].bs_data_mode").unwrap();
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}

#[test]
fn phase_pair_symmetry_only_exchanges_unequal_values() {
    let (frame, t) = checked(
        PHASE,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1e, 0x08,
            0x2b, 0x1a, 0x8d, 0xb0,
        ],
    );
    let MpsCoding::Huffman(h) = &ipd(&frame).coding else {
        panic!()
    };
    let MpsDifferences::FrequencyPairs(sets) = &h.differences else {
        panic!()
    };
    let v = &sets[0];
    assert_eq!(v.paired.pairs[0].swap, None);
    assert_eq!(v.paired.pairs[1].huff_2d, PairSymbol::Values(7, 1));
    assert_eq!(v.paired.pairs[1].swap, Some(true));
    assert_eq!(v.paired.pairs[1].deltas(), Some([1, 7]));
    assert!(v.paired.pairs.iter().all(|p| p.negate.is_none()));
    assert!(t.find_by_path("negate").is_none());
    span(&t, "pairs[1].swap", 116, 117);
    assert_eq!(spatial(&frame).bits, 95..140);
}

#[test]
fn zero_bands_allow_default_and_coarse_pcm_reads_three_bits_per_value() {
    let (frame, t) = checked(
        &[0x1b, 0x10, 0x24, 0x59, 0x22, 1, 0x80, 0],
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10,
        ],
    );
    let data = &spatial(&frame).phase.as_ref().unwrap().ipd;
    assert_eq!(data.bs_data_mode, [DataMode::Default]);
    assert!(data.groups.is_empty());
    span(&t, "ipd.set_mode[0].bs_data_mode", 101, 103);
    let (frame, t) = checked(
        PHASE,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1e, 0xb3,
            0x08, 0x00,
        ],
    );
    let MpsCoding::Pcm(p) = &ipd(&frame).coding else {
        panic!()
    };
    assert_eq!(p.pcm_value, [vec![1, 4, 1, 0, 0]]);
    span(&t, "band[4].set[0].pcm_value", 120, 123);
    assert!(t.find_by_path("bs_lsb").is_none());
}
#[test]
fn phase_lav_one_uses_the_second_index() {
    let (frame, t) = checked(
        PHASE,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1e, 0x0c,
            0x5d, 0xcd, 0xdf, 0x80,
        ],
    );
    let MpsCoding::Huffman(h) = &ipd(&frame).coding else {
        panic!()
    };
    let MpsDifferences::FrequencyPairs(v) = &h.differences else {
        panic!()
    };
    assert_eq!(v[0].lav_idx, Some(1));
    span(&t, "lav_idx", 109, 111);
}
