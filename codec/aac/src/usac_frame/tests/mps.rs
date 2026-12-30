//! Independent two-channel FD core, residual mono eSBR and 28 spatial bands.
//! The first MPS bit is bit 95, with no intervening byte alignment.
mod high_rate;
mod phase;
mod tsd;

use super::*;

const MPS: &[u8] = &[0x1b, 0x10, 0x24, 0x59, 0x22, 0, 4];

fn spatial(frame: &UsacFrame) -> &Mps212Data {
    assert_eq!(frame.end, FrameEnd::Aligned);
    let FrameElement::Channel {
        mps: Some(data), ..
    } = &frame.elements[0]
    else {
        panic!("missing MPS data")
    };
    assert_eq!(frame.elements[0].bits().end, data.bits.end);
    data
}

#[test]
fn huffman_data_uses_the_cld_and_icc_alphabets_at_the_exact_sbr_boundary() {
    // Two independently delimited libxaac parameter vectors following the
    // minimal core and SBR. CLD uses single differences, ICC uses pairs.
    let bytes = &[
        0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x81, 0xaf, 0xde,
        0x90, 0x84, 0x00, 0x00, 0xc1, 0xd6, 0x98, 0xe7, 0xba, 0x2a, 0x09, 0x58, 0x90,
    ];
    let (frame, tree) = checked(MPS, bytes);
    let m = spatial(&frame);
    assert_eq!(m.bits, 95..221);
    assert!(m.bs_independency_flag);
    assert!(tree.find_by_path("bs_independency_flag").is_none());
    assert_eq!(m.cld.bs_data_mode, [DataMode::New]);
    let MpsCoding::Huffman(cld) = &m.cld.groups[0].coding else {
        panic!()
    };
    let MpsDifferences::Singles(singles) = &cld.differences else {
        panic!()
    };
    assert_eq!(singles[0].diff_type, Direction::Frequency);
    assert_eq!(singles[0].huff_part0, Some(21));
    assert_eq!(singles[0].singles.len(), 27);
    assert_eq!(singles[0].singles[0].delta(), -6);
    let MpsCoding::Huffman(icc) = &m.icc.groups[0].coding else {
        panic!()
    };
    let MpsDifferences::FrequencyPairs(vectors) = &icc.differences else {
        panic!()
    };
    let v = &vectors[0];
    assert_eq!(v.huff_part0, Some(4));
    assert_eq!(v.paired.pairs.len(), 13);
    assert_eq!(v.paired.pairs[0].deltas(), Some([1, -4]));
    assert_eq!(v.singles[0].delta(), 0);
    // Absolute output of the independent FDK parameter reader.
    assert_eq!(
        m.cld.indices[0].values().unwrap(),
        [
            6, 0, -3, -3, -3, -2, -2, -2, -1, -1, -1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0
        ]
    );
    assert_eq!(
        m.icc.indices[0].values().unwrap(),
        [
            4, 5, 1, 1, 1, 2, 4, 5, 3, 2, 2, 2, 2, 1, 1, 2, 2, 2, 2, 2, 3, 2, 3, 4, 4, 4, 5, 5
        ]
    );
    for (path, end, value) in [
        ("cld.resolved_set[0].band[2].index", 152, -3),
        ("icc.resolved_set[0].band[27].index", 221, 5),
    ] {
        span(&tree, path, end, end);
        assert_eq!(
            tree.find_by_path(path).unwrap().value,
            wire_codec::SyntaxValue::Int(value)
        );
    }
    span(&tree, "cld.set_mode[0].bs_data_mode", 95, 97);
    span(&tree, "cld.groups[0].bs_coding_scheme", 102, 103);
    span(&tree, "icc.set_mode[0].bs_data_mode", 152, 154);
    span(&tree, "icc.groups[0].bs_coding_scheme", 159, 160);
    for n in 12..bytes.len() {
        let (_, tree) = rejected(MPS, &bytes[..n]);
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.status == NodeStatus::Truncated)
        );
    }
}

#[test]
fn direct_indices_use_the_signalled_quantizer_and_stride() {
    let (frame, t) = checked(
        MPS,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x9f, 0xdb,
            0xf0,
        ],
    );
    let m = spatial(&frame);
    assert_eq!(m.bits, 95..116);
    for (p, coarse, value) in [(&m.cld, false, 30), (&m.icc, true, 3)] {
        let g = &p.groups[0];
        assert_eq!(g.bs_quant_coarse, coarse);
        assert_eq!(g.bs_freq_res_stride, Stride::All);
        let MpsCoding::Pcm(pcm) = &g.coding else {
            panic!()
        };
        assert_eq!(pcm.pcm_value, [vec![value]]);
        assert_eq!(
            p.indices[0].values().unwrap(),
            [if coarse { 6 } else { 15 }; 28]
        );
    }
    span(&t, "cld.groups[0].band[0].set[0].pcm_value", 102, 107);
    span(&t, "icc.groups[0].band[0].set[0].pcm_value", 114, 116);
}

