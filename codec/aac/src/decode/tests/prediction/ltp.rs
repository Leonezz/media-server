//! ISO/IEC 14496-3 Tables 4.6 and 4.55. Hand-packed long-window controls.
use super::*;

const MONO_LTP: &[u8] = &[0x01, 0x68, 0x00, 0xff, 0xff, 0xc0, 0x23, 0x80];
const SHARED: &[u8] = &[
    0x21, 0x00, 0x77, 0xe9, 0x3c, 0x10, 0xae, 0xd0, 0x02, 0x2b, 0x80, 0x23, 0x80,
];

fn controls(ch: &ChannelEvidence) -> &LongTermPrediction {
    let Prediction::LongTerm(Some(p)) = &ch.prediction else {
        panic!("expected LTP control data");
    };
    p
}

fn check(inspector: &RawInspector, data: &'static [u8]) -> RawDataBlock {
    let bytes = Bytes::from_static(data);
    let plain = parse(inspector, bytes.clone()).unwrap();
    let report = inspector.inspect(bytes);
    check_tree(&report.tree, data.len());
    let block = report.parsed.unwrap();
    assert_eq!(plain.channels, block.channels);
    block
}

#[test]
fn shared_window_signals_each_channel_before_the_stereo_mask() {
    let inspector = reader(&[0x21, 0x90]);
    let block = check(&inspector, SHARED);
    let report = inspector.inspect(Bytes::from_static(SHARED));
    let (left, right) = (controls(&block.channels[0]), controls(&block.channels[1]));
    assert_eq!((left.ltp_lag.samples(), left.ltp_coef.index()), (1012, 4));
    assert_eq!((right.ltp_lag.samples(), right.ltp_coef.index()), (1544, 2));
    assert_eq!(left.ltp_long_used, [true]);
    assert_eq!(right.ltp_long_used, [true]);
    for (path, start, width, value) in [
        (
            "ltp_channel[0].ltp_data_present",
            19,
            1,
            SyntaxValue::Bool(true),
        ),
        (
            "ltp_channel[0].ltp_data.ltp_lag",
            20,
            11,
            SyntaxValue::UInt(1012),
        ),
        (
            "ltp_channel[0].ltp_data.ltp_coef",
            31,
            3,
            SyntaxValue::UInt(4),
        ),
        (
            "ltp_channel[0].ltp_data.band[0].ltp_long_used",
            34,
            1,
            SyntaxValue::Bool(true),
        ),
        (
            "ltp_channel[1].ltp_data_present",
            35,
            1,
            SyntaxValue::Bool(true),
        ),
        (
            "ltp_channel[1].ltp_data.ltp_lag",
            36,
            11,
            SyntaxValue::UInt(1544),
        ),
        (
            "ltp_channel[1].ltp_data.ltp_coef",
            47,
            3,
            SyntaxValue::UInt(2),
        ),
        (
            "ltp_channel[1].ltp_data.band[0].ltp_long_used",
            50,
            1,
            SyntaxValue::Bool(true),
        ),
        ("ms_mask[0].ms_used", 53, 1, SyntaxValue::Bool(true)),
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
}

#[test]
fn absent_window_and_disabled_channel_do_not_consume_a_payload() {
    let pair = reader(&[0x21, 0x90]);
    let off_left = check(
        &pair,
        &[
            0x21, 0x00, 0x6b, 0xf4, 0x5a, 0xd0, 0x02, 0x2b, 0x80, 0x23, 0x80,
        ],
    );
    assert_eq!(off_left.channels[0].prediction, Prediction::LongTerm(None));
    assert_eq!(controls(&off_left.channels[1]).ltp_lag.samples(), 1012);
    let off_right = check(
        &pair,
        &[
            0x21, 0x00, 0x7f, 0x55, 0xa2, 0xd0, 0x02, 0x2b, 0x80, 0x23, 0x80,
        ],
    );
    assert_eq!(controls(&off_right.channels[0]).ltp_lag.samples(), 1962);
    assert_eq!(off_right.channels[1].prediction, Prediction::LongTerm(None));
    let individual = check(
        &pair,
        &[
            0x20, 0xb4, 0x00, 0x40, 0x11, 0x5c, 0x00, 0xef, 0xd1, 0x40, 0x23, 0x80,
        ],
    );
    assert_eq!(individual.channels[0].prediction, Prediction::Absent);
    assert_eq!(controls(&individual.channels[1]).ltp_coef.index(), 2);
    let both = check(
        &pair,
        &[
            0x20, 0xb4, 0x00, 0x77, 0xe9, 0x20, 0x11, 0x5c, 0x00, 0xf8, 0x21, 0x40, 0x23, 0x80,
        ],
    );
    assert_eq!(controls(&both.channels[0]).ltp_lag.samples(), 1012);
    assert_eq!(controls(&both.channels[1]).ltp_lag.samples(), 1544);
    let mono = reader(&[0x21, 0x88]);
    assert_eq!(
        check(&mono, &[0x01, 0x68, 0x00, 0xc0, 0x11, 0xc0]).channels[0].prediction,
        Prediction::LongTerm(None)
    );
    for bytes in [eight_short_windows(), Bytes::from_static(SINGLE)] {
        let report = mono.inspect(bytes);
        assert_eq!(
            report.parsed.unwrap().channels[0].prediction,
            Prediction::Absent
        );
        assert!(report.tree.find_by_path("ltp_data_present").is_none());
    }
}

#[test]
fn every_gain_and_lag_endpoint_keep_the_band_mask_within_forty_flags() {
    for layout in [0x88, 0x8c] {
        let inspector = reader(&[0x21, layout]);
        assert!(!inspector.needs_ordered_replay());
        for (data, lag, gain, mask) in [
            (MONO_LTP, 2047, 7, true),
            (
                &[0x01, 0x68, 0x00, 0xe0, 0x00, 0x00, 0x23, 0x80],
                0,
                0,
                false,
            ),
            (
                &[0x01, 0x68, 0x40, 0xe7, 0xd2, 0xc4, 0x21, 0x0e],
                500,
                5,
                true,
            ),
            (
                &[0x01, 0x68, 0xc0, 0xfc, 0x52, 0xc0, 0x23, 0x80],
                1812,
                5,
                true,
            ),
        ] {
            let block = check(&inspector, data);
            let p = controls(&block.channels[0]);
            assert_eq!((p.ltp_lag.samples(), p.ltp_coef.index()), (lag, gain));
            assert_eq!(p.ltp_long_used, [mask]);
        }
        for gain in 0..8 {
            let mut b = MsbBitWriter::new();
            put(&mut b, 7, 0); // SCE 0
            put(&mut b, 8, 180);
            put(&mut b, 10, 0); // ONLY_LONG, no coded bands
            put(&mut b, 2, 3);
            put(&mut b, 11, 1512);
            put(&mut b, 3, gain);
            put(&mut b, 3, 0);
            let data = finish(b);
            let block = parse(&inspector, data.clone()).unwrap();
            let p = controls(&block.channels[0]);
            assert_eq!(u64::from(p.ltp_coef.index()), gain);
            assert!(p.ltp_long_used.is_empty());
            let report = inspector.inspect(data.clone());
            check_tree(&report.tree, data.len());
            assert_eq!(report.parsed.unwrap().channels, block.channels);
        }
        let high = check(
            &inspector,
            &[
                0x01, 0x68, 0x18, 0xfa, 0xde, 0x40, 0x00, 0x00, 0x00, 0x00, 0x87, 0xe4, 0x38,
            ],
        );
        assert_eq!(high.channels[0].max_sfb, 49);
        let flags = &controls(&high.channels[0]).ltp_long_used;
        assert_eq!(flags.len(), 40);
        assert!(flags[0] && flags[39] && flags[1..39].iter().all(|b| !b));
    }
}

#[test]
fn truncation_in_either_lag_retains_the_exact_consumed_prefix() {
    let mut inspector = reader(&[0x21, 0x90]);
    for len in 0..SHARED.len() {
        let data = Bytes::from_static(&SHARED[..len]);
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
        if let Some((path, bit)) = match len {
            3 => Some(("ltp_channel[0].ltp_data.ltp_lag", 20)),
            5 => Some(("ltp_channel[1].ltp_data.ltp_lag", 36)),
            _ => None,
        } {
            let field = report.tree.find_by_path(path).unwrap();
            assert_eq!(field.span.start.to_wire_bits(), bit);
            assert_eq!(field.status, NodeStatus::Truncated);
        }
    }
    inspector.advance(Bytes::from_static(SHARED)).unwrap();
}

#[test]
fn dependent_coupling_is_forbidden_even_without_a_prediction_mask() {
    let inspector = reader(&[0x21, 0x88]);
    // ID_CCE, tag 0, ind_sw_cce_flag = 0. Rejection precedes the target count.
    let bytes = Bytes::from_static(&[0x40]);
    let report = inspector.inspect(bytes.clone());
    for error in [
        parse(&inspector, bytes).unwrap_err(),
        report.parsed.unwrap_err(),
    ] {
        assert!(matches!(
            error,
            DecodeError::Invalid {
                field: "ind_sw_cce_flag",
                bit: 7,
                value: 0
            }
        ));
    }
    let field = report.tree.find_by_path("ind_sw_cce_flag").unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.start.to_wire_bits(), 7);
    assert_eq!(report.tree.diagnostics[0].span, field.span);
}

