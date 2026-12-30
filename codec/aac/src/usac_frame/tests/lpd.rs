use super::*;
use crate::usac_frame::Division::{Acelp, TcxLong, TcxMedium, TcxShort};

use wire_codec::{BitWrite, MsbBitWriter};

pub(super) fn lpd(frame: &UsacFrame) -> &LpdPrefix {
    let CoreElement::Single(ChannelPrefix::LinearPrediction(data)) = leading_core(frame) else {
        panic!("expected LPD SCE")
    };
    data
}

pub(super) const ZERO_PAIR: u64 = 0b1111_110_110; // two escaped Q0 indices, Table 37

fn acelp(w: &mut MsbBitWriter, count: usize, width: u32) {
    acelp_with_word(w, count, width, u64::MAX >> (64 - width));
}

fn acelp_with_word(w: &mut MsbBitWriter, count: usize, width: u32, raw: u64) {
    w.write_bits(2, 3).unwrap();
    for i in 0..count {
        let bits = if i == 0 || (i == 2 && count == 4) {
            9
        } else {
            6
        };
        w.write_bits(bits, (1 << bits) - 1).unwrap();
        w.write_bit(true);
        w.write_bits(width, raw).unwrap();
        w.write_bits(7, 127).unwrap();
    }
}

// Independent of LpdMode::divisions. Encode the selected Table 94 row
// with leading and internal Q0 transitions and an immediate TCX stop.
fn schedule(code: u8, row: &[u8], samples: u32) -> (Vec<u8>, usize) {
    let mut w = MsbBitWriter::new();
    w.write_bits(13, 0x1807 | (u64::from(code) << 3)).unwrap();
    let mut k = 0;
    let mut reset = true;
    while k < 4 {
        if k == 0 || (row[k - 1] == b'A') != (row[k] == b'A') {
            w.write_bits(samples / 64, 0).unwrap();
        }
        if row[k] == b'A' {
            acelp(&mut w, (samples / 256) as usize, 20);
            k += 1;
        } else {
            w.write_bits(10, 0).unwrap();
            if reset {
                w.write_bits(5, 3).unwrap();
                reset = false;
            } else {
                w.write_bits(7, 1).unwrap();
            }
            k += match row[k] {
                b'S' => 1,
                b'M' => 2,
                b'L' => 4,
                _ => unreachable!(),
            };
        }
    }
    w.write_bits(18, ZERO_PAIR).unwrap(); // LPC4
    if row[0] != b'L' {
        w.write_bits(11, (1 << 10) | ZERO_PAIR).unwrap();
    }
    if matches!(row[0], b'A' | b'S') {
        w.write_bits(2, 3).unwrap();
    }
    if matches!(row[2], b'A' | b'S') {
        w.write_bits(3, 0).unwrap();
    }
    let end = w.bits_written();
    (w.into_vec(), end)
}

#[test]
fn a_mixed_schedule_with_a_leading_fac_still_requires_the_previous_block() {
    let mono = &[0x31, 8, 0][..];
    let config = UsacConfig::decode_exact(mono).unwrap();
    let (pure, _) = checked(mono, &pitch_frame(&[0, 0, 0, 0]));
    assert!(pure.synthesis_history(&config).is_some());
    for (mode, row) in [(1, b"SAAA"), (7, b"SSSA"), (16, b"MMAA")] {
        let (bytes, _) = schedule(mode, row, 1024);
        let (frame, _) = checked(mono, &bytes);
        assert!(frame.syntax_history(&config).is_some());
        assert_eq!(frame.check_tools(FrameContext::new(&config)), Ok(()));
        assert_eq!(
            frame.synthesis_entry(&config),
            Ok(SynthesisEntry::Dependent)
        );
    }
}

