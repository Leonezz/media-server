use wire_codec::{
    BitHit, BitPos, BitWrite, MsbBitWriter, NodeStatus, SyntaxValue, WireDecode, WireInspect,
    WireInspectWith,
};

use super::{DecodeError, Decoder, MainData, SourceSegment};
use crate::{BlockType, Mp3Frame, Window, tests::check_coverage};

// MPEG-1 at 48 kHz. The first granule encodes (1,0) with one spare bit,
// then (-1,1) across the next byte boundary. The second granule is silent.
fn stereo(back: u16, first: u16, table: u8) -> Mp3Frame {
    let mut side = MsbBitWriter::new();
    side.write_bits(9, u64::from(back)).unwrap();
    side.write_bits(11, 0).unwrap();
    for length in [first, 5, 0, 0] {
        side.write_bits(12, u64::from(length)).unwrap();
        side.write_bits(9, u64::from(length != 0)).unwrap();
        side.write_bits(8, 202).unwrap();
        side.write_bits(5, 0).unwrap();
        side.write_bits(5, table.into()).unwrap();
        side.write_bits(20, 0).unwrap();
    }
    assert_eq!(side.bits_written(), 256);
    let mut buf = vec![0xff, 0xfb, 0xa4, 0x64];
    buf.extend(side.into_vec());
    if back == 0 {
        buf.push(0x41);
    }
    buf.resize(480, 0);
    buf[479] = 0x41;
    Mp3Frame::decode_exact(buf.as_slice()).unwrap()
}

#[test]
fn scfsi_references_only_transmitted_partitions_in_the_main_data_domain() {
    // MPEG-1 mono. With scalefac_compress 5 each long band is one bit.
    // Reuse groups 0 and 2 and transmit 1 and 3 again with a different width.
    let mut side = MsbBitWriter::new();
    side.write_bits(14, 0).unwrap();
    side.write_bits(4, 0b1010).unwrap();
    for (length, compress) in [(21, 5), (20, 9)] {
        side.write_bits(12, length).unwrap();
        side.write_bits(17, 0).unwrap();
        side.write_bits(4, compress).unwrap();
        side.write_bits(26, 0).unwrap();
    }
    let mut raw = vec![0xff, 0xfb, 0xa4, 0xc4];
    raw.extend(side.into_vec());
    raw.resize(480, 0);
    let frame = Mp3Frame::decode_exact(raw.as_slice()).unwrap();
    let plain = Decoder::new().decode(&frame).unwrap();
    let traced = Decoder::new().decode_inspected(&frame).unwrap();
    assert_eq!(plain.channels, traced.channels);
    let [first, second] = &plain.channels[..] else {
        panic!("two mono granules")
    };
    assert!(first.reused_scalefactor_bits().is_empty());
    assert_eq!(second.main_data_bits, 21..41);
    assert_eq!(second.reused_scalefactor_bits(), [0..6, 11..16]);
    assert_eq!(second.bands[6].scalefactor_bits, 21..23);
    assert_eq!(second.bands[11].scalefactor_bits, 11..12);
    assert!(second.bands[21].scalefactor_bits.is_empty());
    check_coverage(&traced.tree.unwrap(), traced.main_data.len());
}

