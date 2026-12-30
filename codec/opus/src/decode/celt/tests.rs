use bytes::Bytes;
use wire_codec::{BitHit, BitPos, BitSpan, InspectOptions, NodeStatus, SyntaxValue};

use super::*;
use crate::toc::OpusTocConfig::{CeltFb5Ms, CeltFb10Ms, CeltNb5Ms};
use crate::{decode::Decoder, head::OpusHead};

// Independent fixtures from an FFmpeg libopus low-delay encoder fed
// 48 kHz tones, clicks and white noise. Each slice excludes the TOC.
// Range endpoints and PCM anchors come from a libopus float decode.
const TRANSIENT: &[u8] = &[
    126, 1, 66, 36, 18, 158, 77, 163, 56, 123, 85, 163, 31, 2, 102, 225, 52, 29, 116, 204, 81, 130,
    85, 51, 165, 199, 90, 99, 68, 12, 106, 249, 135, 247, 208, 236, 179, 99, 209, 120, 157, 214,
    161, 162, 216, 159, 102, 208, 19, 254, 150, 7, 49, 146, 107, 21, 61, 138, 203, 197, 6, 200,
    180, 150, 85, 93, 49, 75, 72, 76, 120, 6, 144, 5, 246, 3, 63, 157, 93,
];
const NARROW: &[u8] = &[180, 188, 49, 61, 78, 154, 128, 27, 75, 57];

fn anchors(samples: &[f32], expected: &[(usize, f32)]) {
    for &(at, reference) in expected {
        assert!(
            (samples[at] - reference).abs() < 1e-6,
            "sample {at}: {} vs {reference}",
            samples[at]
        );
    }
}

#[test]
fn transient_energy_budget_and_signed_pyramid_match_the_reconstructed_samples() {
    let mut rd = RangeDecoder::new(TRANSIENT);
    rd.trace();
    let (pcm, report) = CeltDecoder::default()
        .decode_to(&mut rd, CeltFb10Ms, 2, 2, true)
        .unwrap();
    assert_eq!(rd.range(), 0x071e_aa00);
    assert_eq!(pcm.len(), 960);
    anchors(
        &pcm,
        &[
            (113, -0.0044199),
            (211, 0.007343648),
            (620, -0.08864279),
            (959, -0.1360513),
        ],
    );
    let report = report.unwrap();
    assert!(report.intra && report.transient && report.dual_stereo && report.anti_collapse);
    assert_eq!((report.intensity_start, report.coded_bands), (Some(10), 18));
    assert_eq!(report.bands.len(), 21);
    let low = &report.bands[0];
    assert_eq!((low.start_hz, low.end_hz), (0, 200));
    assert_eq!(low.coarse_log2, [6.4375, 6.4375]);
    assert_eq!((low.fine_bits, low.finalized), (1, true));
    assert_eq!(low.energy_log2, [6.8125, 6.0625]);
    assert_eq!(low.collapse_masks, [9, 13]);
    assert_eq!(low.shape_eighths, 126);
    assert_eq!(low.pulses, 8);
    assert_eq!(low.partitions.len(), 2);
    assert_eq!(low.partitions[0].vector, [-3, 0, 0, 1]);
    assert_eq!(low.partitions[1].vector, [-2, 0, -1, 1]);
    assert_eq!(
        (low.partitions[1].index, low.partitions[1].codewords),
        (147, 192)
    );
    assert!(report.bands[10].inverted);
    assert_eq!(report.bands[10].residuals, [0, -1]);
    assert_eq!(report.bands[20].pulses, 0);
    assert_eq!(report.bands[20].end_hz, 20000);
    assert!(report.bands.windows(2).all(|pair| {
        pair[0].end_hz == pair[1].start_hz
            && pair[0].shape_bits_q3.end == pair[1].shape_bits_q3.start
    }));

    let mut plain = RangeDecoder::new(TRANSIENT);
    let (samples, untraced) = CeltDecoder::default()
        .decode_to(&mut plain, CeltFb10Ms, 2, 2, false)
        .unwrap();
    assert!(untraced.is_none());
    assert_eq!(samples, pcm);
    assert_eq!(
        (plain.tell_frac(), plain.range()),
        (rd.tell_frac(), rd.range())
    );
}