fn ltp(config: u8) -> Decoder {
    Decoder::try_new(&AudioSpecificConfig::parse(&[0x21, config]).unwrap()).unwrap()
}

fn predict(lag: u16, gain: u8) -> Bytes {
    let mut b = MsbBitWriter::new();
    put(&mut b, 7, 0);
    put(&mut b, 8, 180);
    put(&mut b, 10, 1); // ONLY_LONG, sine, one band
    put(&mut b, 2, 3); // prediction and ltp_data present
    put(&mut b, 11, lag.into());
    put(&mut b, 3, gain.into());
    put(&mut b, 1, 1);
    put(&mut b, 4, 0);
    put(&mut b, 5, 1);
    put(&mut b, 3, 0);
    finish(b)
}

#[test]
fn lags_address_complete_samples_then_the_window_tail_and_silence() {
    // Independent direct cosine sum for the four lines of band zero.
    // Three blocks also exercise the part of an 11-bit delay above 2*960.
    for (config, n) in [(0x88, 1024), (0x8c, 960)] {
        let mut d = ltp(config);
        let gains = [
            0.570829, 0.696616, 0.813004, 0.911304, 0.984900, 1.067894, 1.194601, 1.369533,
        ];
        for (index, lag) in [0, 1, 959, 1024, 1377, 1919, 1920, 2047]
            .into_iter()
            .enumerate()
        {
            d.reset();
            let mut reference = Vec::new();
            for i in 0..3 {
                let frame = d.decode(Bytes::from_static(SINGLE)).unwrap();
                reference.extend_from_slice(&frame.pcm);
                if i == 2 {
                    reference.extend_from_slice(&frame.channels[0].windowed[n..]);
                    reference.resize(5 * n, 0.);
                }
            }
            let frame = d.decode(predict(lag, index as u8)).unwrap();
            let ch = &frame.channels[0];
            assert_eq!(frame.profile, OutputProfile::Ltp);
            let start = 3 * n - usize::from(lag);
            let samples = &reference[start..start + 2 * n];
            for (line, &actual) in ch.spectrum[..4].iter().enumerate() {
                let mut sum = 0.;
                for (i, &sample) in samples.iter().enumerate() {
                    let t = (i as f64 + 0.5) / n as f64;
                    let window = (PI * 0.5 * t).sin();
                    let cosine = (PI * (t + 0.5) * (line as f64 + 0.5)).cos();
                    sum += f64::from(sample) * window * cosine;
                }
                let expected = 2. * 32768. * gains[index] * sum;
                assert!(
                    (f64::from(actual) - expected).abs() < 0.25,
                    "n {n}, lag {lag}, line {line}: {actual} vs {expected}"
                );
            }
            assert!(ch.spectrum[4..].iter().all(|&v| v == 0.));
        }
    }
}

