//! Independent programme, dependent speaker and packet rollback cases.
use super::*;

// First frame of FFmpeg eac3 at 96 kb/s, 48 kHz stereo. The source is
// a pair of 610 Hz and 786 Hz sine waves at amplitudes 0.11 and 0.14.
// Repacked as dependent 0 with chanmap 0x0200, omitting the independent
// converter fields and recomputing CRC2. The independent ENHANCED + pair
// concatenation decodes as FC+BL+BR in FFmpeg.
const BACK_PAIR: &[u8] = &[
    0x0b, 0x77, 0x40, 0xbf, 0x34, 0x87, 0xd0, 0x20, 0x00, 0x00, 0x10, 0x62, 0x10, 0x5b, 0x80, 0x00,
    0x12, 0x12, 0x12, 0x03, 0x33, 0x33, 0x3d, 0x6b, 0xd7, 0x7d, 0x02, 0x7a, 0xd8, 0x20, 0xdf, 0xce,
    0x20, 0x0f, 0xcb, 0x7c, 0x2d, 0x9b, 0x0a, 0xca, 0x4a, 0x1f, 0xb2, 0x5a, 0x26, 0x66, 0x6b, 0xd2,
    0x41, 0x1a, 0x3f, 0x38, 0xc7, 0x9b, 0xdb, 0x16, 0x5e, 0xe8, 0xdb, 0xd6, 0x4d, 0xb8, 0xb3, 0xea,
    0x47, 0x84, 0x76, 0x83, 0x14, 0x9e, 0xc9, 0xbe, 0x54, 0x9c, 0x26, 0x68, 0x5e, 0xa9, 0x77, 0xb8,
    0x95, 0x3f, 0x60, 0xc9, 0xa9, 0x31, 0x50, 0xd4, 0xb7, 0x27, 0x44, 0xdd, 0xc1, 0x40, 0xeb, 0x24,
    0xa3, 0x4c, 0xf4, 0xd1, 0x2a, 0xb7, 0x6d, 0x62, 0x4a, 0x38, 0x5b, 0x1e, 0x93, 0x9d, 0xe1, 0x88,
    0x3a, 0xe1, 0x7c, 0x60, 0x77, 0x6a, 0x4c, 0xb1, 0xdf, 0x16, 0xf8, 0xf5, 0x83, 0x2e, 0xc9, 0x8b,
    0xc0, 0x86, 0xe0, 0xfc, 0x7d, 0xe9, 0xbe, 0xcb, 0xde, 0x82, 0xb8, 0x2c, 0x78, 0xbe, 0x08, 0x56,
    0x0c, 0x38, 0x6d, 0x0d, 0x07, 0xf5, 0xa5, 0xa3, 0x5b, 0x8e, 0xc9, 0x8a, 0x25, 0x68, 0x92, 0x6c,
    0x25, 0x5c, 0x87, 0x0f, 0x80, 0x1a, 0xc5, 0xf3, 0xdf, 0x04, 0xaf, 0xa1, 0x53, 0x7c, 0xf8, 0xf6,
    0x40, 0x44, 0xe2, 0xf9, 0xed, 0x4d, 0x37, 0xcf, 0x9f, 0xbe, 0x1e, 0xe5, 0x35, 0xdf, 0xbd, 0xdf,
    0x35, 0x5b, 0x50, 0x9a, 0xb9, 0x5f, 0x10, 0xe6, 0x8e, 0xc7, 0x80, 0x62, 0x42, 0xa3, 0x0e, 0xbc,
    0x4c, 0x39, 0x11, 0xc9, 0xad, 0xa4, 0x50, 0x9e, 0x2a, 0x08, 0x9e, 0x9c, 0x9b, 0x6a, 0x15, 0x77,
    0xcf, 0x9f, 0x53, 0x7c, 0xf9, 0xf3, 0xe7, 0xcf, 0x9e, 0xe4, 0xc8, 0x5f, 0x2a, 0x17, 0xf5, 0x2b,
    0xae, 0x9a, 0xc5, 0x20, 0x91, 0x19, 0x8e, 0xc6, 0xb0, 0x06, 0x37, 0xfc, 0xa8, 0xcd, 0xff, 0x9a,
    0xf5, 0xff, 0xf3, 0x02, 0x7f, 0xfa, 0xe0, 0x11, 0x79, 0x6d, 0x62, 0x1f, 0x9f, 0x90, 0x60, 0x87,
    0x30, 0xa8, 0x6a, 0x82, 0x9a, 0xc6, 0x4b, 0x5d, 0x4a, 0x67, 0xfb, 0xa6, 0x18, 0xb1, 0xa7, 0xe8,
    0x8b, 0x56, 0x83, 0x96, 0x6c, 0xe0, 0x42, 0xa5, 0x92, 0xe9, 0xbb, 0xdb, 0x95, 0x84, 0x3b, 0x3d,
    0x3d, 0x88, 0xaa, 0xac, 0xb0, 0x21, 0xb3, 0x01, 0xf7, 0x5d, 0x24, 0xa5, 0xdc, 0xf8, 0x55, 0x95,
    0xe6, 0xfe, 0x66, 0x2c, 0x74, 0xfd, 0xb5, 0xe2, 0x0e, 0x16, 0xfc, 0x9e, 0x5c, 0x83, 0x92, 0x2b,
    0xe7, 0x44, 0x3d, 0x91, 0x10, 0x17, 0x16, 0x61, 0x09, 0x01, 0x01, 0xee, 0x34, 0x6d, 0xd0, 0xe0,
    0xd1, 0x47, 0x85, 0x49, 0xaf, 0x36, 0x1d, 0x26, 0x98, 0xec, 0x83, 0x03, 0xa8, 0x95, 0x05, 0xbd,
    0xc2, 0x5f, 0x56, 0x0c, 0x4d, 0x0e, 0x0c, 0x84, 0x48, 0x50, 0x00, 0x00, 0x00, 0x00, 0x35, 0x12,
];

