use super::*;
use crate::adts::AdtsHeader;

// Hand-assembled CPEs and CCEs per Tables 4.5 and 4.8. In every case the
// destination is silent and the coupling source carries only MDCT line 40.
// PCM constants are independently decoded FFmpeg f32le samples.
const SURROUND: &[u8] = &[
    // A protected 5.1 ADTS frame. Polynomial long division over the header,
    // PCE, SCE, two CPEs, LFE and CCE yields 0x8844.
    0xff, 0xf0, 0x4c, 0x00, 0x06, 0x1f, 0xfc, 0x88, 0x44, 0xa0, 0x99, 0x00, 0xa0, 0x40, 0x21, 0x10,
    0x00, 0x00, 0x00, 0xc8, 0x00, 0x01, 0x03, 0x20, 0x00, 0x0c, 0x80, 0x00, 0x11, 0x32, 0x00, 0x00,
    0xc8, 0x00, 0x03, 0x06, 0x40, 0x00, 0x10, 0x04, 0x3b, 0xbc, 0x02, 0xc0, 0xa1, 0x08, 0x41, 0x9c,
];

fn programmed(bytes: &[u8]) -> Decoder {
    let header = AdtsHeader::parse(SURROUND).unwrap();
    let asc = header
        .audio_specific_config_with_pce(bytes)
        .unwrap()
        .unwrap();
    Decoder::try_new(&AudioSpecificConfig::parse(&asc).unwrap()).unwrap()
}

#[test]
fn auxiliary_channel_reaches_only_the_signalled_pair_in_a_surround_program() {
    let bytes = Bytes::from_static(SURROUND);
    let mut decoder = Decoder::tracking_windows(programmed(&bytes[9..]).config());
    let report = decoder.inspect_adts(bytes.clone());
    assert_eq!(report.parsed.unwrap().crc_check, Some(0x8844));
    check_tree(&report.tree, bytes.len());
    let gain = report
        .tree
        .find_by_path("gain_list[1].common_gain_element")
        .unwrap();
    assert_eq!(gain.span.start, BitPos::new(47, 0));
    assert_eq!(gain.span.wire_bits(), 3);
    assert_eq!(gain.value, SyntaxValue::UInt(4));
    assert_eq!(
        report.tree.node_at_bit(gain.span.start),
        BitHit::Node(gain.id)
    );
    let rendered = decoder.decode_adts(bytes.clone()).unwrap().remove(0).frame;
    assert_eq!(rendered.channels.len(), 6);
    assert_eq!(rendered.coupling.len(), 1);
    let cce = &rendered.coupling[0];
    assert_eq!(cce.bits, 234..307);
    assert_eq!(cce.source.bits, 256..303);
    assert_eq!(cce.source.element, "CCE");
    assert_eq!(cce.point, CouplingPoint::AfterTns);
    assert_eq!(cce.targets.len(), 2);
    assert_eq!(cce.targets[0].selection_bits, 245..252);
    assert_eq!(cce.targets[0].channels, [0]);
    assert_eq!(cce.targets[0].bits, 303..303);
    assert_eq!(cce.targets[0].gains, [1.]);
    assert_eq!(cce.targets[1].channels, [1]);
    assert_eq!(cce.targets[1].bits, 303..307);
    assert_eq!(cce.targets[1].gains, [2.]);
    for (index, ch) in rendered.channels.iter().enumerate() {
        let inputs = &ch.windows[0].current;
        assert_eq!(
            inputs.contains(&WindowInput {
                inputs_back: 0,
                bits: 256..303
            }),
            index < 2
        );
        assert_eq!(
            inputs.contains(&WindowInput {
                inputs_back: 0,
                bits: 303..307
            }),
            index == 1
        );
    }
    assert_eq!(cce.source.quantized[40], 1);
    assert_eq!(cce.source.spectrum[40], 2f32.powi(22));
    assert_eq!(rendered.channels[1].spectrum[40], 2f32.powi(23));
    for samples in rendered.pcm.as_chunks::<6>().0 {
        assert_eq!(samples[1], 2. * samples[0]);
        assert_eq!(&samples[2..], &[0.; 4]);
    }
    assert!((rendered.pcm[6 * 123] + 0.021468453).abs() < 1e-7);
    let second = decoder.decode_adts_pcm(bytes).unwrap();
    assert!((second[6 * (1101 - 1024)] - 0.095645905).abs() < 1e-7);
}