#[test]
fn unaligned_channel_boundaries_and_cross_frame_huffman_codes() {
    let mut decoder = Decoder::new();
    let prev = stereo(0, 4, 1);
    let target = stereo(1, 4, 1);
    assert!(matches!(
        decoder.decode(&target),
        Err(DecodeError::MissingReservoir {
            required: 1,
            available: 0
        })
    ));
    decoder.prime(&prev).unwrap();
    let plain = decoder.clone().decode(&target).unwrap();
    let traced = decoder.decode_inspected(&target).unwrap();
    assert_eq!(plain.pcm, traced.pcm);
    assert_eq!(plain.channels, traced.channels);
    assert_eq!(plain.sources, traced.sources);
    assert!(plain.tree.is_none());
    assert_eq!(traced.main_data.as_ref(), &[0x41, 0]);
    assert_eq!(
        traced.sources,
        [
            SourceSegment {
                frames_back: 1,
                frame_bytes: 479..480,
                main_data_bytes: 0..1
            },
            SourceSegment {
                frames_back: 0,
                frame_bytes: 36..37,
                main_data_bytes: 1..2
            },
        ]
    );
    let [a, b, c, d] = &traced.channels[..] else {
        panic!("four granule/channel records expected");
    };
    assert_eq!(
        (a.huffman_bits, a.stuffing_bits, a.nonzero_lines),
        (3, 1, 1)
    );
    assert_eq!(
        (b.huffman_bits, b.stuffing_bits, b.nonzero_lines),
        (5, 0, 2)
    );
    assert_eq!(a.main_data_bits, 0..4);
    assert_eq!(b.main_data_bits, 4..9);
    assert_eq!(c.main_data_bits, 9..9);
    assert_eq!(d.main_data_bits, 9..9);
    assert!(a.bands[0].mid_side);
    assert_eq!(a.bands[0].gain, 0.25);
    assert_eq!(a.bands[0].energy, 0.03125);
    assert_eq!(b.bands[0].energy, 0.15625);
    assert_eq!(traced.pcm.len(), 2304);
    assert!(traced.pcm.iter().any(|&v| v.abs() > 0.001));
    let tree = traced.tree.unwrap();
    check_coverage(&tree, 2);
    for (path, start, end, value) in [
        ("granule[0].channel[0].pair[0].code", 0, 2, 1),
        ("granule[0].channel[0].pair[0].sign_x", 2, 3, 0),
        ("granule[0].channel[0].stuffing[0].bits", 3, 4, 0),
        ("granule[0].channel[1].pair[0].code", 4, 7, 0),
        ("granule[0].channel[1].pair[0].sign_x", 7, 8, 1),
        ("granule[0].channel[1].pair[0].sign_y", 8, 9, 0),
        ("following_bits", 9, 16, 0),
    ] {
        let node = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
        assert_eq!(node.value, SyntaxValue::UInt(value), "{path}");
        assert_eq!(node.span.start.to_wire_bits(), start);
        assert_eq!(node.span.end.to_wire_bits(), end);
        assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
    }
}

#[test]
fn measured_overlap_stops_after_fifteen_old_filter_slots() {
    use super::GranuleWindow;
    let input = stereo(0, 4, 1);
    let mut decoder = Decoder::new();
    let (out, terms) = decoder.decode_measured(&input).unwrap();
    assert_eq!(terms.len(), 4);
    for (info, part) in out.channels.iter().zip(&terms) {
        for n in 0..GranuleWindow::SAMPLES {
            let i = (usize::from(info.granule) * GranuleWindow::SAMPLES + n) * 2
                + usize::from(info.channel);
            assert_eq!((part.current[n] + part.history[n]) as f32, out.pcm[i]);
        }
    }
    // Granule 1 of this fixture has no coded spectrum, so only the
    // granule 0 tail can still occupy the filter at the next frame.
    assert!(terms[2].current.iter().all(|&v| v == 0.));
    let (_, next) = decoder.decode_measured(&input).unwrap();
    assert_eq!(terms[0].current, next[0].current);
    assert!(next[0].history[..480].iter().any(|&v| v != 0.));
    assert!(next[0].history[480..].iter().all(|&v| v == 0.));
    decoder.reset();
    decoder.prime(&input).unwrap();
    let (_, primed) = decoder.decode_measured(&input).unwrap();
    assert_eq!(primed, terms);
}