fn complete(id: u8) -> Eac3Decoder {
    Eac3Decoder::new(Eac3Selection::Complete(id.try_into().unwrap()))
}

fn secondary() -> Vec<u8> {
    let mut frame = ENHANCED.to_vec();
    frame[2] = 0x08;
    frame[254..].copy_from_slice(&[0x70, 0x80]);
    frame
}

#[test]
fn external_pair_matches_native_order_sampling_clock_and_independent_reference() {
    let unit = Bytes::from([ENHANCED, BACK_PAIR].concat());
    let config = Eac3Config::decode_exact(&[0x14, 0, 0x20, 2, 2, 2][..]).unwrap();
    let mut decoder = complete(0);
    let mut plain = decoder.clone();
    let mut traced = decoder.clone();
    let mut samples = Vec::new();
    for _ in 0..2 {
        let output = decoder.decode(&unit, Some(&config)).unwrap();
        let pcm = plain.decode_pcm(&unit, Some(&config)).unwrap();
        let report = traced.inspect_with_options(unit.clone(), Some(&config), Default::default());
        assert_eq!(report.parsed.unwrap(), output);
        coverage(&report.tree, unit.len());
        assert_eq!(
            output.channels,
            [Channel::FrontCenter, Channel::BackLeft, Channel::BackRight]
        );
        assert_eq!(output.packet.samples_per_channel(), 1536);
        assert_eq!(output.samples.len(), 1536 * 3);
        assert_eq!(pcm.samples, output.samples);
        assert_eq!(pcm.channels, output.channels);
        assert_eq!(output.frames.len(), 2);
        for (idx, frame) in output.frames.iter().enumerate() {
            assert_eq!(
                (frame.frame, frame.first_block, frame.blocks.len()),
                (idx, 0, 6)
            );
            for (i, block) in frame.blocks.iter().enumerate() {
                let node = report
                    .tree
                    .find_by_path(&format!(
                        "substreams.frame[{idx}].syncframe.body.bits.audblk[{i}]"
                    ))
                    .unwrap();
                assert_eq!(
                    node.span.start,
                    wire_codec::BitPos::from_total_bits(0, block.start_bit)
                );
                assert_eq!(
                    node.span.wire_bits() as usize,
                    block.end_bit - block.start_bit
                );
                assert!(matches!(
                    report.tree.node_at_bit(node.span.start),
                    wire_codec::BitHit::Node(_)
                ));
            }
        }
        samples.extend(output.samples);
    }
    // f32le captured by decoding two consecutive packets with FFmpeg.
    // Check the overlap on both sides of the boundary as well as the tail.
    for (i, expected) in [
        (398, [-0.1247239, -0.1036242, 0.1246376]),
        (540, [0.0163680, -0.0696998, -0.1135798]),
        (1535, [-0.1061114, 0.1099341, -0.0484908]),
        (1536, [-0.1082234, 0.1093694, -0.0347349]),
        (1552, [-0.1252752, 0.0211644, 0.1372716]),
        (3071, [-0.1061172, 0.1099311, -0.0484469]),
    ] {
        for (ch, value) in expected.into_iter().enumerate() {
            assert!(
                (samples[i * 3 + ch] - value).abs() < 0.0004,
                "sample {i} ch {ch}"
            );
        }
    }
}