#[test]
fn division_order_and_spans_cover_the_complete_table_94_code_space() {
    // Independent schedule in coding order. Each medium or long
    // transform occupies two or four divisions respectively.
    let rows = [
        "AAAA", "SAAA", "ASAA", "SSAA", "AASA", "SASA", "ASSA", "SSSA", "AAAS", "SAAS", "ASAS",
        "SSAS", "AASS", "SASS", "ASSS", "SSSS", "MMAA", "MMSA", "MMAS", "MMSS", "AAMM", "SAMM",
        "ASMM", "SSMM", "MMMM", "LLLL",
    ];
    for code in 0u8..32 {
        let bytes = 0xc01fu16 | (u16::from(code) << 6);
        let Some(row) = rows.get(usize::from(code)) else {
            let (_, tree) = rejected(MONO, &bytes.to_be_bytes());
            let field = tree.find_by_path("lpd_mode").unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(field.id, tree.diagnostics[0].node_id);
            assert!(tree.find_by_path("bpf_control_info").is_none());
            continue;
        };
        for (config, samples) in [(MONO, 1024), (&[0x18, 0x08, 0], 768)] {
            let (bytes, end) = schedule(code, row.as_bytes(), samples);
            let (frame, tree) = checked(config, &bytes);
            let data = lpd(&frame);
            assert_eq!(u8::from(data.lpd_mode), code);
            let modes = data.lpd_mode.divisions().map(|v| match v {
                Acelp => b'A',
                TcxShort => b'S',
                TcxMedium => b'M',
                TcxLong => b'L',
            });
            assert_eq!(modes.as_slice(), row.as_bytes());
            for (i, &mode) in modes.iter().enumerate() {
                let path = format!("acelp_prediction[{i}]");
                assert_eq!(tree.find_by_path(&path).is_some(), mode == b'A');
                if mode == b'A' {
                    // This cold fixture omits LPC0 and interpolates LPC1.
                    let missing = tree.find_by_path(&format!("{path}.lp_history_missing"));
                    assert_eq!(missing.is_some(), i < 2);
                    assert_eq!(
                        tree.find_by_path(&format!("{path}.lp_filter[0]")).is_some(),
                        i >= 2
                    );
                }
            }
            assert!(data.is_complete());
            let mut k = 0;
            for block in &data.blocks {
                let need = k == 0 || (modes[k - 1] == b'A') != (modes[k] == b'A');
                assert_eq!(
                    block.fac_data.as_ref().map(Vec::len),
                    need.then_some((samples / 64) as usize)
                );
                match &block.coding {
                    LpdCoding::Acelp(_) => {
                        assert_eq!(modes[k], b'A');
                        k += 1;
                    }
                    LpdCoding::Tcx { header, spectrum } => {
                        assert!(header.arith_reset_flag.is_none());
                        assert!(spectrum.pairs()[0].is_stop());
                        let n = match modes[k] {
                            b'S' => 1,
                            b'M' => 2,
                            b'L' => 4,
                            _ => panic!(),
                        };
                        assert_eq!(spectrum.lines(), samples as usize * n / 4);
                        k += n;
                    }
                }
            }
            assert_eq!(k, 4);
            assert_eq!(frame.tail().start, end);
            span(&tree, "lpd_mode", 5, 10);
            span(&tree, "core_mode_last", 11, 12);
            span(&tree, "fac_data[0].code_book_indices[0].qn", 13, 14);
        }
    }
}

#[test]
fn acelp_filters_use_cosine_midpoints_before_converting_to_lp() {
    use wire_codec::SyntaxValue;
    // libxaac 2fbadd5 interpolation_lsp_params, Q0 addresses 1 -> 0.
    // Four taps sampled at each midpoint on both core grids.
    let short = [
        [0.056821, 0.286608, 0.016064, 0.022274],
        [-0.188768, 0.155857, 0.003296, 0.027163],
        [-0.434355, 0.078304, -0.006925, 0.032053],
    ];
    let long = [
        [0.087519, 0.307372, 0.017870, 0.021662],
        [-0.096672, 0.197927, 0.007743, 0.025330],
        [-0.280863, 0.121319, -0.000748, 0.028997],
        [-0.465053, 0.071654, -0.008113, 0.032665],
    ];
    for (config, reference) in [
        (&[0x18, 0x08, 0][..], short.as_slice()),
        (MONO, long.as_slice()),
    ] {
        let mut w = MsbBitWriter::new();
        w.write_bits(13, 0x1800).unwrap();
        pitch_divisions(&mut w, &[0; 4][..reference.len()]);
        w.write_bits(18, ZERO_PAIR).unwrap(); // LPC4 address 0
        w.write_bits(19, (1 << 10) | ZERO_PAIR).unwrap(); // LPC0 address 1
        w.write_bits(11, (1 << 10) | ZERO_PAIR).unwrap(); // LPC2 relative to LPC4
        w.write_bits(20, (2 << 18) | ZERO_PAIR).unwrap(); // LPC1 address 0
        let mid = w.bits_written();
        w.write_bits(3, 0).unwrap(); // LPC3 relative to LPC2/LPC4
        let end = w.bits_written();
        let (frame, tree) = checked(config, &w.into_vec());
        let LpdTail::Complete { lpc_data, .. } = &lpd(&frame).tail else {
            panic!()
        };
        let filters = lpc_data.line_spectra(None);
        let line = |set| match filters.get(set) {
            LpcBoundary::Available(s) => s,
            _ => panic!("missing {set:?}"),
        };
        let clock = UsacConfig::decode_exact(config).unwrap().frame_length();
        let last = line(LpcSet::Lpc1);
        let prediction = line(LpcSet::Lpc0).acelp_filters(last, clock);
        assert_eq!(prediction.len(), reference.len());
        for (j, (lp, expected)) in prediction.zip(reference).enumerate() {
            assert_eq!(lp.coefficients()[0], 1.0);
            for (k, &want) in [1, 6, 11, 16].into_iter().zip(expected) {
                let actual = lp.coefficients()[k];
                assert!(
                    (actual - want).abs() < 0.0002,
                    "subframe {j} tap {k}: {actual}"
                );
                let path = format!("acelp_prediction[0].lp_filter[{j}].tap[{k}].lp_coefficient");
                span(&tree, &path, mid, mid);
                assert_eq!(
                    tree.find_by_path(&path).unwrap().value,
                    SyntaxValue::Float(actual)
                );
            }
        }
        let path = "acelp_prediction[3].lp_filter[0].tap[1].lp_coefficient";
        span(&tree, path, end, end);
        let SyntaxValue::Float(coefficient) = tree.find_by_path(path).unwrap().value else {
            panic!()
        };
        assert!((coefficient - last.lp_filter().coefficients()[1]).abs() < 1e-12);
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|n| n.name() == "lp_coefficient")
                .count(),
            4 * reference.len() * 17
        );
    }
}