#[test]
fn narrowband_post_filter_and_silence_flush_previous_overlap() {
    let mut decoder = CeltDecoder::default();
    let mut rd = RangeDecoder::new(NARROW);
    let (pcm, trace) = decoder.decode_to(&mut rd, CeltNb5Ms, 1, 1, true).unwrap();
    assert_eq!(rd.range(), 0x0272_e640);
    let trace = trace.unwrap();
    assert_eq!(trace.bands.len(), 13);
    assert_eq!(
        trace.post_filter,
        Some(CeltPostFilter {
            period: 120,
            gain: 0.46875,
            tapset: 0
        })
    );
    assert_eq!(pcm.len(), 240);
    anchors(
        &pcm,
        &[(54, -0.014520778), (136, 0.031932622), (239, 0.019707762)],
    );

    let mut silence = RangeDecoder::new(&[255, 254]);
    let (pcm, trace) = decoder
        .decode_to(&mut silence, CeltNb5Ms, 1, 1, true)
        .unwrap();
    assert_eq!(silence.range(), 0x0100_0000);
    assert!(trace.unwrap().silence);
    assert!(pcm[..120].iter().any(|x| x.abs() > 1e-5));
    let (initial, _) = CeltDecoder::default()
        .decode_to(&mut RangeDecoder::new(&[255, 254]), CeltNb5Ms, 1, 1, false)
        .unwrap();
    assert_eq!(initial, [0.0; 240]);
}

#[test]
fn coded_channels_can_change_without_discarding_stereo_overlap() {
    let frames: [&[u8]; 4] = [
        &[
            126, 4, 96, 2, 173, 108, 129, 105, 168, 141, 126, 78, 185, 1, 206, 255, 117, 35, 83,
            150, 148, 5, 81, 96, 109, 198, 192, 44,
        ],
        &[
            195, 115, 138, 141, 255, 203, 95, 214, 237, 42, 119, 73, 62, 5, 143, 232, 46, 117, 27,
            89, 7, 100, 74, 113,
        ],
        &[
            103, 192, 6, 174, 25, 119, 200, 162, 153, 110, 223, 6, 76, 174, 50, 181, 191, 228, 113,
            20, 104, 229, 210,
        ],
        &[
            57, 155, 25, 132, 20, 0, 198, 27, 155, 180, 115, 229, 233, 253, 253, 106, 225, 176, 109,
        ],
    ];
    let ranges = [0x3668_2d40, 0x0362_7870, 0x08d2_6670, 0x1678_b800];
    let mut decoder = CeltDecoder::default();
    for (i, bytes) in frames.iter().enumerate() {
        let ch = if i == 3 { 1 } else { 2 };
        let mut rd = RangeDecoder::new(bytes);
        let (samples, _) = decoder.decode_to(&mut rd, CeltFb5Ms, ch, 2, false).unwrap();
        assert_eq!(rd.range(), ranges[i]);
        assert_eq!(samples.len(), 480);
        if i == 3 {
            anchors(
                &samples,
                &[
                    (0, 0.25624418),
                    (1, 0.20302543),
                    (61, -0.09194125),
                    (479, 0.051949903),
                ],
            );
        }
    }
}

#[test]
fn invalid_channel_requests_do_not_consume_entropy_or_commit_history() {
    let mut decoder = CeltDecoder::default();
    for (coded, out) in [(0, 1), (3, 2), (1, 0), (2, 3)] {
        let mut rd = RangeDecoder::new(TRANSIENT);
        assert!(matches!(
            decoder.decode_to(&mut rd, CeltFb10Ms, coded, out, false),
            Err(DecodeError::Invalid(_))
        ));
        assert_eq!((rd.tell(), rd.range()), (1, 1 << 31));
    }
    let mut rd = RangeDecoder::new(TRANSIENT);
    let (mono, _) = decoder.decode_to(&mut rd, CeltFb10Ms, 2, 1, false).unwrap();
    assert_eq!(rd.range(), 0x071e_aa00);
    let mut rd = RangeDecoder::new(TRANSIENT);
    let (stereo, _) = CeltDecoder::default()
        .decode_to(&mut rd, CeltFb10Ms, 2, 2, false)
        .unwrap();
    assert_eq!(mono.len(), 480);
    assert!(
        mono.iter()
            .zip(stereo.as_chunks::<2>().0)
            .all(|(y, pair)| (*y - (pair[0] + pair[1]) * 0.5).abs() < 1e-6)
    );
}