#[test]
fn selected_programme_owns_only_its_dependents_and_all_late_failures_roll_back() {
    let other = secondary();
    let primary_dep = silent_stream(1, 0, 3, 0, Some(0x0080));
    let independent = silent_frame(0, 3, 0);
    let unit = [&independent[..], &primary_dep, &other, BACK_PAIR].concat();
    let mut decoder = complete(1);
    let mut baseline = complete(1);
    let output = decoder.decode(&unit, None).unwrap();
    assert_eq!(output, baseline.decode(&unit, None).unwrap());
    assert!(output.frames.iter().map(|f| f.frame).eq([2, 3]));
    assert_eq!(
        output.channels,
        [Channel::FrontCenter, Channel::BackLeft, Channel::BackRight]
    );
    let only = Eac3Decoder::new(Eac3Selection::Independent(1.try_into().unwrap()))
        .decode(&unit, None)
        .unwrap();
    assert!(only.samples.iter().any(|s| s.abs() > 0.1));
    assert_eq!(only.frames.len(), 1);
    assert_eq!(only.frames[0].frame, 2);
    assert!(
        output
            .samples
            .as_chunks::<3>()
            .0
            .iter()
            .map(|s| s[0])
            .eq(only.samples)
    );
    let zero = complete(0).decode(&unit, None).unwrap();
    assert_eq!(zero.channels, [Channel::FrontCenter, Channel::TopCenter]);
    assert!(zero.samples.iter().all(|&s| s == 0.));

    let conflict = silent_stream(1, 1, 3, 0, Some(0x4000));
    let duplicate = [
        &unit[..],
        &conflict,
        &silent_stream(1, 2, 3, 0, Some(0x4000)),
    ]
    .concat();
    let wrong_config =
        Eac3Config::decode_exact(&[0x14, 1, 0x20, 2, 2, 8, 0x20, 2, 2, 1][..]).unwrap();
    let mut corrupt = unit.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    let missing = &unit[..unit.len() - BACK_PAIR.len()];
    let good_config =
        Eac3Config::decode_exact(&[0x14, 1, 0x20, 2, 2, 8, 0x20, 2, 2, 2][..]).unwrap();
    for (input, config) in [
        (&corrupt[..], None),
        (&duplicate[..], None),
        (&unit[..], Some(&wrong_config)),
        (missing, Some(&good_config)),
        (&unit[..unit.len() - 1], None),
        (ENHANCED, None),
    ] {
        assert!(decoder.decode(input, config).is_err());
        assert!(decoder.decode_pcm(input, config).is_err());
        let r =
            decoder.inspect_with_options(Bytes::copy_from_slice(input), config, Default::default());
        assert!(r.parsed.is_err());
        assert!(!r.tree.diagnostics.is_empty());
    }
    assert!(matches!(
        decoder.decode(&duplicate, None),
        Err(Ac3Error::ConflictingChannel {
            first: 4,
            second: 5,
            ..
        })
    ));
    assert!(matches!(
        decoder.decode(ENHANCED, None),
        Err(Ac3Error::MissingProgram { id, .. }) if id.get() == 1
    ));
    assert_eq!(
        decoder.decode(&unit, Some(&good_config)).unwrap(),
        baseline.decode(&unit, None).unwrap()
    );
    decoder.reset();
    assert_eq!(decoder.decode(&unit, None).unwrap(), output);
}