#[test]
fn an_independent_right_window_uses_its_own_presence_bit_and_history() {
    let train = Bytes::from_static(&[0x21, 0x00, 0x45, 0xa0, 0x84, 0x21, 0x5c, 0x21, 0x08, 0x70]);
    let paired = |data: &'static [u8]| {
        let mut d = ltp(0x90);
        d.preroll(train.clone(), 100).unwrap();
        d.preroll(train.clone(), 99).unwrap();
        d.decode(Bytes::from_static(data)).unwrap()
    };
    // The same right-only prediction with two independent headers and a
    // shared header. The left ICS does not signal any prediction data.
    let right_only = &[
        0x20, 0xb4, 0x00, 0x40, 0x11, 0x5c, 0x00, 0xef, 0xd1, 0x40, 0x23, 0x80,
    ];
    let separate = paired(right_only);
    let mut damaged = ltp(0x90);
    damaged.reset_after_loss();
    assert!(matches!(
        damaged.decode_pcm(Bytes::from_static(right_only)),
        Err(DecodeError::MissingLtp {
            owner: PredictionSource::Output(1),
            lag: 1012
        })
    ));
    let shared = paired(&[
        0x21, 0x00, 0x6b, 0xf4, 0x52, 0xd0, 0x02, 0x2b, 0x80, 0x23, 0x80,
    ]);
    assert_eq!(separate.pcm, shared.pcm);
    assert!(separate.channels[0].spectrum.iter().all(|&v| v == 0.));
    assert!(separate.channels[1].spectrum[0].abs() > 1.);
    // Decode the right signal in isolation at its own global gain, 174.
    let mut mono = ltp(0x88);
    let right = &[0x01, 0x5c, 0x00, 0x84, 0x21, 0x0e];
    for _ in 0..2 {
        mono.decode_pcm(Bytes::from_static(right)).unwrap();
    }
    let out = mono.decode(predict(1012, 2)).unwrap();
    assert_eq!(separate.channels[1].spectrum, out.channels[0].spectrum);
    assert!(separate.pcm.iter().skip(1).step_by(2).eq(&out.pcm));
}