#[test]
fn filter_coupling_order_changes_pcm_and_independent_sources_have_their_own_overlap() {
    // A first-order TNS filter on each target spans lines 0..48.
    let before = [
        0xa0, 0x98, 0x80, 0x00, 0x44, 0x00, 0x00, 0x20, 0x64, 0x02, 0xc0, 0xb5, 0x62, 0x10, 0x99,
        0x00, 0xb0, 0x2d, 0x58, 0x84, 0x24, 0x01, 0x0c, 0xef, 0x00, 0xb0, 0x28, 0x42, 0x10, 0x67,
    ];
    let mut after = before;
    after[22] |= 2;
    let mut time = after;
    time[5] = 0x20; // cc_element_is_ind_sw in the PCE
    time[21] |= 0x10; // ind_sw_cce_flag
    time[29] = 0x4e; // common_gain_element_present is now implicit
    for (data, point, sample, next) in [
        (before, CouplingPoint::BeforeTns, -0.023617433, 0.0900161),
        (after, CouplingPoint::AfterTns, 0.007963801, 0.095645905),
        (time, CouplingPoint::TimeDomain, 0.007963801, 0.095645905),
    ] {
        let mut decoder = Decoder::tracking_windows(programmed(&data).config());
        let bytes = Bytes::copy_from_slice(&data);
        let first = decoder.decode_inspected(bytes.clone()).unwrap();
        check_tree(&first.tree.unwrap(), data.len());
        let second = decoder.decode(bytes.clone()).unwrap();
        let source = &first.coupling[0].source;
        assert_eq!(first.coupling[0].point, point);
        for ch in &second.channels {
            assert_eq!(ch.windows.is_empty(), point == CouplingPoint::TimeDomain);
        }
        assert!((first.pcm[2 * 612] - sample).abs() < 1e-7);
        assert!((second.pcm[2 * (1101 - 1024)] - next).abs() < 1e-7);
        assert_eq!(first.channels[0].tns_filters[0].lines, 0..48);
        if point == CouplingPoint::TimeDomain {
            assert_eq!(second.coupling[0].source.overlap, &source.windowed[1024..]);
            assert!(first.channels[0].spectrum.iter().all(|&v| v == 0.));
        } else {
            assert!(source.imdct.is_empty());
            assert_eq!(
                first.channels[0].spectrum[41] != 0.,
                point == CouplingPoint::BeforeTns
            );
        }
        decoder.reset();
        assert_eq!(decoder.decode_pcm(bytes).unwrap(), first.pcm);
    }
}

#[test]
fn coupling_targets_can_follow_the_source_and_use_shared_or_signed_band_gains() {
    for (data, ratio) in [
        // Independent CCE before its CPE.
        (
            &[
                0xa0, 0x98, 0x80, 0, 0x44, 0x20, 0, 0x41, 0x10, 0xee, 0xf0, 0x0b, 0x02, 0x84, 0x21,
                0x04, 0x20, 0x64, 0, 0x01, 0x90, 0, 0x0e,
            ][..],
            2.,
        ),
        // cc_l=cc_r=0 selects a shared list.
        (
            &[
                0xa0, 0x98, 0x80, 0, 0x44, 0, 0, 0x20, 0x64, 0, 1, 0x90, 0, 4, 1, 2, 0xef, 0, 0xb0,
                0x28, 0x42, 0x10, 0x70,
            ][..],
            1.,
        ),
        // Band 10 alone carries a signed delta. Index 61 in Table 4.A.1
        // is 1010, indicating a phase inversion at unity magnitude.
        (
            &[
                0xa0, 0x98, 0x80, 0, 0x44, 0, 0, 0x20, 0x64, 0, 1, 0x90, 0, 4, 1, 0x0f, 0xef, 0,
                0xb0, 0x28, 0x42, 0x10, 0x2b, 0x80,
            ][..],
            -1.,
        ),
    ] {
        let mut decoder = programmed(data);
        let frame = decoder
            .decode_inspected(Bytes::copy_from_slice(data))
            .unwrap();
        let tree = frame.tree.unwrap();
        check_tree(&tree, data.len());
        let targets = &frame.coupling[0].targets;
        if ratio == 1. {
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].channels, [0, 1]);
        } else if ratio < 0. {
            assert_eq!(targets[1].gains[..10], [0.; 10]);
            assert_eq!(targets[1].gains[10], -1.);
            let n = tree.find_by_path("sfb[10].dpcm_gain_element").unwrap();
            assert_eq!(n.value, SyntaxValue::UInt(10));
            assert_eq!(n.span.wire_bits(), 4);
        }
        assert!((frame.pcm[246] + 0.021468453).abs() < 1e-7);
        assert!(
            frame
                .pcm
                .as_chunks::<2>()
                .0
                .iter()
                .all(|p| p[1] == ratio * p[0])
        );
    }
}