#[test]
fn dependent_centre_replaces_nonzero_samples_and_keeps_the_coded_slot_order() {
    // Repack the two independent tones as C, R (chanmap 0x6000).
    // The first coded slot replaces the centre, but PCM order is R, C.
    let mut dependent = BACK_PAIR.to_vec();
    dependent[6..9].copy_from_slice(&[0xd6, 0, 0]);
    dependent[382..].copy_from_slice(&[0x53, 0x04]);
    let unit = Bytes::from([ENHANCED, &dependent].concat());
    let mut decoder = complete(0);
    let mut samples = Vec::new();
    for _ in 0..2 {
        let out = decoder.decode(&unit, None).unwrap();
        assert_eq!(out.channels, [Channel::FrontRight, Channel::FrontCenter]);
        assert_eq!(out.frames[0].output_channels, [None]);
        assert_eq!(out.frames[1].output_channels, [Some(0), Some(1)]);
        let routes = out
            .packet
            .program(Eac3ProgramId::PRIMARY)
            .unwrap()
            .routes()
            .unwrap();
        assert_eq!((routes[0].frame, routes[0].coded_channel), (1, 1));
        assert_eq!((routes[1].frame, routes[1].coded_channel), (1, 0));
        samples.extend(out.samples);
    }
    // Independent FFmpeg f32le reference from two consecutive packets.
    assert_eq!(samples.len(), 3072 * 2);
    for (i, right, centre) in [
        (398, 0.1246376, -0.1036242),
        (1535, -0.0484908, 0.1099341),
        (1536, -0.0347349, 0.1093694),
        (1552, 0.1372716, 0.0211644),
        (3071, -0.0484469, 0.1099311),
    ] {
        assert!((samples[2 * i] - right).abs() < 0.0004, "R {i}");
        assert!((samples[2 * i + 1] - centre).abs() < 0.0004, "C {i}");
    }
}

#[test]
fn changing_maps_or_removing_a_dependent_does_not_reuse_stale_tails() {
    let unit = [ENHANCED, BACK_PAIR].concat();
    let mut overhead = BACK_PAIR.to_vec();
    overhead[6..9].copy_from_slice(&[0xd0, 0x01, 0]);
    overhead[382..].copy_from_slice(&[0xbb, 0]);
    let changed = [ENHANCED, &overhead].concat();
    let mut decoder = complete(0);
    decoder.decode_pcm(&unit, None).unwrap();
    for next in [&changed[..], &unit] {
        let pcm = decoder.decode(next, None).unwrap();
        assert!(pcm.frames[0].blocks[0].previous.is_some());
        assert!(pcm.frames[1].blocks[0].previous.is_none());
        let cold = complete(0).decode_pcm(next, None).unwrap();
        assert!(
            pcm.samples
                .as_chunks::<3>()
                .0
                .iter()
                .zip(cold.samples.as_chunks::<3>().0.iter())
                .all(|(a, b)| a[1..] == b[1..])
        );
        decoder.decode_pcm(ENHANCED, None).unwrap();
    }
}

#[test]
fn simultaneous_short_frames_replace_channels_without_double_counting() {
    let mut packet = Vec::new();
    for code in [0, 1, 2] {
        packet.extend(silent_frame(0, code, 0));
        packet.extend(silent_stream(1, 0, code, 0, None));
        packet.extend(silent_stream(1, 1, code, 0, Some(0x0080)));
    }
    let mut decoder = complete(0);
    decoder.decode_pcm(ENHANCED, None).unwrap();
    let out = decoder.decode(&packet, None).unwrap();
    assert_eq!(out.channels, [Channel::FrontCenter, Channel::TopCenter]);
    assert_eq!(out.samples, vec![0.; 1536 * 2]);
    // Even a measured zero has an origin. Simultaneous streams advance
    // independently across the 1, 2 and 3 block groups of this packet.
    let warm = complete(0).decode(ENHANCED, None).unwrap();
    let last = warm.frames[0].blocks.last().unwrap();
    let mut origins = [Some(last.start_bit..last.end_bit), None, None];
    for group in out.frames.as_chunks::<3>().0 {
        for (slot, frame) in group.iter().enumerate() {
            for block in &frame.blocks {
                assert_eq!(block.previous, origins[slot]);
                origins[slot] = Some(block.start_bit..block.end_bit);
            }
        }
        assert_eq!(group[0].output_channels, [None]);
        assert_eq!(group[1].output_channels, [Some(0)]);
        assert_eq!(group[2].output_channels, [Some(1)]);
    }
    assert!(
        out.frames
            .iter()
            .map(|f| f.first_block)
            .eq([0, 0, 0, 1, 1, 1, 3, 3, 3])
    );
    assert!(
        out.frames
            .iter()
            .map(|f| f.blocks.len())
            .eq([1, 1, 1, 2, 2, 2, 3, 3, 3])
    );
    let independent = Eac3ProgramId::PRIMARY;
    assert_eq!(
        out.packet.program(independent).unwrap().routes().unwrap()[0].frame,
        1
    );
}