#[test]
fn acelp_uses_each_codebook_width_and_the_core_clock() {
    // All codebook, filtering and gains bits are one, even across octets.
    let short = &[0x18, 0x08, 0x00][..];
    for (config, absolute) in [
        (MONO, &[true, false, true, false][..]),
        (short, &[true, false, false]),
    ] {
        for (code, width) in [20, 28, 36, 44, 52, 64].into_iter().enumerate() {
            let mut w = MsbBitWriter::new();
            w.write_bits(13, 0x1805 | ((code as u64) << 8)).unwrap();
            for _ in 0..4 {
                acelp(&mut w, absolute.len(), width as u32);
            }
            finish_acelp(&mut w, false, absolute.len());
            let end = w.bits_written();
            let bytes = w.into_vec();
            let (frame, tree) = checked(config, &bytes);
            let lp = lpd(&frame);
            assert_eq!(u8::from(lp.acelp_core_mode), code as u8);
            assert_eq!(lp.lpd_mode.divisions(), [Acelp; 4]);
            assert!(lp.bpf_control_info && lp.fac_data_present);
            assert_eq!(lp.core_mode_last, CoreMode::FrequencyDomain);
            let LpdCoding::Acelp(division) = &lp.blocks[0].coding else {
                panic!()
            };
            assert_eq!(u8::from(division.mean_energy), 3);
            assert_eq!(division.subframes.len(), absolute.len());
            let mut pos = 15;
            for (index, (&wide, sf)) in absolute.iter().zip(&division.subframes).enumerate() {
                let expected = if wide {
                    PitchIndex::Absolute(511)
                } else {
                    PitchIndex::Relative(63)
                };
                assert_eq!(sf.acb_index(), expected);
                assert!(sf.ltp_filtering_flag);
                assert_eq!(sf.icb_index.raw(), u64::MAX >> (64 - width));
                assert_eq!(u8::from(sf.gains), 127);
                pos += if wide { 10 } else { 7 };
                let start = pos;
                let field = format!("acelp_coding[0].subframe[{index}].icb_index");
                if width == 64 {
                    for track in 0..4 {
                        span(
                            &tree,
                            &format!("{field}.prefix[{track}].section"),
                            pos,
                            pos + 2,
                        );
                        pos += 2;
                    }
                }
                let ranks = [
                    [5, 5, 5, 5],
                    [9, 9, 5, 5],
                    [9, 9, 9, 9],
                    [13, 13, 9, 9],
                    [13, 13, 13, 13],
                    [14, 14, 14, 14],
                ];
                for (track, bits) in ranks[code].into_iter().enumerate() {
                    span(
                        &tree,
                        &format!("{field}.track[{track}].rank"),
                        pos,
                        pos + bits,
                    );
                    pos += bits;
                }
                assert_eq!(pos - start, width);
                assert_eq!(lp.acelp_core_mode.fixed_codebook_bits() as usize, width);
                assert_eq!(sf.icb_index.pulses().count(), [4, 6, 8, 10, 12, 16][code]);
                pos += 7;
            }
            assert_eq!(frame.tail().start, end);
            let LpdTail::Complete {
                transition: Some(t),
                ..
            } = &lp.tail
            else {
                panic!()
            };
            assert_eq!(t.fac_data.code_book_indices.len(), absolute.len() * 4);
            let (_, truncated) = rejected(config, &bytes[..(pos - 7) / 8]);
            let node = truncated.get(truncated.diagnostics[0].node_id).unwrap();
            assert_eq!(node.status, NodeStatus::Truncated);
            assert_eq!(node.span.end.to_wire_bits(), ((pos - 7) / 8 * 8) as u64);
            let complete = absolute.len() - 1;
            for (name, count) in [
                ("index_value", complete),
                ("pulse", complete * [4, 6, 8, 10, 12, 16][code]),
            ] {
                assert_eq!(
                    truncated.nodes.iter().filter(|n| n.name() == name).count(),
                    count
                );
            }
        }
    }
}

