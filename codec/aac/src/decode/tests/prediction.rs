//! ISO/IEC 14496-3 §4.6.6. Raw controls, spectral prediction and seek recovery.
mod ltp;

use super::*;

// SCE, gain 100, three zero bands. Reset group 30 and transmit 1,0,1.
// CPE shares two prediction flags 1,0 followed immediately by M/S mask 0,1.
const MONO: &[u8] = &[0x00, 0xc8, 0x01, 0xfe, 0xa0, 0x31, 0xc0];
const PAIR: &[u8] = &[0x21, 0x00, 0xa9, 0x59, 0x00, 0x41, 0xa4, 0x04, 0x38];

fn reader(header: &[u8]) -> RawInspector {
    RawInspector::try_new(&AudioSpecificConfig::parse(header).unwrap()).unwrap()
}

fn parse(inspector: &RawInspector, data: Bytes) -> Result<RawDataBlock, DecodeError> {
    let mut source = ByteReader::from_bytes(data);
    let block = RawDataBlock::decode_wire_with(&mut source, inspector)?;
    assert_eq!(source.remaining(), 0);
    Ok(block)
}

#[test]
fn controls_are_indexed_and_the_shared_header_consumes_only_one_mask() {
    let mono = reader(&[0x09, 0x88]);
    let data = Bytes::from_static(MONO);
    let plain = parse(&mono, data.clone()).unwrap();
    let report = mono.inspect(data);
    check_tree(&report.tree, MONO.len());
    let traced = report.parsed.unwrap();
    assert_eq!(plain.channels, traced.channels);
    let predictor = traced.channels[0].prediction.main().unwrap();
    assert_eq!(predictor.prediction_used, [true, false, true]);
    assert_eq!(predictor.predictor_reset_group_number.unwrap().number(), 30);
    for (path, start, width, value) in [
        (
            "ics_info.predictor_data_present",
            25,
            1,
            SyntaxValue::Bool(true),
        ),
        (
            "predictor_data.predictor_reset",
            26,
            1,
            SyntaxValue::Bool(true),
        ),
        (
            "predictor_data.predictor_reset_group_number",
            27,
            5,
            SyntaxValue::UInt(30),
        ),
        (
            "predictor_data.band[0].prediction_used",
            32,
            1,
            SyntaxValue::Bool(true),
        ),
        (
            "predictor_data.band[1].prediction_used",
            33,
            1,
            SyntaxValue::Bool(false),
        ),
        (
            "predictor_data.band[2].prediction_used",
            34,
            1,
            SyntaxValue::Bool(true),
        ),
        ("section[0].sect_cb", 35, 4, SyntaxValue::UInt(0)),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(node.value, value);
        assert_eq!(node.span.start.to_wire_bits(), start as u64);
        assert_eq!(node.span.wire_bits(), width as u64);
        for bit in start..start + width {
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_total_bits(0, bit)),
                BitHit::Node(node.id)
            );
        }
    }
    let pair = reader(&[0x09, 0x90]);
    let data = Bytes::from_static(PAIR);
    let report = pair.inspect(data.clone());
    check_tree(&report.tree, PAIR.len());
    let traced = report.parsed.unwrap();
    assert_eq!(parse(&pair, data).unwrap().channels, traced.channels);
    assert_eq!(traced.channels.len(), 2);
    for ch in traced.channels {
        let prediction = ch.prediction.main().unwrap();
        assert_eq!(prediction.predictor_reset_group_number, None);
        assert_eq!(prediction.prediction_used, [true, false]);
        assert!(!ch.bands[0].ms_used && ch.bands[1].ms_used);
    }
    assert_eq!(
        report
            .tree
            .find_by_path("ms_mask_present")
            .unwrap()
            .span
            .start
            .to_wire_bits(),
        22
    );
}

