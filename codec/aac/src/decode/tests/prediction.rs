//! ISO/IEC 14496-3 §4.6.6. Exercise raw syntax independently of synthesis.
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
    let predictor = traced.channels[0].prediction.as_ref().unwrap();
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
        let prediction = ch.prediction.unwrap();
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
            let usage = &block.channels[0]
                .prediction
                .as_ref()
                .unwrap()
                .prediction_used;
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
                    .as_ref()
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
    assert!(matches!(
        Decoder::try_new(&asc),
        Err(DecodeError::Config(AacCoreConfigError::Profile))
    ));
    for data in [eight_short_windows(), Bytes::from_static(SINGLE)] {
        let report = inspector.inspect(data.clone());
        check_tree(&report.tree, data.len());
        assert!(report.parsed.unwrap().channels[0].prediction.is_none());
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
    for header in [[0x19, 0x88], [0x21, 0x88]] {
        let asc = AudioSpecificConfig::parse(&header).unwrap();
        assert!(matches!(
            RawInspector::try_new(&asc),
            Err(AacCoreConfigError::Profile)
        ));
    }
}

#[test]
fn a_main_core_cannot_be_silently_upgraded_by_a_fill_element() {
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
        let inspector = reader(&[0x09, 0x88]);
        let report = inspector.inspect(data.clone());
        for err in [
            report.parsed.unwrap_err(),
            parse(&inspector, data).unwrap_err(),
        ] {
            assert!(matches!(
                err,
                DecodeError::Unsupported {
                    tool: "SBR on AAC Main",
                    bit: 36
                }
            ));
        }
        let node = report.tree.find_by_path("extension_type").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.start.to_wire_bits(), 36);
    }
    // Explicitly absent SBR is common in MP4 and does not alter the grammar.
    let asc = AudioSpecificConfig::parse(&[0x09, 0x88, 0x56, 0xe5, 0]).unwrap();
    assert!(RawInspector::try_new(&asc).is_ok());
    for header in [
        &[0x2b, 0x09, 0x84, 0x00][..],   // hierarchical SBR
        &[0xeb, 0x09, 0x84, 0x00],       // hierarchical PS
        &[0x09, 0x88, 0x56, 0xe5, 0x80], // sync extension with SBR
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
            let p = c.prediction.as_ref().unwrap();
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
fn tns_order_depends_on_profile_but_main_and_lc_share_the_48_khz_band_limit() {
    // One filter spans all 49 bands. Tables 4.156 and 4.157 of
    // ISO/IEC 14496-3:2009 limit it to line swb_offset[40].
    for (aot, max) in [(0x09, 20), (0x11, 12)] {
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