#[test]
fn acelp_signed_pulses_interleave_and_sum_on_each_track() {
    // Independent Table 40 words, cross-checked with FDK AAC and libxaac.
    // In the 44-bit word track zero carries +1,+1,-1 at position 0.
    // The 64-bit word starts with the four distinct section codes 00 01 10 11.
    // Repetitions in either list represent distinct unit contributions.
    type Word = (u32, u64, &'static [u8], &'static [u8]);
    let vectors: [Word; 6] = [
        (20, 0x7e49, &[0, 39], &[10, 61]),
        (28, 0x010c_7280, &[3, 8], &[4, 5, 18, 49]),
        (36, 0x07fc_29a2, &[0, 0, 6, 11, 18], &[43, 61, 61]),
        (44, 0x0800_2236_01b0, &[0, 0, 3, 33, 37, 53], &[0, 2, 2, 47]),
        (
            52,
            0x0008_0882_01fc_90f6,
            &[1, 8, 33, 33, 62],
            &[0, 3, 4, 50, 50, 59, 59],
        ),
        (
            64,
            0x1ba0_7984_4e52_750f,
            &[10, 25, 37, 37, 40, 48],
            &[3, 3, 23, 26, 32, 33, 38, 38, 44, 63],
        ),
    ];
    for (code, (width, raw, positive, negative)) in vectors.into_iter().enumerate() {
        let mut w = MsbBitWriter::new();
        w.write_bits(13, 0x1805 | ((code as u64) << 8)).unwrap();
        for _ in 0..4 {
            acelp_with_word(&mut w, 4, width, raw);
        }
        finish_acelp(&mut w, false, 4);
        let bytes = w.into_vec();
        let (frame, tree) = checked(MONO, &bytes);
        let LpdCoding::Acelp(division) = &lpd(&frame).blocks[0].coding else {
            panic!()
        };
        let index = division.subframes[0].icb_index;
        assert_eq!(index.raw(), raw);
        let mut samples = [0; 64];
        for (sign, positions) in [(1, positive), (-1, negative)] {
            let mut actual: Vec<_> = index
                .pulses()
                .filter(|p| p.amplitude() == sign)
                .map(|p| p.position())
                .collect();
            actual.sort_unstable();
            assert_eq!(actual, positions);
            for &pos in positions {
                samples[usize::from(pos)] += sign;
            }
        }
        assert_eq!(index.excitation(), samples);
        let field = "acelp_coding[0].subframe[0].icb_index";
        let value = |suffix: &str| {
            let node = tree.find_by_path(&format!("{field}.{suffix}")).unwrap();
            assert_eq!(node.span.start.to_wire_bits(), 25 + u64::from(width));
            assert_eq!(node.span.start, node.span.end);
            &node.value
        };
        use wire_codec::SyntaxValue::{Int, UInt};
        assert_eq!(value("index_value"), &UInt(raw));
        for (i, p) in index.pulses().enumerate() {
            assert_eq!(
                value(&format!("pulse[{i}].position")),
                &UInt(p.position().into())
            );
            assert_eq!(
                value(&format!("pulse[{i}].amplitude")),
                &Int(p.amplitude().into())
            );
        }
        if width == 64 {
            for (i, label) in [
                "All four pulses in one half",
                "One lower and three upper pulses",
                "Two pulses in each half",
                "Three lower and one upper pulse",
            ]
            .into_iter()
            .enumerate()
            {
                let node = tree
                    .find_by_path(&format!("{field}.prefix[{i}].section"))
                    .unwrap();
                assert_eq!(node.value, UInt(i as u64));
                assert_eq!(node.meaning.as_deref(), Some(label));
            }
            for (bytes_used, last) in [(4, "prefix[3].section"), (11, "track[3].rank")] {
                let (_, partial) = rejected(MONO, &bytes[..bytes_used]);
                let failure = partial.get(partial.diagnostics[0].node_id).unwrap();
                assert_eq!(failure.status, NodeStatus::Truncated);
                assert!(
                    partial
                        .node_path(failure.id)
                        .ends_with(&format!("{field}.{last}"))
                );
                assert_eq!(failure.span.end.to_wire_bits(), bytes_used as u64 * 8);
                assert!(
                    !partial
                        .nodes
                        .iter()
                        .any(|n| matches!(n.name(), "index_value" | "pulse"))
                );
            }
        }
    }
}

#[test]
fn acelp_four_pulses_in_one_half_select_either_quarter() {
    // Four 00 sections. Ranks 32, 0, 8192 and 8224 independently
    // select the half and the quarter occupied by the restricted pair.
    let mut w = MsbBitWriter::new();
    w.write_bits(13, 0x1d05).unwrap();
    for _ in 0..4 {
        acelp_with_word(&mut w, 4, 64, 0x0000_8000_0800_2020);
    }
    finish_acelp(&mut w, false, 4);
    let (frame, _) = checked(MONO, &w.into_vec());
    let LpdCoding::Acelp(division) = &lpd(&frame).blocks[0].coding else {
        panic!()
    };
    let mut expected = [0; 64];
    for (pos, amplitude) in [(0, 2), (1, 4), (16, 2), (34, 4), (35, 2), (51, 2)] {
        expected[pos] = amplitude;
    }
    assert_eq!(division.subframes[0].icb_index.excitation(), expected);
}

fn pitch_divisions(w: &mut MsbBitWriter, indices: &[u16]) {
    for _ in 0..4 {
        w.write_bits(2, 0).unwrap();
        for (i, &index) in indices.iter().enumerate() {
            let width = if i == 0 || (i == 2 && indices.len() == 4) {
                9
            } else {
                6
            };
            w.write_bits(width, u64::from(index)).unwrap();
            w.write_bits(28, 0).unwrap(); // filtering, fixed codebook and gains
        }
    }
}

fn pitch_channel(w: &mut MsbBitWriter, indices: &[u16]) {
    w.write_bits(11, 5).unwrap(); // previous FD, leading FAC
    pitch_divisions(w, indices);
    finish_acelp(w, false, indices.len());
}

fn pitch_frame(indices: &[u16]) -> Vec<u8> {
    let mut w = MsbBitWriter::new();
    w.write_bits(2, 3).unwrap();
    pitch_channel(&mut w, indices);
    w.into_vec()
}