#[test]
fn frequency_limits_bound_the_mask_independently_of_transform_size() {
    for (index, limit) in [33, 33, 38, 40, 40, 40, 41, 41, 37, 37, 37, 34, 34]
        .into_iter()
        .enumerate()
    {
        for size in [0, 4] {
            let asc = [
                0x08 | (index as u8 >> 1),
                ((index as u8 & 1) << 7) | 8 | size,
            ];
            let inspector = reader(&asc);
            let mut b = MsbBitWriter::new();
            put(&mut b, 7, 0);
            put(&mut b, 8, 100);
            put(&mut b, 4, 0);
            put(&mut b, 6, limit + 1);
            put(&mut b, 2, 0b10);
            put(&mut b, limit as u32, 1);
            put(&mut b, 4, 0);
            put(&mut b, 5, 31);
            put(&mut b, 5, limit + 1 - 31);
            put(&mut b, 3, 0);
            let data = finish(b);
            let report = inspector.inspect(data.clone());
            check_tree(&report.tree, data.len());
            let block = report.parsed.unwrap();
            assert_eq!(block.channels, parse(&inspector, data).unwrap().channels);
            let usage = &block.channels[0].prediction.main().unwrap().prediction_used;
            assert_eq!(usage.len(), limit as usize);
            assert_eq!(usage.iter().position(|v| *v), Some(usage.len() - 1));
            assert_eq!(
                report
                    .tree
                    .find_by_path("section[0].sect_cb")
                    .unwrap()
                    .span
                    .start
                    .to_wire_bits(),
                27 + limit
            );
        }
    }
}

#[test]
fn forbidden_groups_and_truncation_match_the_ordinary_reader_and_preserve_the_prefix() {
    let mut inspector = reader(&[0x09, 0x88]);
    for value in 0..=31 {
        let mut data = MONO.to_vec();
        data[3] = 0xe0 | value;
        let data = Bytes::from(data);
        let report = inspector.inspect(data.clone());
        let plain = inspector.advance(data);
        if (1..=30).contains(&value) {
            plain.unwrap();
            assert_eq!(
                report.parsed.unwrap().channels[0]
                    .prediction
                    .main()
                    .unwrap()
                    .predictor_reset_group_number
                    .unwrap()
                    .number(),
                value
            );
        } else {
            let field = "predictor_reset_group_number";
            for e in [plain.unwrap_err(), report.parsed.unwrap_err()] {
                assert!(
                    matches!(e, DecodeError::Invalid { field: name, value: code, bit: 27 } if field == name && code == i64::from(value))
                );
            }
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.start.to_wire_bits(), 27);
            assert_eq!(node.span.end.to_wire_bits(), 32);
            assert!(!report.tree.diagnostics.is_empty());
        }
    }
    for len in 0..MONO.len() {
        let data = Bytes::from_static(&MONO[..len]);
        let report = inspector.inspect(data.clone());
        let err = inspector.advance(data).unwrap_err();
        assert!(matches!(
            err,
            DecodeError::Wire(WireCodecError::UnexpectedEof { .. })
        ));
        assert_eq!(err.to_string(), report.parsed.unwrap_err().to_string());
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated && n.span.end == BitPos::from_byte(len))
        );
        if len == 4 {
            let node = report.tree.find_by_path("band[0].prediction_used").unwrap();
            assert_eq!(node.span.start.to_wire_bits(), 32);
            assert_eq!(node.status, NodeStatus::Truncated);
        }
    }
    inspector.advance(Bytes::from_static(MONO)).unwrap();
}