#[test]
fn loss_rebuilds_the_overlap_before_complete_history_and_respects_unused_flags() {
    let train = Bytes::from_static(SINGLE);
    let mut d = ltp(0x88);
    d.reset_after_loss();
    assert!(matches!(
        d.decode_pcm(train.clone()),
        Err(DecodeError::MissingOverlap)
    ));
    d.preroll(predict(0, 0), 5).unwrap();
    assert!(matches!(
        d.decode_pcm(train.clone()),
        Err(DecodeError::MissingOverlap)
    ));
    d.preroll(train.clone(), 4).unwrap();
    assert!(matches!(
        d.decode_pcm(predict(1, 0)),
        Err(DecodeError::MissingLtp {
            owner: PredictionSource::Output(0),
            lag: 1
        })
    ));
    d.preroll(train.clone(), 3).unwrap();
    assert!(matches!(
        d.decode_pcm(predict(1025, 0)),
        Err(DecodeError::MissingLtp { lag: 1025, .. })
    ));
    d.preroll(train, 2).unwrap();
    assert!(d.decode_pcm(predict(2047, 7)).is_ok());
    for (on, off) in [
        (
            &[0x01, 0x68, 0x00, 0xff, 0xff, 0x80, 0x23, 0x80][..],
            &[0x01, 0x68, 0x00, 0x80, 0x23, 0x80][..],
        ),
        (
            &[0x01, 0x68, 0x00, 0xff, 0xff, 0xf4, 0x2d, 0x01, 0xc0][..],
            &[0x01, 0x68, 0x00, 0xb4, 0x2d, 0x01, 0xc0][..],
        ),
    ] {
        let play = |raw: &'static [u8]| {
            let mut d = ltp(0x8c);
            d.reset_after_loss();
            d.preroll(Bytes::from_static(SINGLE), 1).unwrap();
            d.decode_pcm(Bytes::from_static(raw)).unwrap()
        };
        assert_eq!(play(on), play(off));
    }
}

