use super::*;
use crate::adts::AdtsHeader;

// Independently packed 48 kHz mono blocks. Codebook 1 transmits +1 at
// selected lines and zero elsewhere. FOUR and NO_GAINS excite spectral
// lines 0, 256, 512 and 768. EIGHT uses one group with all eight windows.
const FOUR: &[u8] = &[
    0x01, 0x68, 0x16, 0x04, 0x21, 0x91, 0x08, 0x20, 0x42, 0x07, 0x10, 0x81, 0xd9, 0x81, 0x82, 0x5f,
    0x2e, 0xa2, 0xa8, 0x80, 0x41, 0x00, 0x10, 0x01, 0xc0,
];
const NO_GAINS: &[u8] = &[
    0x01, 0x68, 0x36, 0x04, 0x21, 0x91, 0x08, 0x20, 0x42, 0x07, 0x10, 0x80, 0x80, 0x41, 0x00, 0x10,
    0x01, 0xc0,
];
const TO_SHORT: &[u8] = &[
    0x01, 0x60, 0x58, 0x80, 0x22, 0x10, 0xc0, 0x84, 0x10, 0x21, 0x06, 0x08, 0x40, 0xe8, 0xc1, 0xf5,
    0x10, 0xd8, 0x31, 0x16, 0x21, 0x00, 0x40, 0x40, 0x00, 0x00, 0x40, 0x03, 0x80,
];
const EIGHT: &[u8] = &[
    0x01, 0x48, 0xbb, 0xfc, 0x48, 0x51, 0x20, 0x84, 0x82, 0x12, 0x07, 0x24, 0x13, 0x4a, 0x45, 0x72,
    0xc1, 0x74, 0xc4, 0x67, 0x00, 0x02, 0x20, 0x04, 0xb0, 0x5e, 0x04, 0xc0, 0x01, 0x5e, 0x02, 0x01,
    0x04, 0x00, 0x40, 0x40, 0x02, 0x00, 0x02, 0x00, 0x00, 0x20, 0x00, 0x02, 0x03, 0x80,
];
const TO_LONG: &[u8] = &[
    0x01, 0x60, 0xf8, 0x80, 0x22, 0x10, 0xc8, 0x84, 0x1c, 0x21, 0x02, 0x88, 0x40, 0xc9, 0x89, 0x35,
    0x10, 0x13, 0xc5, 0xb0, 0x9f, 0xe0, 0x40, 0x00, 0x80, 0x20, 0x00, 0x00, 0x38,
];
const ZERO_BANDS: &[u8] = &[
    0x01, 0x68, 0x12, 0x03, 0x42, 0x10, 0x40, 0x84, 0x20, 0x41, 0x00, 0x1c,
];
const SILENCE: &[u8] = &[0x01, 0x68, 0x20, 0x07];
const AUXILIARY: &[u8] = &[
    0x00, 0xc8, 0x00, 0x02, 0x08, 0x04, 0x5a, 0x05, 0x81, 0x08, 0x64, 0x42, 0x08, 0x10, 0x81, 0xc4,
    0x20, 0x76, 0x60, 0x60, 0x97, 0xcb, 0xa8, 0xaa, 0x20, 0x10, 0x40, 0x04, 0x00, 0x70,
];

fn mono() -> Decoder {
    Decoder::try_new(&AudioSpecificConfig::parse(&[0x19, 0x88]).unwrap()).unwrap()
}