#[test]
fn acelp_channels_and_pre_roll_follow_their_own_pitch_windows() {
    let left = &[375, 0, 376, 63];
    let right = &[0, 1, 511, 0];
    let lags = |lp: &LpdPrefix| {
        let LpdCoding::Acelp(div) = &lp.blocks[0].coding else {
            panic!()
        };
        div.subframes
            .iter()
            .map(|s| s.pitch_lag().unwrap().quarters())
            .collect::<Vec<_>>()
    };
    let mut pair = MsbBitWriter::new();
    pair.write_bits(3, 0b111).unwrap(); // independent CPE, two LPD channels
    pitch_channel(&mut pair, left);
    pitch_channel(&mut pair, right);
    let (frame, _) = checked(&[0xd1, 0x10, 0x20], &pair.into_vec());
    let CoreElement::Pair {
        first: ChannelPrefix::LinearPrediction(first),
        second: Some(SecondChannel::Separate(ChannelPrefix::LinearPrediction(second))),
    } = leading_core(&frame)
    else {
        panic!()
    };
    assert_eq!(lags(first), [511, 476, 512, 543]);
    assert_eq!(lags(second), [136, 137, 924, 864]);

    // Replace the 48 kHz layout with the same slots at 12.8 kHz.
    let mut child = MsbBitWriter::new();
    child.write_bits(3, 0b101).unwrap(); // independent, absent extension, LPD
    pitch_channel(&mut child, left);
    let child = child.into_vec();
    let mut outer = MsbBitWriter::new();
    outer.write_bits(3, 0b110).unwrap(); // independent, explicit length
    outer.write_bits(8, (8 + child.len()) as u64).unwrap();
    outer.write_bits(4, 5).unwrap();
    outer.write_bytes(&[0xd1, 0x08, 0xe6, 0, 0]).unwrap();
    outer.write_bits(4, 1).unwrap(); // no crossfade, one child
    outer.write_bits(16, child.len() as u64).unwrap();
    outer.write_bytes(&child).unwrap();
    outer.write_bits(12, 0x806).unwrap(); // LPD after ACELP, no FAC
    pitch_divisions(&mut outer, right);
    outer.write_bits(18, ZERO_PAIR).unwrap(); // LPC4
    outer.write_bits(11, (1 << 10) | ZERO_PAIR).unwrap(); // LPC2
    outer.write_bits(5, 0b11000).unwrap(); // LPC1 and LPC3
    let (frame, _) = checked(&[0x19, 0x08, 0xe6, 0, 0], &outer.into_vec());
    assert_eq!(
        lags(lpd(&pre_roll(&frame).access_units[0])),
        [511, 476, 512, 543]
    );
    assert_eq!(lags(lpd(&frame)), [136, 137, 924, 864]);
}

#[test]
fn pitch_references_are_local_to_the_adaptive_codebook() {
    let (_, tree) = checked(&[0xd1, 0x08, 0], &pitch_frame(&[375, 0, 376, 63]));
    for (field, expected) in [
        ("acb_index", true),
        ("pitch_lag_quarters", true),
        ("ltp_filtering_flag", true),
        ("icb_index", false),
        ("gains", false),
    ] {
        let node = tree
            .find_by_path(&format!("acelp_coding[0].subframe[0].{field}"))
            .unwrap();
        assert_eq!(
            node.semantics()
                .refs()
                .any(|r| r.clause == Some("7.14.5.1")),
            expected,
            "{field}"
        );
    }
}

#[test]
fn acelp_pitch_segments_and_reference_windows_use_quarter_samples() {
    // Explicit 6 kHz core, then the two indexed 12.8 kHz clocks and 24 kHz.
    let low = &[0xf8, 0, 0xbb, 0x81, 0x08, 0][..];
    let standard = &[0xd1, 0x08, 0];
    let short = &[0xd0, 0x08, 0];
    let high = &[0x31, 0x08, 0];
    // The rate changes the two segment boundaries. Index 511 at 6 kHz
    // is still in the quarter-sample segment. The relative window clips.
    for (cfg, indices, expected) in [
        (low, &[511, 63, 0, 63][..], &[575, 495, 64, 127][..]),
        (standard, &[375, 0, 376, 63], &[511, 476, 512, 543]),
        (standard, &[439, 63, 440, 0], &[638, 667, 640, 608]),
        (standard, &[0, 1, 511, 0], &[136, 137, 924, 864]),
        (high, &[200, 0, 511, 63], &[520, 488, 1644, 1647]),
        // 54.75 -> 61 -> 48.5. Re-centering on 61 would give 55.5.
        (short, &[83, 60, 10], &[219, 244, 194]),
    ] {
        let bytes = pitch_frame(indices);
        let (frame, tree) = checked(cfg, &bytes);
        let mut pos = 13;
        for (k, block) in lpd(&frame).blocks.iter().enumerate() {
            let LpdCoding::Acelp(division) = &block.coding else {
                panic!()
            };
            pos += 2;
            assert_eq!(division.subframes.len(), expected.len());
            for (i, (sf, &quarters)) in division.subframes.iter().zip(expected).enumerate() {
                let lag = sf.pitch_lag().unwrap();
                assert_eq!(lag.quarters(), quarters);
                assert_eq!(lag.whole_samples(), quarters / 4);
                assert_eq!(u16::from(lag.fraction()), quarters % 4);
                let path = format!("acelp_coding[{k}].subframe[{i}]");
                let width = if matches!(sf.acb_index(), PitchIndex::Absolute(_)) {
                    9
                } else {
                    6
                };
                span(&tree, &format!("{path}.acb_index"), pos, pos + width);
                pos += width;
                let derived = tree
                    .find_by_path(&format!("{path}.pitch_lag_quarters"))
                    .unwrap();
                assert_eq!(derived.span.start.to_wire_bits(), pos as u64);
                assert_eq!(derived.span.start, derived.span.end);
                assert_eq!(
                    derived.value,
                    wire_codec::SyntaxValue::UInt(quarters.into())
                );
                pos += 28;
            }
        }
    }
}