#[test]
fn temporal_enables_precede_the_guided_runs() {
    let (frame, t) = checked(
        &[0x1b, 0x10, 0x24, 0x59, 0x22, 0x10, 4],
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x18,
        ],
    );
    let Some(MpsTemporal::Shaping(stp)) = &spatial(&frame).temporal else {
        panic!()
    };
    assert_eq!(stp.bs_temp_shape_enable_channel, [true, false]);
    assert!(stp.runs.iter().all(Vec::is_empty));
    span(&t, "channel_flag[1].bs_temp_shape_enable_channel", 101, 102);
    let (frame, t) = checked(
        &[0x1b, 0x10, 0x24, 0x59, 0x22, 0x20, 4, 0],
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x17, 0xde,
            0xf7, 0x80,
        ],
    );
    let Some(MpsTemporal::Shaping(ges)) = &spatial(&frame).temporal else {
        panic!()
    };
    assert_eq!(ges.bs_temp_shape_enable_channel, [false, true]);
    assert!(ges.runs[0].is_empty());
    assert_eq!(ges.runs[1].len(), 4);
    assert!(ges.runs[1].iter().all(|v| v.bs_env_shape_data == (2, 8)));
    span(&t, "runs[3].bs_env_shape_data", 117, 122);
}

#[test]
fn only_the_offending_spatial_field_is_invalid() {
    for (bytes, path) in [
        (
            [
                0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80,
            ]
            .as_slice(),
            "cld.set_mode[0].bs_data_mode",
        ),
        (
            &[
                0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40,
            ],
            "icc.set_mode[0].bs_data_mode",
        ),
        (
            &[
                0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0xc0,
            ],
            "cld.groups[0].bs_data_pair",
        ),
        (
            &[
                0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x01, 0x9f, 0xe0,
            ],
            "cld.groups[0].band[0].set[0].pcm_value",
        ),
    ] {
        let (_, t) = rejected(MPS, bytes);
        let n = t.find_by_path(path).unwrap();
        assert_eq!(n.status, NodeStatus::Invalid);
        assert_eq!(t.diagnostics[0].node_id, n.id);
    }
}

#[test]
fn a_following_fill_starts_at_the_next_bit_for_both_rate_modes() {
    // Residual mono SBR and a Fill extension, without padding between elements.
    let mut config = [0x1b, 0x10, 0xa4, 0x59, 0x22, 0, 5, 0x80, 0];
    let bytes = &[0x80, 0, 0, 0, 0, 1, 0xa0, 0, 0, 0, 0, 0, 0x10, 0x0d, 0x28];
    let (frame, tree) = checked(&config, bytes);
    assert_eq!(spatial(&frame).bits, 95..99);
    assert_eq!(spatial(&frame).framing.bs_param_slot, [31]);
    assert!(spatial(&frame).smoothing.is_empty());
    assert!(tree.find_by_path("bs_framing_type").is_none());
    assert_eq!(
        extension_at(&frame, 1).data.as_ref().unwrap().payload,
        Payload::Fill(109..117)
    );
    span(&tree, "usac_ext_element_present", 99, 100);
    span(&tree, "fill_byte", 109, 117);
    // High rate uses explicit framing.
    config[5] = 0x02;
    let (frame, tree) = checked(
        &config,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00,
            0x04, 0x03, 0x4a,
        ],
    );
    let data = spatial(&frame);
    assert_eq!(data.bits, 95..117);
    assert_eq!(data.framing.bs_framing_type, Framing::Fixed);
    assert_eq!(data.framing.bs_param_slot, [10, 21, 31]);
    assert_eq!(data.smoothing.len(), 3);
    span(&tree, "bs_framing_type", 95, 96);
    span(&tree, "bs_num_param_sets", 96, 99);
    span(&tree, "smoothing[2].bs_smooth_mode", 115, 117);
    span(&tree, "usac_ext_element_present", 117, 118);
    span(&tree, "fill_byte", 127, 135);
}

#[test]
fn disabled_shaping_consumes_only_the_enable_bit_and_runs_must_fit() {
    const STP: &[u8] = &[0x1b, 0x10, 0x24, 0x59, 0x22, 0x10, 4];
    const GES: &[u8] = &[0x1c, 0x10, 0x24, 0x59, 0x22, 0x20, 4, 0];
    for cfg in [STP, GES] {
        let (frame, t) = checked(
            cfg,
            &[
                0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ],
        );
        assert!(spatial(&frame).temporal.is_none());
        assert_eq!(spatial(&frame).bits, 95..100);
        span(&t, "bs_temp_shape_enable", 99, 100);
        assert!(t.find_by_path("bs_temp_shape_enable_channel").is_none());
    }
    let (frame, t) = checked(
        GES,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x17, 0xde,
            0xf7, 0xbd, 0xef, 0x78,
        ],
    );
    let Some(MpsTemporal::Shaping(data)) = &spatial(&frame).temporal else {
        panic!()
    };
    assert_eq!(data.runs[1].len(), 8);
    span(&t, "runs[7].bs_env_shape_data", 137, 142);
    // After seven eight-slot runs and one two-slot run only six slots remain.
    let (_, t) = rejected(
        GES,
        &[
            0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x17, 0xde,
            0xf7, 0xbd, 0xef, 0x0f, 0x00,
        ],
    );
    let n = t.find_by_path("runs[8].bs_env_shape_data").unwrap();
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, n.id);
}