#[test]
fn transitions_gain_ramps_and_the_full_synthesis_tail_match_direct_convolution() {
    // Independently evaluated with a double-precision cosine matrix,
    // forward level interpolation, subband overlap-add, zero insertion
    // and four full 96-tap FIRs (§4.6.12). The implementation overlaps
    // after filtering instead. The last nonzero tail crosses two blocks.
    let mut decoder = mono();
    let mut playback = mono();
    let mut last_tail = vec![0.; 1024];
    for (raw, expected) in [
        (
            FOUR,
            [
                9.713734e-10,
                -0.00193326,
                0.00321214,
                0.06892667,
                -0.1867755,
                0.2988443,
                -0.2639886,
            ],
        ),
        (
            NO_GAINS,
            [
                -0.191541,
                -0.2310805,
                -0.09096041,
                0.05512558,
                -0.434913,
                0.3641124,
                -0.4286418,
            ],
        ),
        (
            TO_SHORT,
            [
                -0.1946977,
                -0.09222338,
                -0.09340156,
                0.01783913,
                -0.5451838,
                -0.6716526,
                -0.6274641,
            ],
        ),
        (
            EIGHT,
            [
                -0.2750549,
                -0.4138566,
                -0.09698211,
                0.06146082,
                -0.1092826,
                0.01005635,
                0.07305381,
            ],
        ),
        (
            TO_LONG,
            [
                -0.04587212,
                0.005126899,
                -0.01706955,
                -0.008009579,
                -0.08207134,
                0.3658844,
                0.02060917,
            ],
        ),
        (
            ZERO_BANDS,
            [
                -0.218976, -0.2038978, 0.1744515, 0.06808205, -0.1041738, 0.03965746, -0.1255019,
            ],
        ),
        (
            SILENCE,
            [
                0.1789325,
                -0.1023864,
                -0.04564077,
                0.004523757,
                0.007881223,
                -0.08734431,
                0.008883409,
            ],
        ),
        (
            SILENCE,
            [0.01116343, 0.0006872137, 0.000001564667, 0., 0., 0., 0.],
        ),
    ] {
        let data = Bytes::from_static(raw);
        let frame = decoder.decode_inspected(data.clone()).unwrap();
        assert_eq!(frame.profile, OutputProfile::Ssr);
        assert_eq!(playback.decode_pcm(data).unwrap(), frame.pcm);
        check_tree(&frame.tree.unwrap(), raw.len());
        let ch = &frame.channels[0];
        assert_eq!(ch.imdct.len(), 2048);
        assert_eq!(ch.windowed.len(), 2140);
        assert_eq!(ch.overlap, last_tail[..1024]);
        for (i, &v) in frame.pcm.iter().enumerate() {
            assert_eq!(v, ch.overlap[i] + ch.windowed[i]);
        }
        let mut next = ch.windowed[1024..].to_vec();
        for (v, &prior) in next.iter_mut().zip(&last_tail[1024..]) {
            *v += prior;
        }
        last_tail = next;
        for (index, value) in [0, 47, 77, 505, 591, 810, 1023].into_iter().zip(expected) {
            assert!((frame.pcm[index] - value).abs() < 2e-7, "sample {index}");
        }
    }
    assert!(last_tail.iter().all(|&v| v == 0.));
    // Band zero has no gain compensation.
    assert_eq!(
        mono().decode_pcm(Bytes::from_static(LONG)).unwrap(),
        mono().decode_pcm(Bytes::from_static(SINGLE)).unwrap()
    );
}

#[test]
fn a_common_window_never_shares_gain_history() {
    let paired = Bytes::from_static(&[
        0x21, 0x0b, 0x05, 0x80, 0x84, 0x32, 0x21, 0x04, 0x08, 0x40, 0xe2, 0x10, 0x2a, 0x20, 0x37,
        0xa0, 0x10, 0x40, 0x04, 0x00, 0x58, 0x08, 0x43, 0x22, 0x10, 0x40, 0x84, 0x0e, 0x21, 0x01,
        0x00, 0x82, 0x00, 0x20, 0x03, 0x80,
    ]);
    let left = Bytes::from_static(&[
        0x01, 0x60, 0x16, 0x04, 0x21, 0x91, 0x08, 0x20, 0x42, 0x07, 0x10, 0x81, 0x51, 0x01, 0xbd,
        0x00, 0x82, 0x00, 0x20, 0x03, 0x80,
    ]);
    let right = Bytes::from_static(&[
        0x01, 0x60, 0x16, 0x04, 0x21, 0x91, 0x08, 0x20, 0x42, 0x07, 0x10, 0x80, 0x80, 0x41, 0x00,
        0x10, 0x01, 0xc0,
    ]);
    let mut stereo = Decoder::try_new(&AudioSpecificConfig::parse(&[0x19, 0x90]).unwrap()).unwrap();
    let mut separate = [mono(), mono()];
    for _ in 0..3 {
        let frame = stereo.decode(paired.clone()).unwrap();
        let l = separate[0].decode_pcm(left.clone()).unwrap();
        let r = separate[1].decode_pcm(right.clone()).unwrap();
        assert_ne!(l, r);
        for (i, pair) in frame.pcm.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!(*pair, [l[i], r[i]]);
        }
    }
}