#[test]
fn invalid_pvq_rank_does_not_advance_the_predictor_or_overlap() {
    let mut decoder = CeltDecoder::default();
    decoder
        .decode_to(&mut RangeDecoder::new(TRANSIENT), CeltFb10Ms, 2, 2, false)
        .unwrap();
    let mut unchanged = decoder.clone();
    // A non-power-of-two CWRS alphabet leaves unused combinations
    // of arithmetic high bits and uncoded low bits (§4.1.5).
    let bad = std::array::from_fn::<_, 38, _>(|i| i as u8);
    let mut rd = RangeDecoder::new(&bad);
    assert!(matches!(
        decoder.decode_to(&mut rd, CeltNb5Ms, 2, 2, true),
        Err(DecodeError::Invalid(_))
    ));
    assert!(rd.symbols() > 20);
    let next = |d: &mut CeltDecoder| {
        d.decode_to(&mut RangeDecoder::new(NARROW), CeltNb5Ms, 1, 2, true)
            .unwrap()
    };
    assert_eq!(next(&mut decoder), next(&mut unchanged));
}

#[test]
fn inspect_links_energy_and_pyramid_symbols_to_the_decoded_spectrum() {
    let mut decoder = Decoder::new(&OpusHead::stereo_48k(0)).unwrap();
    let packet = Bytes::from([&[0xf4][..], TRANSIENT].concat());
    let report = decoder.inspect(packet.clone(), InspectOptions::default());
    let info = report.parsed.unwrap();
    assert_eq!(info.final_range, 0x071e_aa00);
    assert_eq!(info, decoder.decode(packet.clone()).unwrap());
    let tree = report.tree;
    assert!(!tree.is_partial());
    let node = |name| {
        tree.find_by_path(name)
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    let symbols = node("streams.stream[0].frames.symbols");
    assert_eq!(symbols.span, BitSpan::from_byte_range(1, packet.len()));
    assert_eq!(
        node("celt_header[0].transient").value,
        SyntaxValue::Bool(true)
    );
    let bands = &info.frames[0].celt.as_ref().unwrap().bands;
    assert_eq!(
        node("coarse_energy[10].energy_residual[1]").value,
        SyntaxValue::Int(i64::from(bands[10].residuals[1]))
    );
    // Raw bits for the first coded channel are physically last in the frame.
    let left = node("raw_bits.fine_energy[0].left_refinement");
    let right = node("raw_bits.fine_energy[0].right_refinement");
    assert_eq!(left.value, SyntaxValue::UInt(1));
    assert_eq!(right.value, SyntaxValue::UInt(0));
    assert_eq!(left.span.start, BitPos::new(79, 7));
    assert_eq!(right.span.end, left.span.start);
    assert_eq!(tree.node_at_bit(left.span.start), BitHit::Node(left.id));
    let rank = node("spectral_shape[0].pvq_codeword[1]");
    assert_eq!(
        rank.value,
        SyntaxValue::UInt(u64::from(bands[0].partitions[1].index))
    );
    assert_eq!(tree.node_at_bit(rank.span.start), BitHit::Node(rank.id));
    assert_eq!(
        rank.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Contextual)
    );
    assert!(rank.value_info().is_none());
    let spread = node("celt_allocation[0].spread")
        .desc
        .semantics
        .values
        .unwrap();
    assert_eq!(
        spread.entries().iter().map(|v| v.label).collect::<Vec<_>>(),
        ["None", "15", "10", "5"]
    );
    assert_eq!(
        CeltSymbols::F
            .sign
            .descriptor()
            .semantics
            .values
            .unwrap()
            .lookup(0)
            .unwrap()
            .label,
        "Positive"
    );
    // A symbol may consume zero bits when normalization is deferred.
    // All direct children must still account for the full group in order.
    for parent in tree.nodes.iter().filter(|n| n.depth >= symbols.depth) {
        let mut children = tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(parent.id))
            .peekable();
        if children.peek().is_none() {
            continue;
        }
        let mut at = parent.span.start;
        for child in children {
            assert_eq!(child.span.start, at, "{}", tree.node_path(child.id));
            at = child.span.end;
        }
        assert_eq!(at, parent.span.end, "{}", tree.node_path(parent.id));
    }
}