#[test]
fn packet_block_scan_matches_the_selected_decodes_without_choosing_a_programme() {
    use codec_ac3::{Eac3Packet, decode::Eac3BlockScan};
    use wire_codec::{BitPos, WireDecodeWith, WireInspectWith};

    let data = Bytes::from([ENHANCED, BACK_PAIR, &secondary(), BACK_PAIR].concat());
    let scan = Eac3Packet::inspect_bytes_with(
        data.clone(),
        Eac3BlockScan {
            cancelled: &mut || false,
        },
    );
    let packet = scan.parsed.unwrap();
    assert_eq!(packet, Eac3Packet::decode_exact(data.clone()).unwrap());
    let split = crate::split_buffer(&data, ENHANCED.len() + 5);
    assert_eq!(
        packet,
        Eac3Packet::decode_with_exact(
            split,
            Eac3BlockScan {
                cancelled: &mut || false
            },
        )
        .unwrap()
    );
    coverage(&scan.tree, data.len());
    field(
        &scan.tree,
        "substreams.frame[2].syncframe.body.bits.audfrm.snroffststr",
        5176,
        2,
        SyntaxValue::UInt(0),
    );
    for programme in [0, 1] {
        let pcm = complete(programme).decode(&data, None).unwrap();
        for frame in pcm.frames {
            for (i, block) in frame.blocks.iter().enumerate() {
                let path = format!(
                    "substreams.frame[{}].syncframe.body.bits.audblk[{i}]",
                    frame.frame
                );
                let node = scan.tree.find_by_path(&path).unwrap();
                assert_eq!(node.span.start, BitPos::from_total_bits(0, block.start_bit));
                assert_eq!(node.span.end, BitPos::from_total_bits(0, block.end_bit));
            }
        }
    }
}

#[test]
fn invalid_programme_topology_precedes_errors_in_the_same_frames_audio_blocks() {
    use codec_ac3::{Eac3Packet, decode::Eac3BlockScan};
    use wire_codec::{WireInspect, WireInspectWith};
    // Every offending frame also has the reserved snroffststr value 3.
    // Its CRC is valid. Only the preceding BSI belongs to a usable prefix.
    let bad_dep = silent_stream(1, 0, 3, 3, None);
    let short = silent_frame(0, 0, 0);
    let cases = [
        (1, vec![silent_stream(0, 1, 3, 3, None)], "primary_first"),
        (
            0,
            vec![silent_frame(2, 3, 0), bad_dep.clone()],
            "converted_parent",
        ),
        (
            0,
            vec![ENHANCED.to_vec(), silent_stream(1, 0, 3, 0, None), bad_dep],
            "dependent_id",
        ),
        (
            2,
            vec![ENHANCED.to_vec(), silent_stream(0, 2, 3, 3, None)],
            "independent_id",
        ),
        (
            0,
            vec![ENHANCED.to_vec(), silent_stream(1, 0, 0, 3, None)],
            "num_blocks",
        ),
        (
            0,
            vec![ENHANCED.to_vec(), silent_frame(0, 3, 3)],
            "audio_blocks",
        ),
        (
            0,
            vec![
                short.clone(),
                short.clone(),
                silent_stream(1, 0, 0, 3, None),
            ],
            "group_frames",
        ),
        (
            0,
            vec![
                short.clone(),
                silent_stream(1, 0, 0, 0, None),
                short,
                silent_stream(1, 0, 0, 3, Some(0x0080)),
            ],
            "chanmap",
        ),
    ];
    for (program, frames, reason) in cases {
        let index = frames.len() - 1;
        let input = Bytes::from(frames.concat());
        let mut decoder = complete(program);
        let raw = Eac3Packet::inspect_bytes(input.clone());
        let scan = Eac3Packet::inspect_bytes_with(
            input.clone(),
            Eac3BlockScan {
                cancelled: &mut || false,
            },
        );
        let decoded = decoder.inspect_with_options(input.clone(), None, Default::default());
        for error in [
            Eac3Packet::decode_exact(crate::split_buffer(&input, input.len() - 5)).unwrap_err(),
            raw.parsed.unwrap_err(),
            scan.parsed.unwrap_err(),
            decoded.parsed.unwrap_err(),
            decoder.decode_pcm(&input, None).unwrap_err(),
            decoder.decode(&input, None).unwrap_err(),
        ] {
            assert!(
                matches!(error, Ac3Error::Packet { frame, field, .. } if frame == index && field == reason),
                "{reason}: {error}"
            );
        }
        let prefix = format!("substreams.frame[{index}].syncframe.body.bits");
        for tree in [&raw.tree, &scan.tree, &decoded.tree] {
            assert!(tree.find_by_path(&format!("{prefix}.bsi")).is_some());
            assert!(tree.find_by_path(&format!("{prefix}.audfrm")).is_none());
            assert!(!tree.diagnostics.is_empty());
        }
        if program == 0 {
            assert_eq!(
                decoder.decode(ENHANCED, None).unwrap(),
                complete(0).decode(ENHANCED, None).unwrap()
            );
        }
    }
}