#[test]
fn a_lost_long_ramp_needs_two_blocks_but_a_short_one_only_needs_one() {
    let mut reference = mono();
    let mut expected = Vec::new();
    let sequence = [
        FOUR, NO_GAINS, TO_SHORT, EIGHT, EIGHT, TO_LONG, ZERO_BANDS, FOUR,
    ];
    for bytes in sequence {
        expected.push(reference.decode_pcm(Bytes::from_static(bytes)).unwrap());
    }
    let mut seek = mono();
    for start in 1..=5 {
        seek.reset_after_loss();
        let first = Bytes::from_static(sequence[start]);
        assert!(matches!(
            seek.decode(first.clone()),
            Err(DecodeError::MissingOverlap)
        ));
        seek.preroll(first, 40).unwrap();
        let mut target = start + 1;
        if start <= 2 {
            let second = Bytes::from_static(sequence[target]);
            assert!(matches!(
                seek.decode_pcm(second.clone()),
                Err(DecodeError::MissingOverlap)
            ));
            seek.preroll(second, 1).unwrap();
            target += 1;
        }
        assert_eq!(
            seek.decode_pcm(Bytes::from_static(sequence[target]))
                .unwrap(),
            expected[target]
        );
    }
    seek.reset();
    assert_eq!(
        seek.decode_pcm(Bytes::from_static(FOUR)).unwrap(),
        expected[0]
    );
}

#[test]
fn a_dormant_independent_channel_keeps_its_own_gain_and_filter_state() {
    let mut active = mono();
    let mut reference = mono();
    let coupled = Bytes::from_static(AUXILIARY);
    let silent = Bytes::from_static(SILENCE);
    for _ in 0..3 {
        let expected = reference.decode_pcm(Bytes::from_static(FOUR)).unwrap();
        let actual = active.decode(coupled.clone()).unwrap();
        assert_eq!(actual.coupling[0].source.imdct.len(), 2048);
        assert_eq!(actual.pcm, expected);
        assert_eq!(active.decode_pcm(silent.clone()).unwrap(), vec![0.; 1024]);
    }
    // Two main-channel prerolls cannot repair an absent CCE after loss.
    active.reset_after_loss();
    active.preroll(silent.clone(), 2).unwrap();
    active.preroll(silent, 1).unwrap();
    assert!(matches!(
        active.decode_pcm(coupled),
        Err(DecodeError::MissingOverlap)
    ));
}

fn adts(blocks: &[&[u8]], mpeg2: bool) -> Bytes {
    let mut bytes = super::super::adts::unprotected(blocks, 3, 1).to_vec();
    bytes[1] |= u8::from(mpeg2) << 3;
    bytes[2] = 0x8c; // SSR, 48 kHz
    bytes.into()
}