#[test]
fn corruption_does_not_advance_reservoir_or_overlap() {
    let mut decoder = Decoder::new();
    decoder.decode(&stereo(0, 4, 1)).unwrap();
    // Of the 444 physical bytes, two have already contributed to frame 0.
    assert!(matches!(
        decoder.decode(&stereo(443, 4, 1)),
        Err(DecodeError::MissingReservoir {
            required: 443,
            available: 442
        })
    ));
    let valid = stereo(1, 4, 1);
    let expected = decoder.clone().decode(&valid).unwrap();
    let truncated = stereo(0, 2, 1);
    for result in [
        decoder.decode(&truncated),
        decoder.decode_inspected(&truncated),
    ] {
        assert!(matches!(
            result,
            Err(DecodeError::ChannelOverrun {
                bit: 2,
                width: 1,
                end: 2
            })
        ));
    }
    let report = MainData::inspect_bytes_with(bytes::Bytes::from_static(&[0x41]), &truncated);
    assert!(matches!(
        report.parsed,
        Err(DecodeError::ChannelOverrun { .. })
    ));
    let node = report
        .tree
        .find_by_path("granule[0].channel[0].pair[0]")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.end, BitPos::new(0, 2));
    assert!(!report.tree.diagnostics.is_empty());
    assert!(report.tree.find_by_path("channel[1]").is_none());
    for table in [4, 14] {
        assert!(matches!(decoder.decode(&stereo(0,4,table)),
            Err(DecodeError::InvalidTable { table: t,bit:0 }) if t==table));
    }
    let mut asynchronous = stereo(0, 4, 1);
    asynchronous.side_info.granules[0][1]
        .as_mut()
        .unwrap()
        .window = Window::Switched {
        block_type: BlockType::Start,
        mixed_block_flag: false,
        table_select: [1, 0],
        subblock_gain: [0; 3],
    };
    assert!(matches!(
        decoder.decode(&asynchronous),
        Err(DecodeError::StereoWindows { granule: 0 })
    ));
    let actual = decoder.decode(&valid).unwrap();
    assert_eq!(actual.pcm, expected.pcm);
    assert_eq!(actual.sources, expected.sources);
    assert_eq!(actual.main_data, expected.main_data);
    decoder.reset();
    assert!(matches!(
        decoder.decode(&valid),
        Err(DecodeError::MissingReservoir { available: 0, .. })
    ));
}

#[test]
fn segmented_main_data_skips_physical_headers_and_retains_only_the_needed_suffix() {
    // MPEG-2 at 24 kHz and 8 kb/s, only three physical data bytes per frame.
    let physical = |back: u8, length: u16| {
        let mut b = [0; 24];
        b[..4].copy_from_slice(&[0xff, 0xf3, 0x14, 0x04]);
        b[4] = back;
        b[5..7].copy_from_slice(&(length << 2).to_be_bytes());
        b[21..].fill(0xff);
        Mp3Frame::decode_exact(&b[..]).unwrap()
    };
    let mut decoder = Decoder::new();
    // Priming ignores a warm-up frame's own dependencies.
    for _ in 0..2 {
        decoder.prime(&physical(255, 0)).unwrap();
    }
    let frame = physical(4, 33);
    let result = decoder.decode_inspected(&frame).unwrap();
    assert_eq!(
        result.sources,
        [
            SourceSegment {
                frames_back: 2,
                frame_bytes: 23..24,
                main_data_bytes: 0..1
            },
            SourceSegment {
                frames_back: 1,
                frame_bytes: 21..24,
                main_data_bytes: 1..4
            },
            SourceSegment {
                frames_back: 0,
                frame_bytes: 21..22,
                main_data_bytes: 4..5
            },
        ]
    );
    assert_eq!(result.main_data.as_ref(), &[0xff; 5]);
    assert_eq!(result.channels[0].huffman_bits, 33);
    assert_eq!(result.channels[1].main_data_bits, 33..33);
    assert!(result.pcm.iter().all(|&v| v == 0.0));
    check_coverage(result.tree.as_ref().unwrap(), 5);
    for _ in 0..100 {
        decoder.prime(&physical(255, 0)).unwrap();
    }
    let last = decoder.decode(&physical(255, 8)).unwrap();
    assert_eq!(
        last.sources,
        [SourceSegment {
            frames_back: 85,
            frame_bytes: 21..22,
            main_data_bytes: 0..1
        }]
    );
    assert!(matches!(
        decoder.prime(&stereo(0, 4, 1)),
        Err(DecodeError::ConfigurationChanged { .. })
    ));
}

#[test]
fn empty_main_data_preserves_silent_frame_duration() {
    let mut bytes = [0; 480];
    bytes[..4].copy_from_slice(&[0xff, 0xfb, 0xa4, 0x44]);
    let frame = Mp3Frame::inspect_slice(&bytes).parsed.unwrap();
    let result = Decoder::new().decode_inspected(&frame).unwrap();
    assert!(result.main_data.is_empty());
    assert!(result.sources.is_empty());
    assert_eq!(result.pcm, vec![0.0; 2304]);
    check_coverage(result.tree.as_ref().unwrap(), 0);
}