#[test]
fn raw_pitch_and_gain_have_exact_reverse_read_positions() {
    let mut decoder = Decoder::new(&OpusHead::mono_48k(0)).unwrap();
    let packet = Bytes::from([&[0x88][..], NARROW].concat());
    let report = decoder.inspect(packet.clone(), InspectOptions::default());
    let info = report.parsed.unwrap();
    assert_eq!(info.final_range, 0x0272_e640);
    assert_eq!(
        info.samples,
        decoder.decode_pcm(packet.clone()).unwrap().samples
    );
    let tree = report.tree;
    let taps = tree.find_by_path("celt_header[0].tapset").unwrap();
    assert_eq!(taps.value, SyntaxValue::UInt(0));
    assert_eq!(taps.value_info().unwrap().label, "[1256.0, 889.0, 531.0]");
    let pitch = tree
        .find_by_path("raw_bits.celt_header[0].fine_pitch")
        .unwrap();
    assert_eq!(pitch.value, SyntaxValue::UInt(57));
    assert_eq!(pitch.span.start, BitPos::new(10, 2));
    assert_eq!(pitch.span.end, BitPos::new(11, 0));
    assert_eq!(&packet[pitch.span.byte_range()], &[57]);
    assert_eq!(tree.node_at_bit(BitPos::new(10, 7)), BitHit::Node(pitch.id));
    let gain = tree
        .find_by_path("raw_bits.celt_header[0].pitch_gain")
        .unwrap();
    assert_eq!(gain.value, SyntaxValue::UInt(4));
    assert_eq!(gain.span.start, BitPos::new(9, 7));
    assert_eq!(gain.span.end, pitch.span.start);
    assert_eq!(tree.node_at_bit(BitPos::new(10, 1)), BitHit::Node(gain.id));
}

#[test]
fn bad_rank_preserves_the_entropy_prefix_during_inspection() {
    let mut decoder = Decoder::new(&OpusHead::stereo_48k(0)).unwrap();
    let packet: Bytes = std::iter::once(0x8c).chain(0u8..38).collect();
    let report = decoder.inspect(packet.clone(), InspectOptions::default());
    for error in [
        report.parsed.unwrap_err(),
        decoder.decode(packet).unwrap_err(),
    ] {
        let DecodeError::Frame {
            stream: 0,
            frame: 0,
            source,
        } = error
        else {
            panic!("{error}")
        };
        assert!(matches!(
            *source,
            DecodeError::Invalid("uniform value outside alphabet")
        ));
    }
    let tree = report.tree;
    let prior = tree
        .find_by_path("symbols.spectral_shape[9].pvq_codeword")
        .unwrap();
    assert_eq!(prior.status, NodeStatus::Ok);
    assert_eq!(prior.value, SyntaxValue::UInt(118));
    let invalid = tree
        .find_by_path("raw_bits.spectral_shape[10].pvq_codeword")
        .unwrap();
    assert_eq!(invalid.status, NodeStatus::Invalid);
    assert_eq!(invalid.value, SyntaxValue::UInt(1735));
    assert_eq!(invalid.span.start, BitPos::new(28, 3));
    assert_eq!(invalid.span.end, BitPos::new(29, 6));
    assert_eq!(
        tree.node_at_bit(invalid.span.start),
        BitHit::Node(invalid.id)
    );
    assert_eq!(tree.diagnostics.len(), 1);
    assert_eq!(tree.diagnostics[0].node_id, invalid.id);
    assert_eq!(tree.diagnostics[0].span, invalid.span);
}