#[test]
fn malformed_coupling_is_rejected_before_mutating_history() {
    let good = Bytes::from_static(&SURROUND[9..]);
    let mut decoder = programmed(&good);
    for len in 29..good.len() {
        let short = good.slice(..len);
        let plain = decoder.decode_pcm(short.clone()).unwrap_err();
        let report = decoder.inspect(short);
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        assert_eq!(report.tree.root().unwrap().status, NodeStatus::Truncated);
    }
    // Undeclared CCE, inconsistent ind_sw flag, unknown target tag, and
    // a dependent source with a different window shape.
    for bit in [240, 241, 248, 267] {
        let mut bad = good.to_vec();
        bad[bit / 8] ^= 0x80 >> (bit % 8);
        let bytes = Bytes::from(bad);
        let error = decoder.decode(bytes.clone()).unwrap_err();
        let report = decoder.inspect(bytes);
        assert!(matches!(error, DecodeError::Invalid { .. }));
        assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
        assert_eq!(report.tree.diagnostics.len(), 1);
    }
    assert_eq!(decoder.frame_index, 0);
    let fresh = programmed(&good).decode_pcm(good.clone()).unwrap();
    assert_eq!(decoder.decode_pcm(good).unwrap(), fresh);
}

// Silent SCE 0, dependent CCE 0 targeting that SCE at unity gain.
const TRAIN_CCE: &[u8] = &[
    0x01, 0x68, 0x00, 0x80, 0x21, 0x00, 0x00, 0x2d, 0x00, 0x10, 0x84, 0x21, 0xc0,
];
const PREDICT_CCE: &[u8] = &[
    0x01, 0x68, 0x00, 0x80, 0x21, 0x00, 0x00, 0x2d, 0x00, 0x1a, 0x21, 0x07,
];

#[test]
fn a_main_coupling_predictor_does_not_alias_the_output_with_the_same_tag() {
    // The first two CCEs train line 0. The third encodes a zero tuple
    // with codebook 1, so frequency prediction alone feeds the mix.
    let train = Bytes::from_static(TRAIN_CCE);
    let predict = Bytes::from_static(PREDICT_CCE);
    let asc = AudioSpecificConfig::parse(&[0x09, 0x88]).unwrap();
    let mut decoder = Decoder::try_new(&asc).unwrap();
    decoder.preroll(train.clone(), 2).unwrap();
    decoder.preroll(train, 1).unwrap();
    let traced = decoder.decode_inspected(predict.clone()).unwrap();
    let tree = traced.tree.unwrap();
    check_tree(&tree, predict.len());
    let bit = tree.find_by_path("band[0].prediction_used").unwrap();
    assert_eq!(bit.span.start.to_wire_bits(), 78);
    assert_eq!(tree.node_at_bit(bit.span.start), BitHit::Node(bit.id));
    let cc = &traced.coupling[0].source;
    assert_eq!(cc.prediction.main().unwrap().prediction_used, [true]);
    assert_eq!(cc.spectrum[0], 647168.);
    assert_eq!(traced.channels[0].spectrum[0], cc.spectrum[0]);
    let next = decoder
        .decode(Bytes::from_static(super::prediction::PREDICT))
        .unwrap();
    assert_eq!(next.channels[0].spectrum[0], 0.);
}

#[test]
fn an_absent_cce_preserves_its_own_predictors_and_does_not_heal_a_gap() {
    let asc = AudioSpecificConfig::parse(&[0x09, 0x88]).unwrap();
    let mut decoder = Decoder::try_new(&asc).unwrap();
    let absent = Bytes::from_static(&[0x01, 0x68, 0x00, 0x80, 0x23, 0x80]);
    let predict = Bytes::from_static(PREDICT_CCE);
    for _ in 0..2 {
        decoder.decode_pcm(Bytes::from_static(TRAIN_CCE)).unwrap();
    }
    for _ in 0..5 {
        assert!(decoder.decode(absent.clone()).unwrap().coupling.is_empty());
    }
    let frame = decoder.decode(predict.clone()).unwrap();
    assert_eq!(frame.coupling[0].source.spectrum[0], 647168.);
    // The silent preceding SCE contributes no overlap. Only the
    // windowed inverse transform of the recovered line is audible.
    assert!((frame.pcm[1023] + 0.013627578).abs() < 1e-7);

    decoder.reset_after_loss();
    decoder.preroll(absent.clone(), 1).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            decoder.decode(predict.clone()),
            Err(DecodeError::MissingPrediction {
                owner: PredictionSource::Coupling(0),
                line: 0
            })
        ));
    }
    // An explicit short CCE, unlike an absent CCE, recovers its bank.
    let short = Bytes::from_static(&[
        0x01, 0x68, 0x81, 0xfc, 0x20, 0, 0x05, 0xa2, 0x07, 0xf1, 0xc0,
    ]);
    let stop = Bytes::from_static(&[
        0x01, 0x68, 0xc0, 0x80, 0x21, 0, 0, 0x2d, 0x18, 0x10, 0x04, 0x70,
    ]);
    decoder.preroll(short, 3).unwrap();
    decoder.preroll(stop, 2).unwrap();
    decoder.preroll(absent, 1).unwrap();
    assert_eq!(
        decoder.decode(predict.clone()).unwrap().coupling[0]
            .source
            .spectrum[0],
        0.
    );
    decoder.reset();
    assert_eq!(
        decoder.decode(predict).unwrap().coupling[0].source.spectrum[0],
        0.
    );
}