#[test]
fn acelp_joint_gains_use_the_division_energy_and_sharpened_pulses() {
    // Independent libxaac vectors. The zero 20-bit word represents
    // positive pulses at 0, 1, 2, 3. A half sample rounds down, 3/4 up.
    let cases = [
        (0, 18, 0.012445, 0.215546, 6.515362),
        (1, 30, 0.028326, 0.965442, 116.17823),
        (50, 42, 0.638918, 4.863197, 2329.8096),
        (127, 54, 1.296012, 9.684225, 18469.854),
    ];
    let mut w = MsbBitWriter::new();
    w.write_bits(13, 0x1805).unwrap(); // previous FD, leading FAC
    for (i, &(gain, ..)) in cases.iter().enumerate() {
        w.write_bits(2, i as u64).unwrap();
        for (width, pitch) in [(9, 2), (6, 3), (9, 3), (6, 2)] {
            w.write_bits(width, pitch).unwrap();
            w.write_bits(21, 0).unwrap(); // filtering and fixed codebook
            w.write_bits(7, u64::from(gain)).unwrap();
        }
    }
    finish_acelp(&mut w, false, 4);
    let bytes = w.into_vec();
    let cfg = &[0xd1, 0x08, 0];
    let (frame, tree) = checked(cfg, &bytes);
    let mut pos = 13;
    for (i, (idx, db, pitch, correction, expected)) in cases.into_iter().enumerate() {
        let LpdCoding::Acelp(a) = &lpd(&frame).blocks[i].coding else {
            panic!()
        };
        let path = format!("acelp_coding[{i}]");
        assert_eq!(u8::from(a.mean_energy), i as u8);
        assert_eq!(a.mean_energy.db(), db);
        span(&tree, &format!("{path}.mean_energy"), pos, pos + 2);
        pos += 2;
        let computed = |name: &str, at, value| {
            let field = format!("{path}.{name}");
            span(&tree, &field, at, at);
            assert_eq!(tree.find_by_path(&field).unwrap().value, value);
        };
        computed(
            "mean_energy_db",
            pos,
            wire_codec::SyntaxValue::UInt(db.into()),
        );
        for (j, sf) in a.subframes.iter().enumerate() {
            assert_eq!(u8::from(sf.gains), idx);
            assert_eq!(sf.gains.pitch_gain(), pitch);
            assert_eq!(sf.gains.correction(), correction);
            let x = sf.innovation(a.mean_energy).unwrap();
            assert!((x.gain() / expected - 1.0).abs() < 0.000002);
            assert_eq!(&x.samples()[..5], &[1.0, 0.7, 0.7, 0.7, -0.3]);
            let delay = [34, 35, 35, 34][j];
            assert_eq!(x.samples()[delay - 1], 0.0);
            assert_eq!(x.samples()[delay], 0.85);
            assert!((x.samples()[delay + 4] + 0.255).abs() < 1e-6);
            pos += if j % 2 == 0 { 9 } else { 6 };
            pos += 21;
            span(&tree, &format!("{path}.subframe[{j}].gains"), pos, pos + 7);
            pos += 7;
            for (key, value) in [
                ("pitch_gain", pitch),
                ("innovation_correction", correction),
                ("innovation_gain", x.gain()),
            ] {
                computed(
                    &format!("subframe[{j}].{key}"),
                    pos,
                    wire_codec::SyntaxValue::Float(value.into()),
                );
            }
        }
    }
    // The first pulse vector is complete, but only 3 of 7 gain bits fit.
    let (_, partial) = rejected(cfg, &bytes[..6]);
    let error = partial.get(partial.diagnostics[0].node_id).unwrap();
    assert_eq!(
        (error.name(), error.status),
        ("gains", NodeStatus::Truncated)
    );
    assert_eq!(error.span.start.to_wire_bits(), 45);
    assert_eq!(error.span.end.to_wire_bits(), 48);
    assert!(partial.find_by_path("index_value").is_some());
    for name in [
        "pitch_gain",
        "innovation_correction",
        "innovation_gain",
        "innovation_gain_unavailable",
    ] {
        assert!(partial.find_by_path(name).is_none(), "{name}");
    }
}

#[test]
fn truncated_acelp_energy_does_not_assign_a_decibel_value() {
    // Absent pre-roll followed by two LPD channels. The first mean
    // energy starts at bit 15, leaving only one of its two bits.
    let (_, tree) = rejected(ROLL, &[0xb0, 0x0b]);
    let error = tree.get(tree.diagnostics[0].node_id).unwrap();
    assert_eq!(
        (error.name(), error.status),
        ("mean_energy", NodeStatus::Truncated)
    );
    assert_eq!(error.span.start.to_wire_bits(), 15);
    assert_eq!(error.span.end.to_wire_bits(), 16);
    assert!(tree.find_by_path("mean_energy_db").is_none());
    assert!(tree.find_by_path("subframe[0]").is_none());
}