#[test]
fn short_windows_and_other_profiles_do_not_consume_a_main_mask() {
    let asc = AudioSpecificConfig::parse(&[0x09, 0x88]).unwrap();
    let inspector = RawInspector::try_new(&asc).unwrap();
    assert!(!inspector.needs_ordered_replay());
    assert!(
        Decoder::try_new(&asc)
            .unwrap()
            .config()
            .needs_ordered_replay()
    );
    for data in [eight_short_windows(), Bytes::from_static(SINGLE)] {
        let report = inspector.inspect(data.clone());
        check_tree(&report.tree, data.len());
        assert_eq!(
            report.parsed.unwrap().channels[0].prediction,
            Prediction::Absent
        );
        assert!(report.tree.find_by_path("predictor_data").is_none());
    }
    let lc = reader(&[0x11, 0x88]).inspect(Bytes::from_static(MONO));
    assert!(matches!(
        lc.parsed,
        Err(DecodeError::Invalid {
            field: "predictor_data_present",
            bit: 25,
            ..
        })
    ));
    assert!(lc.tree.find_by_path("predictor_data").is_none());
    let ssr = AudioSpecificConfig::parse(&[0x19, 0x88]).unwrap();
    assert!(matches!(
        RawInspector::try_new(&ssr),
        Err(AacCoreConfigError::Profile)
    ));
    let ltp = AudioSpecificConfig::parse(&[0x21, 0x88]).unwrap();
    assert!(RawInspector::try_new(&ltp).is_ok());
    let core = AacCoreConfig::try_from(&ltp).unwrap();
    assert!(core.is_ltp());
    assert!(core.needs_ordered_replay());
}

#[test]
fn a_prediction_core_cannot_be_silently_upgraded_by_a_fill_element() {
    for extension in [ExtensionType::Sbr, ExtensionType::SbrCrc] {
        let mut b = MsbBitWriter::new();
        put(&mut b, 7, 0);
        put(&mut b, 8, 100);
        put(&mut b, 11, 0);
        put(&mut b, 3, 0);
        put(&mut b, 3, 6);
        put(&mut b, 4, 1);
        put(&mut b, 4, extension as u64);
        put(&mut b, 4, 0);
        let data = finish(b);
        for (aot, rejected) in [(0x09, "SBR on AAC Main"), (0x21, "SBR on AAC LTP")] {
            let inspector = reader(&[aot, 0x88]);
            let report = inspector.inspect(data.clone());
            for err in [
                report.parsed.unwrap_err(),
                parse(&inspector, data.clone()).unwrap_err(),
            ] {
                assert!(matches!(
                    err,
                    DecodeError::Unsupported {
                        tool,
                        bit: 36
                    } if tool == rejected
                ));
            }
            let node = report.tree.find_by_path("extension_type").unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.start.to_wire_bits(), 36);
        }
    }
    // Explicitly absent SBR is common in MP4 and does not alter the grammar.
    let asc = AudioSpecificConfig::parse(&[0x09, 0x88, 0x56, 0xe5, 0]).unwrap();
    assert!(RawInspector::try_new(&asc).is_ok());
    for header in [
        &[0x2b, 0x09, 0x84, 0x00][..],   // hierarchical SBR
        &[0xeb, 0x09, 0x84, 0x00],       // hierarchical PS
        &[0x09, 0x88, 0x56, 0xe5, 0x80], // sync extension with SBR
        &[0x21, 0x88, 0x56, 0xe5, 0x80], // AAC LTP with SBR
    ] {
        let asc = AudioSpecificConfig::parse(header).unwrap();
        assert!(matches!(
            RawInspector::try_new(&asc),
            Err(AacCoreConfigError::Profile)
        ));
    }
}

#[test]
fn independent_transition_windows_keep_their_own_controls_even_without_coded_bands() {
    let pair = reader(&[0x09, 0x90]);
    for (id, sequence) in [
        (1, WindowSequence::LongStart),
        (3, WindowSequence::LongStop),
    ] {
        let mut b = MsbBitWriter::new();
        put(&mut b, 8, 0x20); // CPE, tag 0, common_window = 0
        for group in [1, 27] {
            put(&mut b, 8, 100);
            put(&mut b, 4, id << 1);
            put(&mut b, 6, 0);
            put(&mut b, 2, 0b11);
            put(&mut b, 5, group);
            put(&mut b, 3, 0);
        }
        let data = finish(b);
        let report = pair.inspect(data.clone());
        check_tree(&report.tree, data.len());
        let block = report.parsed.unwrap();
        assert_eq!(parse(&pair, data).unwrap().channels, block.channels);
        assert_eq!(block.channels.len(), 2);
        for (c, group, start) in [(&block.channels[0], 1, 28), (&block.channels[1], 27, 56)] {
            assert_eq!(c.window_sequence, sequence);
            let p = c.prediction.main().unwrap();
            assert!(p.prediction_used.is_empty());
            assert_eq!(p.predictor_reset_group_number.unwrap().number(), group);
            let BitHit::Node(node) = report.tree.node_at_bit(BitPos::from_total_bits(0, start))
            else {
                panic!()
            };
            let field = report.tree.get(node).unwrap();
            assert_eq!(field.span.wire_bits(), 5);
            assert_eq!(field.value, SyntaxValue::UInt(u64::from(group)));
        }
    }
}