#[test]
fn low_rate_window_switching_matches_reference_and_independent_seek() {
    // First four 72-byte frames of an 8 kHz mono, 8 kb/s libmp3lame
    // encoding of a synthesized chirp and gated tone, without Xing or ID3.
    // Reference float PCM from FFmpeg mp3float, without sample trimming.
    #[rustfmt::skip]
    const INPUT: [u8;288] = [
        0xff, 0xe3, 0x18, 0xc4, 0x00, 0x0c, 0xa8, 0x92, 0x98, 0x41, 0x4c, 0x00,
        0x00, 0x06, 0xef, 0x7b, 0xde, 0xf7, 0xbf, 0xde, 0x93, 0x38, 0xc1, 0x81,
        0x81, 0xe3, 0x62, 0x41, 0x31, 0xc6, 0xd7, 0xaf, 0x7e, 0xeb, 0xcc, 0x0f,
        0x21, 0x25, 0x83, 0x70, 0x26, 0x0d, 0xc4, 0xb3, 0xf0, 0x40, 0x10, 0x04,
        0x01, 0x00, 0x4c, 0x1f, 0x07, 0xc3, 0xf0, 0x40, 0x10, 0x04, 0x38, 0x3e,
        0x1f, 0xfd, 0x60, 0xfa, 0xd6, 0x59, 0x63, 0x9e, 0x18, 0x58, 0xff, 0xd4,
        0xff, 0xe3, 0x18, 0xc4, 0x08, 0x0e, 0x50, 0xba, 0xb0, 0x01, 0x99, 0x30,
        0x00, 0x7d, 0x65, 0x99, 0xe6, 0x85, 0x49, 0x62, 0xc2, 0xa8, 0x8c, 0xb4,
        0x00, 0xca, 0x00, 0x19, 0xa4, 0x0b, 0x18, 0x72, 0x0f, 0x5d, 0x32, 0x7e,
        0x8b, 0x08, 0xe3, 0x43, 0xae, 0x81, 0x6f, 0xa7, 0x2a, 0x65, 0xbb, 0x85,
        0xcc, 0xb3, 0x30, 0x42, 0x76, 0xb0, 0xc1, 0x16, 0xdc, 0xdc, 0x6b, 0x18,
        0x9f, 0xfa, 0x6a, 0xff, 0xff, 0xc2, 0xbc, 0x71, 0xa3, 0xb2, 0xe4, 0x86,
        0xff, 0xe3, 0x18, 0xc4, 0x09, 0x0d, 0x48, 0x7a, 0x8c, 0x01, 0xdb, 0x00,
        0x01, 0x31, 0x82, 0xc3, 0x42, 0x5a, 0x35, 0x82, 0xb3, 0x36, 0x84, 0x31,
        0x22, 0xd3, 0x41, 0x52, 0x33, 0x91, 0xe0, 0x10, 0xd3, 0x48, 0x30, 0xb3,
        0x43, 0x6b, 0x6c, 0x31, 0x41, 0xe3, 0x89, 0x20, 0x34, 0x21, 0x93, 0x41,
        0x33, 0x22, 0x2b, 0x47, 0x07, 0x61, 0x73, 0xc9, 0xc5, 0xd5, 0x80, 0x92,
        0xff, 0xff, 0xfe, 0x00, 0xf7, 0x33, 0x8e, 0x21, 0x00, 0x9a, 0x77, 0xe7,
        0xff, 0xe3, 0x18, 0xc4, 0x0e, 0x10, 0x58, 0xde, 0xfa, 0x58, 0x3a, 0x58,
        0x66, 0x08, 0xc1, 0x30, 0x50, 0x44, 0x65, 0x8b, 0xe5, 0xc1, 0x37, 0xe4,
        0xf8, 0x33, 0x24, 0x2d, 0x79, 0x41, 0xdb, 0x4a, 0x17, 0xc3, 0x67, 0x17,
        0xda, 0x2b, 0xb1, 0x57, 0x02, 0xc6, 0x42, 0x20, 0x41, 0x50, 0x21, 0x30,
        0x19, 0x13, 0x88, 0x0b, 0x0d, 0x50, 0x0d, 0x0a, 0x43, 0x61, 0x17, 0xc0,
        0x9a, 0x76, 0xba, 0xbd, 0x0a, 0x05, 0xc9, 0x24, 0x80, 0x0e, 0xb3, 0xe4,
    ];
    let frames: Vec<_> = INPUT
        .as_chunks::<72>()
        .0
        .iter()
        .map(|s| Mp3Frame::decode_exact(s.as_slice()).unwrap())
        .collect();
    let mut sequential = Decoder::new();
    let mut measured = Decoder::new();
    let mut last = vec![];
    let offsets = [0, 65, 172, 235, 318, 446, 514, 575];
    #[rustfmt::skip]
    let reference: [[f32;8];4] = [
        [0.000000e+00, -1.91017e-07, 7.273881e-06, 6.919488e-05, -2.851285e-05, 9.430084e-04, 1.337091e-03, 5.698988e-04],
        [1.26605e-03, -9.909862e-04, 2.295061e-04, 1.423482e-03, 2.249716e-03, -2.863269e-03, 1.109481e-03, -3.829094e-02],
        [-7.502238e-02, -5.229476e-02, 1.08354e-01, 2.728557e-01, 7.001192e-02, 1.154465e-02, -4.389234e-02, -2.162851e-01],
        [-1.518892e-01, 2.259583e-03, -3.097156e-01, 3.425501e-01, 3.304561e-01, -3.583033e-01, 1.061377e-01, 1.676283e-01],
    ];
    for (i, frame) in frames.iter().enumerate() {
        let decoded = sequential.decode_inspected(frame).unwrap();
        let (observed, terms) = measured.decode_measured(frame).unwrap();
        assert_eq!(observed.pcm, decoded.pcm);
        assert_eq!(terms.len(), 1);
        assert_eq!(decoded.pcm.len(), 576);
        for (n, &pcm) in decoded.pcm.iter().enumerate() {
            assert_eq!(
                (terms[0].current[n] + terms[0].history[n]) as f32,
                pcm,
                "frame {i}, sample {n}"
            );
        }
        assert_eq!(terms[0].history.iter().all(|&v| v == 0.), i == 0);
        assert_eq!(decoded.channels.len(), 1);
        let e = &decoded.channels[0];
        assert_eq!(
            e.part2_bits + e.huffman_bits + e.stuffing_bits,
            e.info.part2_3_length
        );
        assert_eq!(e.part2_bits, [10, 0, 0, 48][i]);
        assert_eq!(e.nonzero_lines, [120, 93, 54, 122][i]);
        let shape = match e.info.window {
            Window::Long { .. } => None,
            Window::Switched { block_type, .. } => Some(block_type),
        };
        assert_eq!(
            shape,
            [
                Some(BlockType::Start),
                Some(BlockType::Short),
                Some(BlockType::Stop),
                None
            ][i]
        );
        assert_eq!(e.bands.len(), if i == 1 { 39 } else { 22 });
        assert_eq!(e.bands.iter().map(|b| b.lines.len()).sum::<usize>(), 576);
        for (offset, value) in offsets.into_iter().zip(reference[i]) {
            assert!(
                (decoded.pcm[offset] - value).abs() < 1e-6,
                "frame {i} offset {offset}"
            );
        }
        let tree = decoded.tree.unwrap();
        check_coverage(&tree, decoded.main_data.len());
        for source in &decoded.sources {
            let input = &INPUT[(i - source.frames_back) * 72..];
            assert_eq!(
                &input[source.frame_bytes.clone()],
                &decoded.main_data[source.main_data_bytes.clone()]
            );
        }
        last = decoded.pcm;
    }
    // Two granules of overlap and synthesis warm-up reproduce the target.
    let mut seek = Decoder::new();
    seek.prime(&frames[0]).unwrap();
    for frame in &frames[1..3] {
        seek.decode(frame).unwrap();
    }
    assert_eq!(seek.decode(&frames[3]).unwrap().pcm, last);
    seek.reset();
    assert_eq!(
        seek.decode(&frames[0]).unwrap().pcm,
        Decoder::new().decode(&frames[0]).unwrap().pcm
    );
}