#[test]
fn adts_uses_the_signalled_version_for_every_block_and_commits_only_complete_frames() {
    let pns = &[0x01, 0x68, 0x00, 0xb4, 0x2d, 0x01, 0xc0][..];
    for (bad, field, bit) in [(AUXILIARY, "id_syn_ele", 29), (pns, "sect_cb", 26)] {
        for prior in [false, true] {
            let mut parts = Vec::new();
            if prior {
                parts.push(FOUR);
            }
            parts.push(bad);
            let mut decoder = mono();
            let bytes = adts(&parts, true);
            let report = decoder.inspect_adts(bytes.clone());
            let pos = 56 + usize::from(prior) * FOUR.len() * 8 + bit;
            let hit = report
                .tree
                .node_at_bit(BitPos::new((pos / 8) as u32, (pos % 8) as u8));
            let node = &report.tree.diagnostics[0];
            assert_eq!(hit, BitHit::Node(node.node_id));
            for error in [
                report.parsed.unwrap_err(),
                decoder.decode_adts_pcm(bytes).unwrap_err(),
            ] {
                assert!(
                    matches!(error, DecodeError::Invalid { field: name, bit: offset, .. } if name == field && offset == bit)
                );
            }
            assert_eq!(decoder.frame_index, 0);
            let data = adts(&parts, false);
            let ok = decoder.inspect_adts(data.clone());
            ok.parsed.unwrap();
            check_tree(&ok.tree, data.len());
            assert_eq!(
                decoder.decode_adts_pcm(data).unwrap().len(),
                parts.len() * 1024
            );
        }
    }
    let mut decoder = mono();
    let frame = adts(&[FOUR, NO_GAINS, TO_SHORT, EIGHT], true);
    let mut reference = mono();
    let expected: Vec<_> = [FOUR, NO_GAINS, TO_SHORT, EIGHT]
        .into_iter()
        .flat_map(|b| reference.decode_pcm(Bytes::from_static(b)).unwrap())
        .collect();
    assert_eq!(decoder.decode_adts_pcm(frame).unwrap(), expected);
}

#[test]
fn mpeg2_rejects_a_reserved_program_profile_before_later_fields() {
    // Object type 3 followed by an incomplete PCE, or a dependent CCE.
    // MPEG-4 would continue into different errors in those two cases.
    let pce = &[0xa1, 0x98, 0x80, 0x00, 0x40, 0x00, 0x00];
    for raw in [&pce[..2], &pce[..]] {
        let bytes = adts(&[raw], true);
        let mut header = AdtsHeader::parse(&bytes).unwrap();
        header.channel_configuration = 0;
        assert!(matches!(
            header.audio_specific_config_with_pce(raw),
            Err(crate::errors::AACCodecError::InvalidSyntax(
                "reserved MPEG-2 AAC profile"
            ))
        ));
        let report = mono().inspect_adts(bytes.clone());
        let node = report.tree.find_by_path("object_type").unwrap();
        assert_eq!(node.span.start.to_wire_bits(), 56 + 7);
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        assert_eq!(
            mono().decode_adts_pcm(bytes).unwrap_err().to_string(),
            report.parsed.unwrap_err().to_string()
        );
    }
}

#[test]
fn mpeg2_program_constraints_match_configuration_extraction_and_deep_inspection() {
    for (pce, field, start) in [
        (
            &[0xa1, 0x18, 0x80, 0x00, 0x40, 0x20, 0x00][..],
            "num_valid_cc_elements",
            30,
        ),
        (
            &[0xa1, 0x18, 0x80, 0x00, 0x20, 0x00, 0x00][..],
            "mono_mixdown_present",
            34,
        ),
        (
            &[0xa1, 0x18, 0x80, 0x00, 0x10, 0x00, 0x00][..],
            "stereo_mixdown_present",
            35,
        ),
    ] {
        let raw = [pce, SINGLE].concat();
        let bytes = adts(&[&raw], true);
        let mut header = AdtsHeader::parse(&bytes).unwrap();
        header.channel_configuration = 0;
        assert!(header.audio_specific_config_with_pce(&raw).is_err());
        let report = mono().inspect_adts(bytes.clone());
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.span.start.to_wire_bits(), 56 + start);
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        assert_eq!(
            mono().decode_adts_pcm(bytes).unwrap_err().to_string(),
            report.parsed.unwrap_err().to_string()
        );
        header.id = false;
        assert!(
            header
                .audio_specific_config_with_pce(&raw)
                .unwrap()
                .is_some()
        );
        mono().decode_adts_pcm(adts(&[&raw], false)).unwrap();
    }
}