#[test]
fn tns_order_depends_on_profile_but_predictive_cores_share_the_lc_band_limit() {
    // One filter spans all 49 bands. Tables 4.156 and 4.157 of
    // ISO/IEC 14496-3:2009 limit it to line swb_offset[40].
    for (aot, max) in [(0x09, 20), (0x11, 12), (0x21, 12)] {
        let inspector = reader(&[aot, 0x88]);
        for order in [12, 13, 20, 21] {
            let mut b = MsbBitWriter::new();
            put(&mut b, 7, 0);
            put(&mut b, 8, 100);
            put(&mut b, 4, 0);
            put(&mut b, 6, 49);
            put(&mut b, 1, 0);
            put(&mut b, 4, 0);
            put(&mut b, 5, 31);
            put(&mut b, 5, 18);
            put(&mut b, 2, 0b01); // no pulse, TNS present
            put(&mut b, 3, 0b010); // one filter, 3-bit resolution
            put(&mut b, 6, 49);
            put(&mut b, 5, order);
            put(&mut b, 2, 0);
            for _ in 0..order {
                put(&mut b, 3, 0);
            }
            put(&mut b, 1, 0);
            let data = finish(b);
            let report = inspector.inspect(data.clone());
            let field = report.tree.find_by_path("filter[0].order").unwrap();
            assert_eq!(field.span.start.to_wire_bits(), 51);
            assert_eq!(field.span.wire_bits(), 5);
            assert_eq!(field.value, SyntaxValue::UInt(order));
            let plain = parse(&inspector, data.clone());
            if order > max {
                for e in [plain.unwrap_err(), report.parsed.unwrap_err()] {
                    assert!(
                        matches!(e, DecodeError::Invalid { field: "order", bit: 51, value } if value == order as i64)
                    );
                }
                assert_eq!(field.status, NodeStatus::Invalid);
                assert_eq!(report.tree.diagnostics[0].span, field.span);
                continue;
            }
            check_tree(&report.tree, data.len());
            let traced = report.parsed.unwrap();
            assert_eq!(plain.unwrap().channels, traced.channels);
            let filter = &traced.channels[0].tns_filters[0];
            assert_eq!(filter.coefficients.len(), order as usize);
            assert_eq!(filter.lines, 0..672);
            assert_eq!(
                report
                    .tree
                    .find_by_path("filter[0].end_line")
                    .unwrap()
                    .value,
                SyntaxValue::UInt(672)
            );
        }
    }
}

// A single zero-codebook band with prediction enabled. The reset versions
// also predict this block, then reset line 0 or 1 respectively.
pub(super) const PREDICT: &[u8] = &[0x01, 0x68, 0x00, 0xd0, 0x08, 0xe0];
const RESET: &[u8] = &[0x01, 0x68, 0x00, 0xe1, 0x80, 0x47];

fn decoder() -> Decoder {
    Decoder::try_new(&AudioSpecificConfig::parse(&[0x09, 0x88]).unwrap()).unwrap()
}