#[test]
fn predicted_spectrum_follows_tns_and_both_window_shapes() {
    // Final PCM values independently decoded by FFmpeg. The first run
    // crosses from KBD to sine. The second crosses a short-window block.
    // The last carries two non-zero reflection coefficients.
    let kbd: &[u8] = &[0x01, 0x68, 0x20, 0x84, 0x21, 0x0e];
    let runs: &[&[(&[u8], f32)]] = &[
        &[
            (kbd, -0.022080125),
            (kbd, -0.022086602),
            (
                &[0x01, 0x68, 0x00, 0xef, 0x66, 0x40, 0x23, 0x80],
                -0.023045942,
            ),
            (
                &[0x01, 0x68, 0x20, 0xfa, 0x21, 0x44, 0x21, 0x0e],
                -0.041717187,
            ),
        ],
        &[
            (SINGLE, -0.022080125),
            (
                &[0x01, 0x68, 0x40, 0xe7, 0xd2, 0xc4, 0x21, 0x0e],
                -0.045413245,
            ),
            (&[0x01, 0x68, 0x81, 0xfc, 0x70], 0.),
            (
                &[0x01, 0x68, 0xc0, 0xfc, 0x52, 0xc0, 0x23, 0x80],
                -0.03968629,
            ),
        ],
        &[
            (SINGLE, -0.022080125),
            (SINGLE, -0.022097087),
            (
                &[0x01, 0x68, 0x00, 0xf0, 0x01, 0xc0, 0x2a, 0xc4, 0x41, 0xee],
                -0.020138666,
            ),
            (
                &[0x01, 0x68, 0x00, 0xf4, 0xd5, 0x40, 0x2a, 0xc4, 0x41, 0xee],
                -0.017016277,
            ),
        ],
    ];
    for run in runs {
        let mut decoder = ltp(0x88).with_initial_sine_window();
        for &(data, expected) in *run {
            let out = decoder.decode_pcm(Bytes::copy_from_slice(data)).unwrap();
            assert!((out[1023] - expected).abs() < 1e-7);
        }
    }
}

// Silent SCE 0 plus independent CCE 0 at unity gain. Both then
// request the same estimate, which only the CCE should produce.
const TRAIN_CCE: &[u8] = &[
    0x01, 0x68, 0x00, 0x80, 0x21, 0x04, 0x00, 0x2d, 0x00, 0x10, 0x84, 0x21, 0xc0,
];
const BOTH_LTP: &[u8] = &[
    0x01, 0x68, 0x00, 0xf0, 0x01, 0xc0, 0x21, 0x04, 0x00, 0x2d, 0x00, 0x1e, 0x00, 0x38, 0x04, 0x70,
];

#[test]
fn the_independent_coupling_mix_does_not_feed_the_output_predictor() {
    let train = Bytes::from_static(TRAIN_CCE);
    let both = Bytes::from_static(BOTH_LTP);
    let mut mixed = ltp(0x88);
    let mut mono = ltp(0x88);
    for _ in 0..2 {
        assert_eq!(
            mixed.decode_pcm(train.clone()).unwrap(),
            mono.decode_pcm(Bytes::from_static(SINGLE)).unwrap()
        );
    }
    let decoded = mixed.decode_inspected(both.clone()).unwrap();
    check_tree(decoded.tree.as_ref().unwrap(), both.len());
    let reference = mono.decode(predict(1024, 3)).unwrap();
    assert!(decoded.channels[0].spectrum.iter().all(|&v| v == 0.));
    assert!(reference.channels[0].spectrum[0].abs() > 1.);
    assert_eq!(
        decoded.coupling[0].source.spectrum,
        reference.channels[0].spectrum
    );
    assert_eq!(decoded.pcm, reference.pcm);
    mixed.reset_after_loss();
    assert!(matches!(
        mixed.decode_pcm(both),
        Err(DecodeError::MissingLtp {
            owner: PredictionSource::Coupling(0),
            lag: 1024
        })
    ));
}