#[test]
fn acelp_short_pitch_feeds_back_earlier_sharpened_samples() {
    let cfg = &[0xf8, 0, 0xbb, 0x81, 0x08, 0]; // 6 kHz core
    let (frame, _) = checked(cfg, &pitch_frame(&[0; 4]));
    let LpdCoding::Acelp(a) = &lpd(&frame).blocks[0].coding else {
        panic!()
    };
    let x = a.subframes[0].innovation(a.mean_energy).unwrap();
    for (i, amplitude) in [1.0, 0.85, 0.7225, 0.614125].into_iter().enumerate() {
        assert!((x.samples()[16 * i] - amplitude).abs() < 1e-6);
    }
    assert!((x.gain() - 5.283221).abs() < 1e-5);
}

#[test]
fn acelp_pitch_truncation_and_unavailable_clock_preserve_wire_evidence() {
    let bytes = pitch_frame(&[375, 1, 376, 63]);
    let cfg = &[0xd1, 0x08, 0];
    for (len, complete) in [(2, 0), (7, 1)] {
        let (_, partial) = rejected(cfg, &bytes[..len]);
        let error = partial.get(partial.diagnostics[0].node_id).unwrap();
        assert_eq!(error.name(), "acb_index");
        assert_eq!(error.status, NodeStatus::Truncated);
        assert_eq!(error.span.end.to_wire_bits(), len as u64 * 8);
        assert_eq!(
            partial
                .nodes
                .iter()
                .filter(|n| n.name() == "pitch_lag_quarters")
                .count(),
            complete
        );
    }
    let (frame, tree) = checked(MONO, &bytes); // 48 kHz core
    let LpdCoding::Acelp(division) = &lpd(&frame).blocks[0].coding else {
        panic!()
    };
    assert_eq!(division.subframes[0].acb_index(), PitchIndex::Absolute(375));
    assert_eq!(division.subframes[1].acb_index(), PitchIndex::Relative(1));
    assert!(division.subframes.iter().all(|sf| sf.pitch_lag().is_none()));
    assert!(
        division
            .subframes
            .iter()
            .all(|sf| sf.innovation(division.mean_energy).is_none())
    );
    for (name, count) in [
        ("mean_energy_db", 4),
        ("pitch_gain", 16),
        ("innovation_correction", 16),
        ("innovation_gain_unavailable", 16),
        ("innovation_gain", 0),
    ] {
        assert_eq!(
            tree.nodes.iter().filter(|n| n.name() == name).count(),
            count,
            "{name}"
        );
    }
    assert_eq!(
        tree.nodes
            .iter()
            .filter(|n| n.name() == "pitch_lag_unavailable")
            .count(),
        16
    );
    assert!(!tree.nodes.iter().any(|n| n.name() == "pitch_lag_quarters"));
}

fn finish_acelp(w: &mut MsbBitWriter, short: bool, count: usize) {
    w.write_bits(18, ZERO_PAIR).unwrap(); // LPC4
    for _ in 0..2 {
        w.write_bits(11, (1 << 10) | ZERO_PAIR).unwrap();
    } // LPC0 and LPC2
    w.write_bits(5, 0b11000).unwrap(); // interpolation and unary zeros
    w.write_bit(short);
    w.write_bits(7, 69).unwrap();
    w.write_bits((count * if short { 2 } else { 4 }) as u32, 0)
        .unwrap();
}

pub(super) fn acelp_blocks(w: &mut MsbBitWriter) {
    for _ in 0..4 {
        acelp(w, 4, 20);
    }
}

pub(super) fn acelp_after_fd(short: bool) -> Vec<u8> {
    let mut w = MsbBitWriter::new();
    w.write_bits(13, 0x805).unwrap();
    acelp_blocks(&mut w);
    finish_acelp(&mut w, short, 4);
    w.into_vec()
}

#[test]
fn independent_tcx_omits_the_reset_signal() {
    for (bytes, reset, stop) in [
        (&[0xd6, 0x53, 0x82, 0x30, 0x0f, 0xd8][..], None, 46),
        (&[0x56, 0x53, 0x83, 0x18, 0x07, 0xec], Some(true), 47),
        (&[0x56, 0x53, 0x82, 0x66], Some(false), 24),
    ] {
        let (frame, tree) = checked(MONO, bytes);
        let header = lpd(&frame);
        assert_eq!(header.acelp_core_mode, AcelpCoreMode::Bits36);
        assert_eq!(header.lpd_mode.divisions(), [TcxLong; 4]);
        let tcx = match (&header.blocks[..], &header.tail) {
            ([], LpdTail::NeedsPreviousWindow { header, .. }) => {
                assert_eq!(reset, Some(false));
                assert!(tree.find_by_path("previous_window_missing").is_some());
                assert!(tree.find_by_path("lpc_data").is_none());
                header
            }
            (
                [
                    LpdBlock {
                        coding: LpdCoding::Tcx { header, .. },
                        ..
                    },
                ],
                LpdTail::Complete { .. },
            ) => header,
            _ => panic!(),
        };
        assert_eq!(
            *tcx,
            TcxHeader {
                noise_factor: 3,
                global_gain: 65,
                arith_reset_flag: reset
            }
        );
        span(&tree, "tcx_coding[0].noise_factor", 13, 16);
        span(&tree, "tcx_coding[0].global_gain", 16, 23);
        assert_eq!(
            tree.find_by_path("arith_reset_flag").is_some(),
            reset.is_some()
        );
        assert_eq!(frame.tail(), stop..bytes.len() * 8);
    }
    // A dependent frame can't borrow its first arithmetic bit from the next AU.
    let (_, tree) = rejected(MONO, &[0x56, 0x53, 0x83]);
    assert_eq!(
        tree.get(tree.diagnostics[0].node_id).unwrap().status,
        NodeStatus::Truncated
    );
}

