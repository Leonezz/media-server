#![cfg(feature = "decode")]

use bytes::Bytes;
use codec_ac3::{
    Ac3Config, Ac3Error, Ac3Frame,
    decode::{Channel::*, Decoder, channel_layout},
};
use wire_codec::{
    BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireCodecError, WireInspect,
};
use yams_diagnostics::Diagnostic;

const SURROUND: &[u8; 384] = include_bytes!("surround.ac3");
// Independent FFmpeg AC-3 encoding of 64 ms of six separate 48 kHz tones
// (997, 521, 311, 49, 457, 773 Hz), 384 kb/s, including the drained final frame.
const TONES: &[u8; 4608] = include_bytes!("tones.ac3");
// One 44.1 kHz 128 kb/s frame of a 701/511 Hz stereo pair. For switch
// coverage each channel alternates long and short transforms. Opposite
// phase flags in the first two blocks exercise the sign of the right
// channel in each coupling band. In block 0, the first 12 coupled bins
// use a +6 dB allocation delta. Dither is disabled for PCM comparison.
const SWITCH: &[u8; 558] = include_bytes!("stereo-switch.ac3");

/// Independent 1+1 frame packed according to clauses 4.3.2–4.3.5. Both
/// channels use D45 with constant exponent 8 and zero SNR codes. The two
/// programmes have independent dynrng words and implicit reuse in blocks 1–5.
fn dual_mono() -> [u8; 128] {
    let mut data = [0; 128];
    data[..44].copy_from_slice(&[
        0x0b, 0x77, 0x8a, 0x40, 0, 0x40, 0x0f, 0x8c, 0x84, 0x1c, 0x83, 0xc1, 0x78, 0, 0x43, 0xe7,
        0xcf, 0x9f, 0x3e, 0x7c, 0x43, 0xe7, 0xcf, 0x9f, 0x3e, 0x7c, 0x65, 0xfc, 0, 0x81, 0x2c, 2,
        0x6a, 2, 0x61, 0xed, 0x70, 0, 0x60, 1, 0xc0, 1, 0x80, 7,
    ]);
    data[123..].copy_from_slice(&[0x15, 0, 0x16, 1, 0x70]);
    data
}

fn check_coverage(tree: &SyntaxTree, size: usize) {
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    assert_eq!(tree.root().unwrap().span.wire_bits() as usize, size * 8);
    let mut ends = vec![None; tree.nodes.len()];
    for child in &tree.nodes {
        if let Some(parent) = child.parent {
            let node = tree.get(parent).unwrap();
            let next = &mut ends[parent.index()];
            assert_eq!(
                next.unwrap_or(node.span.start),
                child.span.start,
                "{child:?}"
            );
            assert!(child.span.end <= node.span.end);
            *next = Some(child.span.end);
        }
    }
    for (node, end) in tree.nodes.iter().zip(ends) {
        if let Some(end) = end {
            assert_eq!(end, node.span.end, "{node:?}");
        }
    }
}

fn field(tree: &SyntaxTree, path: &str, start: usize, bits: u64, expected: u64) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
    assert_eq!(node.span.wire_bits(), bits);
    assert_eq!(node.value, SyntaxValue::UInt(expected));
    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
}

