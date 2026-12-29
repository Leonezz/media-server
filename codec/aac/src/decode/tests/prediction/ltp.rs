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