#[test]
fn unsupported_block_tool_keeps_its_field_and_does_not_hide_the_next_programme() {
    use codec_ac3::{Eac3Feature, Eac3Packet, decode::Eac3BlockScan};
    use wire_codec::{NodeStatus, WireDecodeWith, WireInspectWith};
    let data = Bytes::from([aht_frame(), secondary()].concat());
    let report = Eac3Packet::inspect_bytes_with(
        data.clone(),
        Eac3BlockScan {
            cancelled: &mut || false,
        },
    );
    let plain = Eac3Packet::decode_with_exact(
        data.clone(),
        Eac3BlockScan {
            cancelled: &mut || false,
        },
    );
    for result in [plain, report.parsed] {
        assert!(matches!(
            result,
            Err(Ac3Error::UnsupportedEac3(
                Eac3Feature::AdaptiveHybridTransform
            ))
        ));
    }
    let flag = report
        .tree
        .find_by_path("substreams.frame[0].syncframe.body.bits.audfrm.aht[0].chahtinu")
        .unwrap();
    assert_eq!(flag.status, NodeStatus::Invalid);
    assert!(report.tree.diagnostics.iter().any(|d| d.node_id == flag.id));
    assert!(
        report
            .tree
            .find_by_path("substreams.frame[0].syncframe.body.bits.auxdata.audio_blocks_and_fill")
            .is_some()
    );
    assert!(
        report
            .tree
            .find_by_path("substreams.frame[0].syncframe.body.bits.auxdata.fill")
            .is_none()
    );
    field(
        &report.tree,
        "substreams.frame[1].syncframe.body.bits.audfrm.snroffststr",
        568,
        2,
        SyntaxValue::UInt(0),
    );
    assert_eq!(
        report.tree.root().unwrap().span.wire_bits(),
        data.len() as u64 * 8
    );
    // An unrelated tool still cannot prevent listening to programme 1.
    // Keep the second frame byte-identical, including its CRC dither seed.
    let control = [ENHANCED, &secondary()].concat();
    let expected = complete(1).decode_pcm(&control, None).unwrap();
    assert!(complete(1).decode_pcm(&data, None).unwrap().samples == expected.samples);
}

#[test]
fn block_scan_respects_frame_boundaries_cancellation_and_late_crc_errors() {
    use codec_ac3::{Eac3Packet, decode::Eac3BlockScan};
    use wire_codec::{WireDecodeWith, WireInspectWith};
    let mut bytes = [ENHANCED, BACK_PAIR].concat();
    let mut calls = 0;
    let report = Eac3Packet::inspect_bytes_with(
        Bytes::copy_from_slice(&bytes),
        Eac3BlockScan {
            cancelled: &mut || {
                calls += 1;
                calls == 2
            },
        },
    );
    assert!(matches!(report.parsed, Err(Ac3Error::Cancelled)));
    assert_eq!(calls, 2);
    assert!(
        report
            .tree
            .find_by_path("substreams.frame[0].syncframe.body.bits.audblk[5]")
            .is_some()
    );
    assert!(
        report
            .tree
            .find_by_path("substreams.frame[1].syncframe.header")
            .is_none()
    );
    *bytes.last_mut().unwrap() ^= 1;
    for len in [ENHANCED.len() + 2, bytes.len() - 1, bytes.len()] {
        let short = Bytes::copy_from_slice(&bytes[..len]);
        let plain = Eac3Packet::decode_with_exact(
            short.clone(),
            Eac3BlockScan {
                cancelled: &mut || false,
            },
        )
        .unwrap_err();
        let traced = Eac3Packet::inspect_bytes_with(
            short,
            Eac3BlockScan {
                cancelled: &mut || false,
            },
        );
        assert_eq!(plain.to_string(), traced.parsed.unwrap_err().to_string());
        assert_eq!(matches!(plain, Ac3Error::Crc { .. }), len == bytes.len());
        assert!(
            traced
                .tree
                .find_by_path("substreams.frame[0].syncframe.crc2")
                .is_some()
        );
    }
}