#[test]
fn nonconforming_modes_and_invalid_transitions_fail_at_their_field() {
    for (bytes, path) in [
        ([0xf0, 0x1f], "acelp_core_mode"),
        ([0xf8, 0x1f], "acelp_core_mode"),
        ([0xd6, 0x4f], "fac_data_present"),
    ] {
        let (err, tree) = rejected(MONO, &bytes);
        assert!(matches!(err, AACCodecError::InvalidSyntax(_)));
        let field = tree.find_by_path(path).unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, field.id);
        assert!(tree.find_by_path("coded_data").is_none());
    }
}

#[test]
fn a_leading_lpd_fac_requires_an_adjacent_transform_for_its_gain() {
    let mono = &[0x31, 8, 0][..];
    let config = UsacConfig::decode_exact(mono).unwrap();
    let (speech, _) = checked(mono, &pitch_frame(&[0, 0, 0, 0]));
    let (bytes, _) = schedule(0, b"AAAA", 1024);
    let (frame, _) = after(mono, &speech, &bytes);
    assert!(matches!(
        frame.check_tools(FrameContext::new(&config).with_previous(&speech)),
        Err(SynthesisLimit::Unsupported {
            bit: 1,
            tool: UnsupportedTool::Fac
        })
    ));
    let (tcx, _) = checked(mono, TCX);
    let (frame, _) = after(mono, &tcx, &bytes);
    assert_eq!(
        frame.check_tools(FrameContext::new(&config).with_previous(&tcx)),
        Ok(())
    );
}

#[test]
fn a_leading_fac_is_visible_before_a_dependent_tcx_spectrum() {
    let mono = &[0x31, 8, 0][..];
    let config = UsacConfig::decode_exact(mono).unwrap();
    // Keep the coded tail. Ending at the reset flag itself is truncation.
    let (frame, tree) = checked(mono, &[0x46, 0x58, 0, 0, 0, 0x18, 0x07, 0xec]);
    let prefix = lpd(&frame);
    assert!(prefix.blocks.is_empty());
    assert!(
        matches!(&prefix.tail, LpdTail::NeedsPreviousWindow { fac_data: Some(v), .. } if v.len() == 16)
    );
    span(&tree, "fac_data[0].code_book_indices[0].qn", 13, 14);
    assert_eq!(
        frame.synthesis_entry(&config),
        Ok(SynthesisEntry::Dependent)
    );
}

#[test]
fn a_previous_tcx_cannot_signal_a_leading_fac_before_another_tcx() {
    let (tcx, _) = checked(MONO, TCX);
    let (bytes, _) = schedule(25, b"LLLL", 1024);
    let tree = rejected_after(MONO, &tcx, &bytes);
    let node = tree.find_by_path("fac_data_present").unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.id, tree.diagnostics[0].node_id);
    assert!(tree.find_by_path("fac_data[0]").is_none());

    // Transitions in both directions can carry a leading FAC vector.
    let (acelp, _) = schedule(0, b"AAAA", 1024);
    let (middle, _) = after(MONO, &tcx, &acelp);
    let (last, _) = after(MONO, &middle, &bytes);
    for frame in [middle, last] {
        assert_eq!(lpd(&frame).blocks[0].fac_data.as_ref().unwrap().len(), 16);
    }
}

#[test]
fn only_the_first_transform_signals_reset_after_an_acelp_prefix() {
    let (frame, _) = schedule(14, b"ASSS", 1024);
    let mut w = MsbBitWriter::new();
    // First transition, one ACELP block, second transition and TCX header.
    let reset = 13 + 16 + (2 + 2 * (9 + 6 + 2 * (1 + 20 + 7))) + 16 + 10;
    for i in 0..frame.len() * 8 {
        if i == reset {
            w.write_bit(true);
        }
        w.write_bit(i != 0 && (frame[i / 8] & (0x80 >> (i % 8))) != 0);
    }
    let mut bytes = w.into_vec();
    let (full, tree) = checked(MONO, &bytes);
    assert!(lpd(&full).is_complete());
    span(&tree, "tcx_coding[1].arith_reset_flag", reset, reset + 1);
    assert!(
        tree.find_by_path("tcx_coding[2].arith_reset_flag")
            .is_none()
    );
    bytes[reset / 8] &= !(0x80 >> (reset % 8));
    let (cold, tree) = checked(MONO, &bytes);
    let prefix = lpd(&cold);
    assert_eq!(prefix.blocks.len(), 1);
    assert!(
        matches!(&prefix.tail,LpdTail::NeedsPreviousWindow{fac_data:Some(v),..} if v.len()==16)
    );
    assert!(tree.find_by_path("tcx_coding[1].arith_data").is_none());
    assert_eq!(cold.tail().start, reset + 1);
}