// ISO/IEC 13818-3 §2.4.3.2. The left channel has a single unit line;
// the right carries only intensity positions. scalefac_compress = 172
// gives partition widths [2,2,2,0]. The last band is implicit.
fn intensity_frame(mixed: bool, compress: u16, position: u8, ms: bool) -> Mp3Frame {
    let mut stream = MsbBitWriter::new();
    stream.write_bits(10, 0).unwrap();
    // With compress 60 only the middle partition consumes bits [0,5,0,0].
    let (width, count) = match compress {
        0 => (0, 0),
        60 => (5, if mixed { 15 } else { 7 }),
        172 | 173 => (2, if mixed { 33 } else { 21 }),
        _ => unreachable!(),
    };
    for (length, pairs, scales) in [(3, 1, 0), (width * count, 0, compress)] {
        stream.write_bits(12, length).unwrap();
        stream.write_bits(9, pairs).unwrap();
        stream.write_bits(8, 210).unwrap();
        stream.write_bits(9, scales.into()).unwrap();
        if mixed {
            stream.write_bits(4, 0b1101).unwrap();
            stream.write_bits(5, 1).unwrap();
            stream.write_bits(14, 0).unwrap();
        } else {
            stream.write_bits(6, 1).unwrap();
            stream.write_bits(17, 0).unwrap();
        }
        stream.write_bits(2, 0).unwrap();
    }
    assert_eq!(stream.bits_written(), 17 * 8);
    stream.write_bits(3, 0b010).unwrap();
    if width != 0 {
        for _ in 0..count {
            stream.write_bits(width as u32, position.into()).unwrap();
        }
    }
    let mut raw = vec![0xff, 0xf3, 0xa0, if ms { 0x70 } else { 0x50 }];
    raw.extend(stream.into_vec());
    raw.resize(313, 0);
    Mp3Frame::decode_exact(raw.as_slice()).unwrap()
}