#[test]
fn unpredicted_blocks_train_both_stages_and_resets_follow_reconstruction() {
    let mut d = decoder();
    let other = &[0x01, 0x68, 0x00, 0xe2, 0x80, 0x47][..];
    // Hand-coded line 0. Final samples from FFmpeg float output, checked
    // against FAAD2 after its one-block priming delay.
    for (bytes, coefficient, sample) in [
        (SINGLE, 1048576., -0.022080125),
        (SINGLE, 1048576., -0.022097087),
        (PREDICT, 647168., -0.013644539),
        (PREDICT, 442368., -0.009325521),
        (RESET, 311296., -0.006562193),
        (PREDICT, 0., -0.00000503537),
        (PREDICT, 0., 0.),
        (SINGLE, 1048576., -0.022080125),
        (SINGLE, 1048576., -0.022097087),
        (other, 647168., -0.013644539),
        (PREDICT, 442368., -0.009325521),
    ] {
        let frame = d.decode_inspected(Bytes::from_static(bytes)).unwrap();
        assert_eq!(frame.profile, OutputProfile::Main);
        assert_eq!(frame.channels[0].spectrum[0], coefficient);
        assert!((frame.pcm[1023] - sample).abs() < 1e-7);
    }
    d.reset();
    assert_eq!(
        d.decode_pcm(Bytes::from_static(PREDICT)).unwrap(),
        vec![0.; 1024]
    );
}

#[test]
fn all_lines_adapt_above_max_sfb_and_frequency_prediction_precedes_tns() {
    // max_sfb = 0 still makes a zero-input update on every long-window line.
    let empty = Bytes::from_static(&[0x00, 0xc8, 0x00, 0x07]);
    let mut d = decoder();
    for _ in 0..2 {
        d.preroll(Bytes::from_static(SINGLE), 50).unwrap();
    }
    d.preroll(empty, 1).unwrap();
    let frame = d.decode(Bytes::from_static(PREDICT)).unwrap();
    assert_eq!(frame.channels[0].spectrum[0], -346112.);
    assert!((frame.pcm[1023] - 0.0072881663).abs() < 1e-7);

    // SINGLE with a 20th-order filter over the first band. The filtered
    // coefficients must not enter the next frame's predictor registers.
    let tns = Bytes::from_static(&[
        0x01, 0x68, 0, 0x84, 0x25, 0x63, 0x40, 0xf0, 0, 0, 0, 0, 0, 0, 0x10, 0xe0,
    ]);
    d.reset();
    for _ in 0..2 {
        d.decode_pcm(Bytes::from_static(SINGLE)).unwrap();
    }
    let filtered = d.decode(tns).unwrap();
    assert_eq!(filtered.channels[0].tns_filters[0].coefficients.len(), 20);
    assert!((filtered.pcm[1023] + 0.014242121).abs() < 1e-7);
    let frame = d.decode(Bytes::from_static(PREDICT)).unwrap();
    assert_eq!(&frame.channels[0].spectrum[..4], &[851968., 0., 0., 0.]);
    assert!((frame.pcm[1023] + 0.017951).abs() < 1e-7);
}

#[test]
fn missing_estimates_and_incomplete_overlap_recover_independently() {
    let mut d = decoder();
    let coded = Bytes::from_static(SINGLE);
    let target = Bytes::from_static(PREDICT);
    d.reset_after_loss();
    assert!(matches!(
        d.decode_pcm(coded.clone()),
        Err(DecodeError::MissingOverlap)
    ));
    for group in 1..=4 {
        let mut block = RESET.to_vec();
        block[3] = 0xe0 | group;
        assert!(matches!(d.decode_complete_pcm(target.clone()),
            Err(DecodeError::MissingPrediction { owner: PredictionSource::Output(0), line }) if line == usize::from(group-1)));
        d.preroll(Bytes::from(block), usize::from(6 - group))
            .unwrap();
    }
    assert!(matches!(
        d.decode(target.clone()),
        Err(DecodeError::MissingOverlap)
    ));
    d.preroll(coded.clone(), 1).unwrap();
    assert_eq!(
        d.decode(target.clone()).unwrap().channels[0].spectrum[0],
        0.
    );

    // A short window initializes every line. PNS resets just the coded
    // band even with prediction_used set. Its realization cannot train it.
    let pns = Bytes::from_static(&[0x01, 0x68, 0, 0xdd, 0x0c, 0, 0x70]);
    for reset in [eight_short_windows(), pns] {
        for gap in [false, true] {
            d.reset();
            d.decode_pcm(coded.clone()).unwrap();
            d.decode_pcm(coded.clone()).unwrap();
            if gap {
                d.reset_after_loss()
            }
            d.preroll(reset.clone(), 1).unwrap();
            let frame = d.decode(target.clone()).unwrap();
            assert_eq!(&frame.channels[0].spectrum[..4], &[0.; 4]);
            assert_eq!(d.decode_pcm(target.clone()).unwrap(), vec![0.; 1024]);
        }
    }
}