#[test]
fn an_optional_cce_resumes_its_own_signal_and_overlap_after_absence() {
    let train = Bytes::from_static(TRAIN_CCE);
    let both = Bytes::from_static(BOTH_LTP);
    let absent = Bytes::from_static(&[0x01, 0x68, 0x00, 0x80, 0x23, 0x80]);
    for after_loss in [false, true] {
        let mut mixed = ltp(0x88);
        let mut mono = ltp(0x88);
        if after_loss {
            mixed.reset_after_loss();
            mono.reset_after_loss();
            mixed.preroll(absent.clone(), 7).unwrap();
            assert!(matches!(
                mixed.decode_pcm(both.clone()),
                Err(DecodeError::MissingLtp {
                    owner: PredictionSource::Coupling(0),
                    lag: 1024
                })
            ));
        }
        for distance in (1..=3).rev() {
            mixed.preroll(train.clone(), distance + 3).unwrap();
            mono.preroll(Bytes::from_static(SINGLE), distance).unwrap();
        }
        for _ in 0..3 {
            let block = mixed.decode(absent.clone()).unwrap();
            assert!(block.coupling.is_empty());
            assert!(block.pcm.iter().all(|&v| v == 0.));
        }
        let expected = mono.decode(predict(1024, 3)).unwrap();
        let resumed = mixed.decode(both.clone()).unwrap();
        let cc = &resumed.coupling[0].source;
        assert_eq!(cc.overlap, expected.channels[0].overlap);
        assert_eq!(cc.spectrum, expected.channels[0].spectrum);
        assert_eq!(resumed.pcm, expected.pcm);
        mixed.decode_pcm(absent.clone()).unwrap();
        assert_eq!(
            mixed.decode_pcm(train.clone()).unwrap(),
            mono.decode_pcm(Bytes::from_static(SINGLE)).unwrap()
        );
    }
}

#[test]
fn alternating_coupling_tags_never_share_overlap_or_estimates() {
    let mut mixed = ltp(0x88);
    let mut high = ltp(0x88);
    let mut low = ltp(0x88);
    // CCE 15 has gain 156 instead of 180. The output SCE is silent.
    let train_low = Bytes::from_static(&[
        0x01, 0x68, 0x00, 0x80, 0x21, 0x7c, 0x00, 0x27, 0x00, 0x10, 0x84, 0x21, 0xc0,
    ]);
    let predict_low = Bytes::from_static(&[
        0x01, 0x68, 0x00, 0xf0, 0x01, 0xc0, 0x21, 0x7c, 0x00, 0x2d, 0x00, 0x1e, 0x00, 0x38, 0x04,
        0x70,
    ]);
    for _ in 0..2 {
        assert_eq!(
            mixed.decode_pcm(Bytes::from_static(TRAIN_CCE)).unwrap(),
            high.decode_pcm(Bytes::from_static(SINGLE)).unwrap()
        );
        assert_eq!(
            mixed.decode_pcm(train_low.clone()).unwrap(),
            low.decode_pcm(Bytes::from_static(&[0x01, 0x38, 0, 0x84, 0x21, 0x0e]))
                .unwrap()
        );
    }
    for _ in 0..3 {
        for (decoder, data) in [
            (&mut high, Bytes::from_static(BOTH_LTP)),
            (&mut low, predict_low.clone()),
        ] {
            let expected = decoder.decode_pcm(predict(1024, 3)).unwrap();
            assert_eq!(mixed.decode_pcm(data).unwrap(), expected);
            assert_eq!(mixed.coupling_history.len(), 2);
        }
    }
    mixed.reset();
    assert!(
        mixed
            .decode_pcm(predict_low)
            .unwrap()
            .iter()
            .all(|&s| s == 0.)
    );
}