#[test]
fn lsf_intensity_ratios_and_all_ones_sentinel_are_distinct_from_mid_side() {
    for mixed in [false, true] {
        for (compress, position, left, right, intensity) in [
            (0, 0, 1.0, 1.0, true),
            (172, 1, std::f32::consts::FRAC_1_SQRT_2, 1.0, true),
            (173, 1, 0.5, 1.0, true),
            (173, 2, 1.0, 0.5, true),
            (172, 3, 0.5, 0.5, false),
        ] {
            let d = Decoder::new()
                .decode_inspected(&intensity_frame(mixed, compress, position, true))
                .unwrap();
            let bands = if mixed { 36 } else { 22 };
            for (e, energy) in d.channels.iter().zip([left, right]) {
                assert_eq!(e.bands.len(), bands);
                assert_eq!(e.bands[0].intensity, intensity);
                assert_eq!(e.bands[0].mid_side, !intensity);
                assert!((e.bands[0].energy - energy).abs() < 1e-6);
                if mixed {
                    assert_eq!(e.bands[5].lines, 30..36);
                    assert_eq!(e.bands[6].window, Some(0));
                    assert_eq!(e.bands[6].lines, 36..42);
                }
            }
            let tree = d.tree.unwrap();
            check_coverage(&tree, d.main_data.len());
            if compress != 0 {
                let node = tree
                    .find_by_path("channel[1].scalefactor[0].value")
                    .unwrap();
                assert_eq!(node.value, SyntaxValue::UInt(position.into()));
                assert_eq!(node.span.start, BitPos::new(0, 3));
                assert_eq!(node.span.end, BitPos::new(0, 5));
            }
        }
    }
}

#[test]
fn lsf_intensity_reserves_only_the_maximum_of_a_nonempty_partition() {
    for mixed in [false, true] {
        let independent = Decoder::new()
            .decode(&intensity_frame(mixed, 172, 3, false))
            .unwrap();
        for (ch, expected) in independent.channels.iter().zip([1.0, 0.0]) {
            assert!(!ch.bands[0].intensity && !ch.bands[0].mid_side);
            assert!((ch.bands[0].energy - expected).abs() < 1e-6);
        }
        let first = if mixed { 6 } else { 7 };
        for position in 16..=31 {
            let d = Decoder::new()
                .decode(&intensity_frame(mixed, 60, position, true))
                .unwrap();
            let band = &d.channels[1].bands[first];
            assert_eq!(band.scalefactor, position);
            assert_eq!(band.intensity, position != 31);
            assert_eq!(band.mid_side, position == 31);
            assert!(d.channels[1].bands[first - 1].intensity);
        }
    }
}