#[test]
fn hybrid_shares_one_entropy_partition_and_preserves_absolute_band_indices() {
    let packet = Bytes::from_static(crate::decode::tests::HYBRID);
    let mut decoder = Decoder::new(&OpusHead::mono_48k(0)).unwrap();
    let report = decoder.inspect(packet.clone(), InspectOptions::default());
    let decoded = report.parsed.unwrap();
    assert_eq!(decoded, decoder.decode(packet).unwrap());
    assert_eq!(decoded.final_range, 0x0890_7800);
    // The resampled SILK contribution can differ by one 16-bit PCM step.
    for (i, reference) in [
        (240, -0.002416042),
        (312, 0.029325569),
        (381, -0.1358462),
        (479, -0.001414761),
    ] {
        assert!((decoded.samples[i] - reference).abs() < 1. / 32768.);
    }
    let frame = &decoded.frames[0];
    assert!(frame.silk.is_some());
    let celt = frame.celt.as_ref().unwrap();
    assert!(celt.transient && celt.anti_collapse);
    assert_eq!(celt.bands.len(), 4);
    assert_eq!((celt.bands[0].index, celt.bands[0].start_hz), (17, 8000));
    assert_eq!((celt.bands[1].index, celt.bands[1].pulses), (18, 30));
    assert_eq!(celt.bands[1].partitions[0].index, 177150);
    let tree = report.tree;
    assert!(tree.diagnostics.is_empty());
    let symbols = tree
        .find_by_path("streams.stream[0].frames.symbols")
        .unwrap();
    for group in [
        "silk_channel_header[0]",
        "coarse_energy[17]",
        "time_frequency[17]",
        "spectral_shape[18]",
    ] {
        assert_eq!(tree.find_by_path(group).unwrap().parent, Some(symbols.id));
    }
    assert!(tree.find_by_path("coarse_energy[0]").is_none());
    // A large pyramid rank uses an arithmetic prefix and 16 raw low bits.
    let front = tree
        .find_by_path("symbols.spectral_shape[18].pvq_codeword[0]")
        .unwrap();
    let tail = tree
        .find_by_path("raw_bits.spectral_shape[18].pvq_codeword")
        .unwrap();
    assert_eq!(front.value, SyntaxValue::UInt(2));
    assert_eq!(tail.value, SyntaxValue::UInt(46078));
    assert_eq!(tail.span.wire_bits(), 16);
    assert_eq!(tree.node_at_bit(tail.span.start), BitHit::Node(tail.id));
}

#[test]
fn shape_and_entropy_bounds_hold_at_every_celt_frame_size_and_bandwidth() {
    for index in 16..32 {
        let config = OpusTocConfig::try_from_index(index).unwrap();
        for channels in 1..=2 {
            let mut decoder = CeltDecoder::default();
            let mut short = [0; 32];
            short[0] = 0x55;
            for bytes in [&[0; 2][..], &[0; 1275][..], &short[..]] {
                let mut rd = RangeDecoder::new(bytes);
                let (pcm, trace) = decoder
                    .decode_to(&mut rd, config, channels, channels, true)
                    .unwrap_or_else(|e| {
                        panic!("{config:?} {channels}ch {} bytes: {e}", bytes.len())
                    });
                assert_eq!(
                    pcm.len(),
                    channels * config.frame_duration().samples_48k() as usize
                );
                assert!(pcm.iter().all(|x| x.is_finite()));
                assert!(rd.tell() <= bytes.len() as u32 * 8);
                let trace = trace.unwrap();
                assert_eq!(
                    trace.bands.len(),
                    [13, 17, 19, 21][usize::from(index - 16) / 4]
                );
                for band in trace.bands {
                    assert!(band.shape_bits_q3.end <= rd.tell_frac());
                    assert!(band.fine_bits + u8::from(band.finalized) <= 8);
                    for part in band.partitions {
                        assert!(part.index < part.codewords);
                        assert_eq!(part.vector.len(), usize::from(part.dimensions));
                        assert_eq!(
                            part.vector.iter().map(|v| v.unsigned_abs()).sum::<u16>(),
                            part.pulses
                        );
                    }
                }
            }
        }
    }
}