#[test]
fn expansion_replaces_only_the_frame_body_and_explains_every_bit() {
    let input = Bytes::from_static(SURROUND);
    let light = Ac3Frame::inspect_bytes(input.clone());
    let deep = Decoder::new().inspect(input);
    let output = deep.parsed.unwrap();
    assert_eq!(light.parsed.unwrap(), output.frame);
    assert_eq!(Decoder::new().decode(SURROUND).unwrap(), output);
    for tree in [&light.tree, &deep.tree] {
        check_coverage(tree, SURROUND.len());
        let body = tree.find_by_path("body").unwrap();
        assert_eq!(body.desc, Ac3Frame::F.body.descriptor());
        assert_eq!(body.parent, Some(tree.root().unwrap().id));
        assert_eq!(body.span.byte_range(), 6..382);
        assert_eq!(body.span.wire_bits(), 376 * 8);
    }
    let root_fields = |tree: &SyntaxTree| {
        tree.nodes
            .iter()
            .filter(|n| n.depth <= 1)
            .map(|n| (n.desc, n.span, n.value.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(root_fields(&light.tree), root_fields(&deep.tree));
    assert!(
        light
            .tree
            .find_by_path("audio_blocks_and_auxbits")
            .is_some()
    );
    assert!(deep.tree.find_by_path("audio_blocks_and_auxbits").is_none());
    let tree = &deep.tree;
    field(tree, "audblk[0].coupling.cplbegf", 87, 4, 0);
    field(
        tree,
        "audblk[0].exponents.channel[0].group[0].exps",
        337,
        7,
        124,
    );
    field(tree, "audblk[0].bit_allocation.csnroffst", 814, 6, 29);
    field(tree, "audblk[0].mantissas[0].bin[4].group_code", 898, 5, 13);
    let edges = [69, 1183, 1523, 1863, 2203, 2543, 2883];
    for (idx, block) in output.blocks.iter().enumerate() {
        let node = tree.find_by_path(&format!("audblk[{idx}]")).unwrap();
        assert_eq!(
            (block.start_bit, block.end_bit),
            (edges[idx], edges[idx + 1])
        );
        assert_eq!(node.span.start.to_wire_bits() as usize, block.start_bit);
        assert_eq!(node.span.end.to_wire_bits() as usize, block.end_bit);
        let coupled = block.coupling.as_ref().unwrap();
        assert_eq!(coupled.band_ends, [49, 61, 73]);
        assert_eq!(coupled.spectrum.exponents, [24; 36]);
        assert_eq!(coupled.spectrum.snr_offset, 912);
        assert_eq!(
            block.channels.iter().map(|c| c.channel).collect::<Vec<_>>(),
            output.channels
        );
        let front = &block.channels[0].spectrum;
        assert_eq!(front.exponent_strategy, u8::from(idx == 0));
        assert_eq!(&front.exponents[..7], &[15, 17, 19, 21, 23, 24, 24]);
        assert_eq!(&front.bit_allocation[..5], &[8, 6, 6, 3, 1]);
        assert_eq!(front.mantissa_bits, 60);
        let lfe = &block.channels[3];
        assert!(!lfe.coupled && !lfe.dither);
        assert_eq!(lfe.spectrum.end_bin, 7);
    }
    assert!(output.samples.iter().all(|&x| x.abs() < 0.000002));
}

#[test]
fn service_mode_uses_the_same_bsi_in_frame_and_block_inspection() {
    // Existing decoder vectors with bsmod set to seven and CRC-1 recomputed.
    let dual = dual_mono();
    for (input, crc1, expected) in [
        (&dual[..], 0xb5be_u16, None),
        (&SURROUND[..], 0xce3a, Some("Karaoke")),
    ] {
        let mut raw = input.to_vec();
        raw[2..4].copy_from_slice(&crc1.to_be_bytes());
        raw[5] |= 7;
        let light = Ac3Frame::inspect_slice(&raw);
        let deep = Decoder::new().inspect(Bytes::copy_from_slice(&raw));
        let pcm = deep.parsed.unwrap();
        assert_eq!(pcm, Decoder::new().decode(&raw).unwrap());
        assert_eq!(light.parsed.unwrap(), pcm.frame);
        pcm.frame.validate_crc().unwrap();
        for tree in [&light.tree, &deep.tree] {
            field(tree, "header.codes.bsmod", 45, 3, 7);
            let service = tree.find_by_path("header.codes.bsmod").unwrap();
            assert_eq!(service.value_info().map(|info| info.label), expected);
        }
        for n in [6, 7, 10, raw.len() - 3] {
            let cut = &raw[..n];
            let plain = Decoder::new().decode(cut).unwrap_err();
            let deep = Decoder::new().inspect(Bytes::copy_from_slice(cut));
            assert_eq!(
                plain.diagnostic().unwrap().fields(),
                deep.parsed.unwrap_err().diagnostic().unwrap().fields()
            );
            let service = deep.tree.find_by_path("header.codes.bsmod").unwrap();
            let label = if n == 6 { None } else { expected };
            assert_eq!(service.value_info().map(|info| info.label), label, "at {n}");
            assert_eq!(service.meaning.as_deref(), label);
        }
    }
}

#[test]
fn wave_order_preserves_programmes_and_speaker_roles() {
    let expected: &[&[_]] = &[
        &[DualMono1, DualMono2, LowFrequency],
        &[FrontCenter, LowFrequency],
        &[FrontLeft, FrontRight, LowFrequency],
        &[FrontLeft, FrontRight, FrontCenter, LowFrequency],
        &[FrontLeft, FrontRight, LowFrequency, BackCenter],
        &[FrontLeft, FrontRight, FrontCenter, LowFrequency, BackCenter],
        &[FrontLeft, FrontRight, LowFrequency, SideLeft, SideRight],
        &[
            FrontLeft,
            FrontRight,
            FrontCenter,
            LowFrequency,
            SideLeft,
            SideRight,
        ],
    ];
    for (mode, roles) in expected.iter().enumerate() {
        for lfe in [false, true] {
            let config = Ac3Config::try_new(0, 8, 0, mode as u8, lfe, 14).unwrap();
            let expected: Vec<_> = roles
                .iter()
                .copied()
                .filter(|&r| lfe || r != LowFrequency)
                .collect();
            assert_eq!(channel_layout(config), expected);
        }
    }
}

#[test]
fn pcm_does_not_need_analysis_to_preserve_the_next_window() {
    let (frames, _) = TONES.as_chunks::<1536>();
    let mut analysis = Decoder::new();
    let mut listening = Decoder::new();
    for frame in &frames[..2] {
        let expected = analysis.decode(frame).unwrap();
        let pcm = listening.decode_pcm(frame).unwrap();
        assert_eq!(pcm.header, expected.frame);
        assert_eq!(pcm.channels, expected.channels);
        assert_eq!(pcm.samples, expected.samples);
    }
    assert!(listening.decode_pcm(&frames[2][..1535]).is_err());
    assert_eq!(
        listening.decode(&frames[2]).unwrap(),
        analysis.decode(&frames[2]).unwrap()
    );
}

#[test]
fn multichannel_pcm_matches_independent_decode_and_one_frame_restores_history() {
    let mut decoder = Decoder::new();
    let mut samples = Vec::new();
    let (frames, remainder) = TONES.as_chunks::<1536>();
    assert!(remainder.is_empty());
    for (index, frame) in frames.iter().enumerate() {
        let decoded = decoder.decode(frame).unwrap();
        assert_eq!(
            decoded.channels,
            [
                FrontLeft,
                FrontRight,
                FrontCenter,
                LowFrequency,
                SideLeft,
                SideRight
            ]
        );
        assert_eq!(decoded.samples.len(), 6 * 1536);
        assert!(decoded.blocks.iter().all(|b| b.coupling.is_some()));
        if index > 0 {
            let mut seek = Decoder::new();
            seek.decode(&frames[index - 1]).unwrap();
            let report = seek.inspect(Bytes::copy_from_slice(frame));
            check_coverage(&report.tree, frame.len());
            assert_eq!(report.parsed.unwrap(), decoded);
        }
        samples.extend(decoded.samples);
    }
    // FFmpeg -drc_scale 0 -f f32le. Dither is implementation-dependent
    // (6.3.4), so compare separate channel energies and signed samples.
    let rms = [
        0.04620068, 0.06344319, 0.08097706, 0.10252974, 0.12126567, 0.14437563,
    ];
    for (ch, expected) in rms.into_iter().enumerate() {
        let power: f64 = samples[ch..]
            .iter()
            .step_by(6)
            .map(|&s| f64::from(s).powi(2))
            .sum();
        assert!(
            ((power / 4608.).sqrt() - expected).abs() < 0.00001,
            "channel {ch}"
        );
    }
    for (idx, reference) in [
        (
            321,
            [
                0.0646352, -0.0304044, 0.0665514, 0.0734894, -0.1541742, 0.0723362,
            ],
        ),
        (
            1507,
            [
                -0.0078104, -0.0969913, 0.0860982, 0.1774395, 0.1778039, 0.1988879,
            ],
        ),
        (
            1717,
            [
                0.0658123, 0.069001, 0.0296096, 0.0097133, 0.1772959, -0.0440562,
            ],
        ),
        (
            2826,
            [
                0.0543804, 0.0870079, -0.1140168, -0.1260932, -0.2059032, 0.1621146,
            ],
        ),
    ] {
        for (channel, expected) in reference.into_iter().enumerate() {
            assert!((samples[idx * 6 + channel] - expected).abs() < 0.00035);
        }
    }
}

#[test]
fn switched_windows_rematrix_and_group_reuse_match_reference_pcm() {
    let report = Decoder::new().inspect(Bytes::from_static(SWITCH));
    let decoded = report.parsed.unwrap();
    assert_eq!(decoded, Decoder::new().decode(SWITCH).unwrap());
    check_coverage(&report.tree, SWITCH.len());
    field(
        &report.tree,
        "audblk[0].bit_allocation.coupling_delta.segment[0].cpldeltoffst",
        394,
        5,
        0,
    );
    field(
        &report.tree,
        "audblk[0].bit_allocation.coupling_delta.segment[0].cpldeltba",
        403,
        3,
        4,
    );
    assert_eq!(decoded.frame.config().sample_rate(), 44_100);
    for (i, block) in decoded.blocks.iter().enumerate() {
        let phases = if i == 0 {
            [true, false, true, false]
        } else {
            [false, true, false, true]
        };
        assert_eq!(block.coupling.as_ref().unwrap().phase_flags, phases);
        assert_eq!(block.channels[0].block_switch, i % 2 == 0);
        assert_eq!(block.channels[1].block_switch, i % 2 != 0);
        assert!(block.channels.iter().all(|ch| !ch.dither));
    }
    assert_eq!(decoded.blocks[2].rematrix, [true, false, false, true]);
    assert_eq!(
        decoded.blocks[0].coupling.as_ref().unwrap().band_ends,
        [109, 121, 145, 157]
    );
    let shared = &decoded.blocks[0].coupling.as_ref().unwrap().spectrum;
    assert_eq!(shared.start_bin, 97);
    assert_eq!(&shared.bit_allocation[..12], &[7; 12]);
    assert_eq!(shared.mantissa_bits, 400);
    // Reference samples from the independent floating-point decoder.
    for (idx, expected) in [
        (64, [0.00499056, -0.00022022]),
        (249, [0.02804536, -0.00004713]),
        (321, [0.06934277, 0.05164615]),
        (500, [-0.23558094, -0.1002231]),
        (816, [0.00095435, -0.29119822]),
        (1029, [0.33070624, -0.01152514]),
        (1331, [0.26211014, -0.26494134]),
        (1507, [-0.2207985, 0.21825571]),
    ] {
        for (channel, target) in expected.into_iter().enumerate() {
            assert!((decoded.samples[idx * 2 + channel] - target).abs() < 0.0000003);
        }
    }
}

#[test]
fn coupling_segment_bounds_are_relative_to_the_shared_spectrum() {
    let mut data = *SWITCH;
    // The first shared bin is 97 (band 42). An offset of 31 cannot fit
    // inside the 50 allocation bands, even though 31 would be fine at DC.
    data[49] |= 0b0011_1110;
    let report = Decoder::new().inspect(Bytes::copy_from_slice(&data));
    let error = report.parsed.unwrap_err();
    assert!(matches!(
        error,
        Ac3Error::Block {
            block: 0,
            field: "cpldeltoffst",
            value: 31
        }
    ));
    assert_eq!(
        Decoder::new().decode(&data).unwrap_err().diagnostic(),
        error.diagnostic()
    );
    let diag = &report.tree.diagnostics[0];
    assert_eq!(diag.span.start, BitPos::from_total_bits(0, 394));
    assert_eq!(diag.span.wire_bits(), 5);
    assert_eq!(
        report.tree.get(diag.node_id).unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn dual_mono_dynamic_range_skip_delta_and_non_byte_aligned_auxiliary_data() {
    let data = dual_mono();
    let report = Decoder::new().inspect(Bytes::copy_from_slice(&data));
    let flat = report.parsed.unwrap();
    check_coverage(&report.tree, 128);
    field(&report.tree, "audblk[0].dynrng", 78, 8, 32);
    field(&report.tree, "audblk[0].dynrng2", 87, 8, 224);
    field(
        &report.tree,
        "audblk[0].bit_allocation.delta[0].segment[0].deltlen",
        255,
        4,
        3,
    );
    field(&report.tree, "audblk[0].skip[1].skipfld", 280, 8, 0xed);
    field(
        &report.tree,
        "auxdata.user_data.word[0].auxbits",
        987,
        5,
        21,
    );
    assert_eq!(flat.frame.auxiliary_bits(), Some(5));
    assert_eq!(flat.channels, [DualMono1, DualMono2]);
    assert_eq!(flat.frame.bsi().secondary.unwrap().dialnorm, 25);
    for block in &flat.blocks {
        assert_eq!(block.dynamic_range, [Some(32), Some(224)]);
        for ch in &block.channels {
            assert_eq!(ch.spectrum.exponents, [8; 73]);
            assert_eq!(ch.spectrum.bit_allocation, [0; 73]);
            assert_eq!(ch.spectrum.mantissa_bits, 0);
        }
    }
    let drc = Decoder::new()
        .with_dynamic_range(true)
        .decode(&data)
        .unwrap();
    assert!(flat.samples.iter().any(|&s| s.abs() > 0.01));
    for (pair, adjusted) in flat
        .samples
        .as_chunks::<2>()
        .0
        .iter()
        .zip(drc.samples.as_chunks::<2>().0)
    {
        assert_eq!(*adjusted, [pair[0] * 2., pair[1] * 0.5]);
    }
}

#[test]
fn optional_float_headroom_does_not_change_overlap_or_block_evidence() {
    // Same allocation as the dual programme vector, with absolute exponents
    // reduced to 1 and CRC-1 recalculated. This forces excursions past unity.
    let mut loud = dual_mono();
    loud[2..4].copy_from_slice(&[0xef, 0xa1]);
    loud[14] = 0x0b;
    loud[20] = 0x0b;
    let mut normal = Decoder::new();
    let mut raw = Decoder::new().with_unclipped_output(true);
    for _ in 0..2 {
        let bounded = normal.decode(&loud).unwrap();
        let measured = raw.decode(&loud).unwrap();
        assert_eq!(bounded.blocks, measured.blocks);
        assert!(measured.samples.iter().any(|s| s.abs() > 1.));
        for (x, y) in measured.samples.iter().zip(bounded.samples) {
            assert_eq!(x.clamp(-1., 1.), y);
        }
    }
}

#[test]
fn failed_crc_invalid_block_and_trailing_bytes_do_not_advance_history() {
    let (first, rest) = TONES.split_at(1536);
    let next = &rest[..1536];
    let mut decoder = Decoder::new();
    decoder.decode(first).unwrap();
    let expected = decoder.clone().decode(next).unwrap();

    let mut bad_crc = next.to_vec();
    bad_crc[1535] ^= 1;
    let mut invalid_block = *SURROUND;
    invalid_block[10] &= 0x7f; // missing cplstre in block zero
    let trailing = [next, &[0]].concat();
    for (idx, malformed) in [&bad_crc[..], &invalid_block, &trailing, &next[..700]]
        .into_iter()
        .enumerate()
    {
        let plain = decoder.decode(malformed).unwrap_err();
        let traced = decoder.inspect(Bytes::copy_from_slice(malformed));
        assert_eq!(plain.diagnostic(), traced.parsed.unwrap_err().diagnostic());
        assert!(!traced.tree.diagnostics.is_empty());
        match idx {
            0 => assert!(matches!(plain, Ac3Error::Crc { part: 2, .. })),
            1 => assert!(matches!(
                plain,
                Ac3Error::Block {
                    block: 0,
                    field: "cplstre",
                    ..
                }
            )),
            2 => assert!(matches!(
                plain,
                Ac3Error::Wire(WireCodecError::TrailingBytes(1))
            )),
            _ => assert!(matches!(
                plain,
                Ac3Error::Wire(WireCodecError::UnexpectedEof { .. })
            )),
        }
        assert_eq!(decoder.clone().decode(next).unwrap(), expected);
    }
    decoder.reset();
    let fresh = Decoder::new().decode(next).unwrap();
    assert_ne!(expected.samples, fresh.samples);
    assert_eq!(decoder.decode(next).unwrap(), fresh);
    decoder.decode(SWITCH).unwrap();
    assert_eq!(decoder.decode(next).unwrap(), fresh);
}

#[test]
fn every_cut_reports_truncation_and_illegal_fields_keep_their_wire_positions() {
    let mut decoder = Decoder::new();
    for n in 0..SURROUND.len() {
        let cut = &SURROUND[..n];
        let plain = decoder.decode(cut).unwrap_err();
        let traced = decoder.inspect(Bytes::copy_from_slice(cut));
        let error = traced.parsed.unwrap_err();
        assert!(
            matches!(plain, Ac3Error::Wire(WireCodecError::UnexpectedEof { .. })),
            "cut {n}: {plain:?}"
        );
        assert!(
            matches!(error, Ac3Error::Wire(WireCodecError::UnexpectedEof { .. })),
            "cut {n}: {error:?}"
        );
        assert_eq!(
            plain.diagnostic().unwrap().fields(),
            error.diagnostic().unwrap().fields(),
            "cut {n}"
        );
        let diag = &traced.tree.diagnostics[0];
        assert_eq!(
            traced.tree.get(diag.node_id).unwrap().status,
            NodeStatus::Truncated,
            "cut {n}"
        );
        assert_eq!(diag.span.end, BitPos::from_byte(n), "cut {n}");
    }
    for (name, start, width) in [
        ("cplstre", 80, 1),
        ("cplexpstr", 232, 2),
        ("chexpstr", 234, 2),
        ("cplexps", 249, 7),
        ("baie", 801, 1),
        ("snroffste", 813, 1),
        ("cplleake", 869, 1),
        ("group_code", 898, 5),
    ] {
        let mut broken = *SURROUND;
        for pos in start..start + width {
            let mask = 1 << (7 - (pos & 7));
            if matches!(name, "cplexps" | "group_code") {
                broken[pos / 8] |= mask;
            } else {
                broken[pos / 8] &= !mask;
            }
        }
        let plain = decoder.decode(&broken).unwrap_err();
        let report = decoder.inspect(Bytes::copy_from_slice(&broken));
        assert_eq!(plain.diagnostic(), report.parsed.unwrap_err().diagnostic());
        assert!(
            matches!(plain,Ac3Error::Block{block:0,field,..} if field==name),
            "{name}: {plain:?}"
        );
        let diag = &report.tree.diagnostics[0];
        let node = report.tree.get(diag.node_id).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.name(), name);
        assert_eq!(diag.span.start, BitPos::from_total_bits(0, start));
        assert_eq!(diag.span.wire_bits(), width as u64);
        assert_eq!(
            report.tree.find_by_path("lfeon").unwrap().status,
            NodeStatus::Ok
        );
    }
}

#[test]
fn delta_allocation_changes_the_number_of_mantissa_bits_until_explicitly_cleared() {
    // Coarse SNR 5 and a -12 dB delta on bins 1..4 yield exactly one
    // 3-level triplet. Block 1 reuses this delta, block 2 clears it.
    let mut data = dual_mono();
    data[2..4].copy_from_slice(&[0x6d, 0xc9]);
    data[28] = 0x50;
    data[36..46].copy_from_slice(&[0x2b, 0x80, 0x0a, 0x18, 3, 0x47, 0, 6, 0, 0x1c]);
    let report = Decoder::new().inspect(Bytes::copy_from_slice(&data));
    let decoded = report.parsed.unwrap();
    check_coverage(&report.tree, data.len());
    field(
        &report.tree,
        "audblk[0].mantissas[0].bin[1].group_code",
        288,
        5,
        5,
    );
    field(
        &report.tree,
        "audblk[1].mantissas[0].bin[1].group_code",
        308,
        5,
        20,
    );
    for (idx, block) in decoded.blocks.iter().enumerate() {
        let first = &block.channels[0].spectrum;
        let mut expected = [0; 73];
        if idx < 2 {
            expected[1..4].fill(1);
        }
        assert_eq!(first.bit_allocation, expected);
        assert_eq!(first.mantissa_bits, if idx < 2 { 5 } else { 0 });
        assert_eq!(block.channels[1].spectrum.bit_allocation, [0; 73]);
    }
}

#[test]
fn auxiliary_data_may_not_overlap_coded_audio() {
    // 630 user bits fit behind BSI but only 629 remain after block 5.
    let mut data = dual_mono();
    data[124..126].copy_from_slice(&((630u16 << 2) | 2).to_be_bytes());
    // The frame-only view does not have the block boundaries.
    let light = Ac3Frame::inspect_slice(&data).parsed.unwrap();
    assert_eq!(light.auxiliary_bits(), Some(630));
    let report = Decoder::new().inspect(Bytes::copy_from_slice(&data));
    let error = report.parsed.unwrap_err();
    assert!(matches!(
        error,
        Ac3Error::InvalidAuxLength {
            bits: 630,
            available: 629
        }
    ));
    let node = report.tree.find_by_path("auxdata.auxdatal").unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.start, BitPos::from_byte(124));
    assert_eq!(node.span.wire_bits(), 14);
    assert_eq!(
        report.tree.find_by_path("audblk[5]").unwrap().status,
        NodeStatus::Ok
    );
}

#[test]
fn decoded_block_semantics_cite_verified_etsi_clauses_and_tables() {
    use wire_codec::CitationPolicy;

    let surround = Decoder::new().inspect(Bytes::from_static(SURROUND));
    assert_eq!(
        surround.parsed.unwrap(),
        Decoder::new().decode(SURROUND).unwrap()
    );
    for node in &surround.tree.nodes {
        let summary = node.desc.semantics.summary.unwrap_or_else(|| {
            panic!("missing summary for {}", node.desc.key);
        });
        assert!(
            !summary.is_empty() && !summary.contains('§'),
            "{}",
            node.desc.key
        );
        let refs: Vec<_> = node.semantics().refs().collect();
        if node.desc.semantics.citation_policy == CitationPolicy::Local {
            assert!(
                refs.is_empty(),
                "local item must not cite: {}",
                node.desc.key
            );
        } else {
            assert!(!refs.is_empty(), "missing refs for {}", node.desc.key);
            assert!(
                refs.iter()
                    .all(|r| r.spec == &media_standards::ETSI_TS_102_366_V141),
                "{}",
                node.desc.key
            );
        }
    }
    let group = surround
        .tree
        .find_by_path("audblk[0].mantissas[0].bin[4].group_code")
        .unwrap();
    assert_eq!(
        group.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Contextual)
    );
    assert!(group.value_info().is_none());
    let lfe = surround
        .tree
        .find_by_path("audblk[0].exponents.lfeexpstr")
        .unwrap();
    assert_eq!(lfe.value_info().unwrap().label, "D15");
    let lfe_values = lfe.desc.semantics.values.unwrap();
    assert_eq!(lfe_values.lookup(0).unwrap().label, "Reuse");
    assert!(lfe_values.lookup(2).is_none());
    let coupling = surround
        .tree
        .find_by_path("audblk[0].exponents.cplexpstr")
        .unwrap();
    let coupling_values = coupling.desc.semantics.values.unwrap();
    assert_eq!(coupling_values.lookup(2).unwrap().label, "D25");
    assert_eq!(coupling_values.lookup(3).unwrap().label, "D45");
    for (path, clause) in [
        ("audblk[0].exponents.lfeexpstr", "Table 6.5"),
        ("audblk[0].coupling.cplbegf", "6.4.2"),
        (
            "audblk[0].coupling.coordinates[0].band[0].cplcoexp",
            "6.4.3",
        ),
        ("audblk[0].exponents.cplexpstr", "Table 6.4"),
        ("audblk[0].bit_allocation.sdcycod", "Table 6.6"),
        ("audblk[0].bit_allocation.floorcod", "Table 6.10"),
        ("audblk[0].mantissas[0].bin[4].group_code", "Table 6.17"),
    ] {
        let node = surround
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert!(
            node.semantics().refs().any(|r| r.clause == Some(clause)),
            "{path} missing {clause}"
        );
    }

    let switch = Decoder::new().inspect(Bytes::from_static(SWITCH));
    assert_eq!(
        switch.parsed.unwrap(),
        Decoder::new().decode(SWITCH).unwrap()
    );
    assert!(
        switch
            .tree
            .find_by_path("audblk[0].bit_allocation.coupling_delta.segment[0].cpldeltoffst")
            .unwrap()
            .semantics()
            .refs()
            .any(|r| r.clause == Some("4.4.3.51"))
    );

    let dm = dual_mono();
    let dm_report = Decoder::new().inspect(Bytes::copy_from_slice(&dm));
    assert_eq!(
        dm_report.parsed.unwrap(),
        Decoder::new().decode(&dm).unwrap()
    );
    assert!(
        dm_report
            .tree
            .find_by_path("audblk[0].dynrng")
            .unwrap()
            .semantics()
            .refs()
            .any(|r| r.clause == Some("6.7.2.2"))
    );
}