#[test]
fn escape_bits_precede_each_sign_and_count1_never_consumes_the_next_channel() {
    // Table 31 encodes (15,15) as 0011 with 13 linbits per magnitude.
    // The last four bits 0111 denote a count1 group requiring a fifth
    // sign bit. The next channel begins with 1111 and owns that bit.
    let mut frame = stereo(0, 36, 31);
    let mut bytes = frame.main_data_and_ancillary.to_vec();
    bytes[..6].copy_from_slice(&[0x3f, 0xff, 0xc0, 0, 0x7f, 0]);
    frame.main_data_and_ancillary = bytes.into();
    let d = Decoder::new().decode_inspected(&frame).unwrap();
    let tree = d.tree.unwrap();
    check_coverage(&tree, 6);
    let a = &d.channels[0];
    assert_eq!(
        (a.huffman_bits, a.stuffing_bits, a.nonzero_lines),
        (32, 4, 2)
    );
    let b = &d.channels[1];
    assert_eq!(
        (b.huffman_bits, b.stuffing_bits, b.nonzero_lines),
        (4, 1, 0)
    );
    for (name, start, end, value) in [
        ("linbits_x", 4, 17, 8191),
        ("sign_x", 17, 18, 1),
        ("linbits_y", 18, 31, 0),
        ("sign_y", 31, 32, 0),
    ] {
        let path = format!("channel[0].pair[0].{name}");
        let node = tree.find_by_path(&path).unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(value));
        assert_eq!(node.span.start.to_wire_bits(), start);
        assert_eq!(node.span.end.to_wire_bits(), end);
    }
    for (name, value) in [("x", -8206), ("y", 15)] {
        let path = format!("channel[0].pair[0].{name}");
        let node = tree.find_by_path(&path).unwrap();
        assert_eq!(node.value, SyntaxValue::Int(value));
        assert_eq!(node.span.effective_bits, 0);
    }
}