#[test]
fn intensity_uses_the_predicted_left_value_and_trains_the_right_predictor() {
    // One CPE band, INTENSITY_HCB at unity gain. Only a per-band M/S bit
    // inverts the phase (§4.6.8.2). The all-bands selector does not.
    let all = &[0x21, 0x00, 0x55, 0xa0, 0x84, 0x21, 0x69, 0xe1, 0x0e][..];
    let invert = &[0x21, 0x00, 0x4e, 0xd0, 0x42, 0x10, 0xb4, 0xf0, 0x87][..];
    let predict_all = &[0x21, 0x00, 0x6d, 0x68, 0x01, 0x16, 0x9e, 0x10, 0xe0][..];
    let predict_invert = &[0x21, 0x00, 0x6b, 0xb4, 0x00, 0x8b, 0x4f, 0x08, 0x70][..];
    let independent = Bytes::from_static(&[0x21, 0x00, 0x69, 0x68, 0x01, 0x16, 0x80, 0x11, 0xc0]);
    for (train, predict, sign) in [(all, predict_all, 1.), (invert, predict_invert, -1.)] {
        let asc = AudioSpecificConfig::parse(&[0x09, 0x90]).unwrap();
        let mut d = Decoder::try_new(&asc).unwrap();
        for _ in 0..2 {
            d.decode_pcm(Bytes::from_static(train)).unwrap();
        }
        let stereo = d.decode(Bytes::from_static(predict)).unwrap();
        assert_eq!(stereo.channels[1].bands[0].stereo, StereoBand::Intensity);
        assert_eq!(stereo.channels[0].spectrum[0], 647168.);
        assert_eq!(stereo.channels[1].spectrum[0], sign * 647168.);
        let next = d.decode(independent.clone()).unwrap();
        assert_eq!(next.channels[0].spectrum[0], 442368.);
        assert_eq!(next.channels[1].spectrum[0], sign * 442368.);
    }
}

#[test]
fn a_missing_left_estimate_invalidates_the_right_intensity_history() {
    let asc = AudioSpecificConfig::parse(&[0x09, 0x90]).unwrap();
    // An independent right short window resets its predictor. The
    // left side has a long window and no reset after the discontinuity.
    let short = Bytes::from_static(&[0x20, 0xb4, 0, 0x40, 0x11, 0x68, 0x81, 0xfc, 0x70]);
    let stop = Bytes::from_static(&[0x20, 0xb4, 0, 0x40, 0x11, 0x68, 0xc0, 0x80, 0x23, 0x80]);
    let intensity = Bytes::from_static(&[0x21, 0, 0x6d, 0x68, 0x01, 0x16, 0x9e, 0x10, 0xe0]);
    let right = Bytes::from_static(&[0x20, 0xb4, 0, 0x40, 0x11, 0x68, 0, 0xd0, 0x08, 0xe0]);
    let mut d = Decoder::try_new(&asc).unwrap();
    d.reset_after_loss();
    d.preroll(short, 4).unwrap();
    d.preroll(stop, 3).unwrap();
    d.decode_pcm(right.clone()).unwrap();
    d.preroll(intensity, 2).unwrap();
    // Restore the overlap without resetting any predictors.
    let long = Bytes::from_static(&[0x20, 0xb4, 0, 0x40, 0x11, 0x68, 0, 0x80, 0x23, 0x80]);
    d.preroll(long, 1).unwrap();
    assert!(matches!(
        d.decode_pcm(right),
        Err(DecodeError::MissingPrediction {
            owner: PredictionSource::Output(1),
            line: 0
        })
    ));
}