#[test]
fn main_data_semantics_cover_all_computed_scalefactor_and_huffman_fields() {
    use wire_codec::FieldRole;

    // 1. MPEG-1 frame with scfsi reuse in granule 1, implicit zero-width scalefactors,
    // big_values pair, count1 quadruple, and byte-alignment following_bits.
    let mut side = MsbBitWriter::new();
    side.write_bits(9, 0).unwrap(); // main_data_begin = 0
    side.write_bits(5, 0).unwrap(); // private_bits (MPEG-1 mono)
    side.write_bits(4, 0b1111).unwrap(); // scfsi: reuse all 4 band groups in granule 1
    // Granule 0: part2_3_length = 11 (3 bits big_values pair + 4 bits count1 quad + 4 bits stuffing),
    // big_values = 1, global_gain = 202, scalefac_compress = 0 (implicit 0-width), long window table 1,
    // count1table_select = 0 (table A).
    side.write_bits(12, 11).unwrap();
    side.write_bits(9, 1).unwrap();
    side.write_bits(8, 202).unwrap();
    side.write_bits(4, 0).unwrap(); // scalefac_compress = 0
    side.write_bit(false); // window_switching_flag = 0
    side.write_bits(5, 1).unwrap(); // table_select[0] = 1
    side.write_bits(10, 0).unwrap(); // table_select[1..3]
    side.write_bits(7, 0).unwrap(); // region0_count, region1_count
    side.write_bits(3, 0).unwrap(); // preflag, scalefac_scale, count1table_select = 0 (table A)
    // Granule 1: part2_3_length = 0, reuses granule 0 scalefactors via scfsi.
    side.write_bits(12, 0).unwrap();
    side.write_bits(47, 0).unwrap();
    assert_eq!(side.bits_written(), 17 * 8);

    let mut raw = vec![0xff, 0xfb, 0xa4, 0xc4]; // MPEG-1, 160 kbit/s, 48 kHz, mono, no CRC
    raw.extend(side.into_vec());
    // Main data (11 bits -> 2 bytes):
    // - big_values pair (table 1): "01" -> (1, 0), sign_x "0" -> (+1, 0) [3 bits]
    // - count1 quad (table A / book 32): "0110" -> (v=0, w=1, x=0, y=0) with sign_w "1" -> (0, -1, 0, 0) [5 bits]
    // - remaining 3 bits stuffing "000", then 5 following_bits "00000"
    raw.extend_from_slice(&[0b010_0110_1, 0b000_00000]);
    raw.resize(480, 0);
    let frame = Mp3Frame::decode_exact(raw.as_slice()).unwrap();
    let plain = Decoder::new().decode(&frame).unwrap();
    let traced = Decoder::new().decode_inspected(&frame).unwrap();
    assert_eq!(plain.pcm, traced.pcm);
    assert_eq!(plain.channels, traced.channels);
    let tree = traced.tree.unwrap();
    check_coverage(&tree, traced.main_data.len());

    for node in &tree.nodes {
        let summary = node.desc.semantics.summary.unwrap_or_else(|| {
            panic!("missing summary for {}", node.desc.key);
        });
        assert!(
            !summary.is_empty() && !summary.contains('§'),
            "{}",
            node.desc.key
        );
        assert_eq!(
            node.semantics().refs().next().is_none(),
            node.desc.semantics.citation_policy == wire_codec::CitationPolicy::Local,
            "{}",
            node.desc.key
        );
    }

    for (path, expected, clause) in [
        (
            "granule[0].channel[0].scalefactor[0].sfb",
            SyntaxValue::UInt(0),
            "2.4.3.4.7",
        ),
        (
            "granule[0].channel[0].scalefactor[0].implicit",
            SyntaxValue::UInt(0),
            "2.4.2.7",
        ),
        (
            "granule[1].channel[0].scalefactor[0].reused",
            SyntaxValue::UInt(0),
            "2.4.2.7",
        ),
        (
            "granule[0].channel[0].pair[0].table",
            SyntaxValue::UInt(1),
            "2.4.2.7",
        ),
        (
            "granule[0].channel[0].pair[0].x",
            SyntaxValue::Int(1),
            "2.4.3.4.6",
        ),
        (
            "granule[0].channel[0].pair[0].y",
            SyntaxValue::Int(0),
            "2.4.3.4.6",
        ),
        (
            "granule[0].channel[0].quad[0].v",
            SyntaxValue::Int(0),
            "2.4.3.4.6",
        ),
        (
            "granule[0].channel[0].quad[0].w",
            SyntaxValue::Int(-1),
            "2.4.3.4.6",
        ),
        (
            "granule[0].channel[0].quad[0].x",
            SyntaxValue::Int(0),
            "2.4.3.4.6",
        ),
        (
            "granule[0].channel[0].quad[0].y",
            SyntaxValue::Int(0),
            "2.4.3.4.6",
        ),
    ] {
        let node = tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(node.role(), FieldRole::Computed, "{path}");
        assert_eq!(node.span.effective_bits, 0, "{path}");
        assert_eq!(node.value, expected, "{path}");
        assert!(
            node.semantics().refs().any(|r| r.clause == Some(clause)),
            "{path} missing {clause}"
        );
    }

    let tail = tree.find_by_path("following_bits").unwrap();
    assert_eq!(tail.span.wire_bits(), 5);
    assert_eq!(
        tail.desc.semantics.citation_policy,
        wire_codec::CitationPolicy::Local
    );
    assert!(tail.semantics().refs().next().is_none());

    // 2. Mixed short window exercises the computed `window` subblock index and MPEG-2 LSF citation.
    let mixed = intensity_frame(true, 172, 1, true);
    let mixed_traced = Decoder::new().decode_inspected(&mixed).unwrap();
    let mixed_tree = mixed_traced.tree.unwrap();
    let win = mixed_tree
        .find_by_path("channel[1].scalefactor[6].window")
        .unwrap();
    assert_eq!(win.role(), FieldRole::Computed);
    assert_eq!(win.span.effective_bits, 0);
    assert_eq!(win.value, SyntaxValue::UInt(0));
    assert!(
        win.semantics()
            .refs()
            .any(|r| r.spec == &media_standards::ISO_13818_3_1998 && r.clause == Some("2.4.3.2"))
    );
}
