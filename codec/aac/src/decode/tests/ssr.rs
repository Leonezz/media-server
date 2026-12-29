//! Table 4.12. Independent wire vectors for the four SSR window sequences.
use super::*;

mod synthesis;

// One long sine window, two adjustments in band 1 and one nonzero
// spectral tuple. The second location immediately precedes its codeword.
const LONG: &[u8] = &[0x01, 0x68, 0x00, 0x84, 0x22, 0xa0, 0x07, 0xfe, 0x1c];
const START: &[u8] = &[0x01, 0x68, 0x40, 0x0a, 0x53, 0x4f, 0xfc];
const SHORT: &[u8] = &[0x01, 0x68, 0x81, 0xfc, 0xa5, 0xc0, 0x01, 0x88, 0x02, 0x7f];
const STOP: &[u8] = &[0x01, 0x68, 0xc0, 0x0a, 0x53, 0x4f, 0xff, 0x80];
const LOCATION: &str = "gain_control_data.bands[0].windows[0].adjustments[1].aloccode";

#[test]
fn gain_adjustments_have_exact_positions_and_do_not_consume_the_spectrum() {
    let mono = reader(&[0x19, 0x88]);
    let raw = check_raw(&mono, LONG);
    let ch = &raw.channels[0];
    assert_eq!(&ch.quantized[..4], &[1, 0, 0, 0]);
    assert_eq!(ch.bands[0].bits, 62..67);
    let gain = ch.gain_control.as_ref().unwrap();
    assert_eq!(gain.bands.len(), 1);
    let changes = &gain.bands[0].windows[0].adjustments;
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[0].alevcode.exponent(), -4);
    assert_eq!(changes[0].aloccode.sample(), 0);
    assert_eq!(changes[1].alevcode.code(), 15);
    assert_eq!(changes[1].alevcode.exponent(), 11);
    assert_eq!(changes[1].aloccode.code(), 31);
    assert_eq!(changes[1].aloccode.sample(), 248);
    let tree = mono.inspect(Bytes::from_static(LONG)).tree;
    for (path, first, end, value) in [
        ("gain_control_data_present", 38, 39, SyntaxValue::Bool(true)),
        ("gain_control_data.max_band", 39, 41, SyntaxValue::UInt(1)),
        ("windows[0].adjust_num", 41, 44, SyntaxValue::UInt(2)),
        ("adjustments[0].alevcode", 44, 48, SyntaxValue::UInt(0)),
        ("adjustments[0].aloccode", 48, 53, SyntaxValue::UInt(0)),
        ("adjustments[1].alevcode", 53, 57, SyntaxValue::UInt(15)),
        (LOCATION, 57, 62, SyntaxValue::UInt(31)),
        ("window[0].tuple[0].codeword", 62, 67, SyntaxValue::UInt(16)),
        ("element[1].id_syn_ele", 67, 70, SyntaxValue::UInt(7)),
    ] {
        let field = tree.find_by_path(path).unwrap_or_else(|| panic!("{path}"));
        assert_eq!(field.value, value, "{path}");
        assert_eq!(field.span.start.to_wire_bits(), first);
        assert_eq!(field.span.end.to_wire_bits(), end);
        for bit in first..end {
            assert_eq!(
                tree.node_at_bit(BitPos::from_total_bits(0, bit as usize)),
                BitHit::Node(field.id)
            );
        }
    }
}

#[test]
fn transitions_have_a_flat_region_and_short_groups_do_not_merge_gain_windows() {
    let mono = reader(&[0x19, 0x88]);
    for (data, sequence, position, end) in [
        (START, WindowSequence::LongStart, 24, 51),
        (STOP, WindowSequence::LongStop, 248, 54),
    ] {
        let block = check_raw(&mono, data);
        let ch = &block.channels[0];
        assert_eq!(ch.window_sequence, sequence);
        let windows = &ch.gain_control.as_ref().unwrap().bands[0].windows;
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].adjustments[0].aloccode.sample(), 104);
        assert_eq!(windows[1].adjustments[0].aloccode.sample(), position);
        let tree = mono.inspect(Bytes::from_static(data)).tree;
        for (path, first, last) in [
            ("windows[0].adjustments[0].aloccode", 38, 42),
            ("windows[1].adjustments[0].aloccode", 49, end),
        ] {
            let node = tree.find_by_path(path).unwrap();
            assert_eq!(node.span.start.to_wire_bits(), first);
            assert_eq!(node.span.end.to_wire_bits(), last);
            assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
        }
    }
    let block = check_raw(&mono, SHORT);
    let ch = &block.channels[0];
    assert_eq!(ch.window_groups, [8]);
    let windows = &ch.gain_control.as_ref().unwrap().bands[0].windows;
    assert_eq!(windows.len(), 8);
    let positions: Vec<_> = windows
        .iter()
        .enumerate()
        .flat_map(|(w, data)| {
            data.adjustments
                .iter()
                .map(move |a| (w, a.aloccode.sample()))
        })
        .collect();
    assert_eq!(positions, [(0, 0), (4, 16), (7, 24)]);
}

#[test]
fn absence_zero_bands_empty_windows_and_common_window_controls_stay_distinct() {
    let mono = reader(&[0x19, 0x88]);
    assert!(check_raw(&mono, SINGLE).channels[0].gain_control.is_none());
    let zero = check_raw(&mono, &[0x01, 0x68, 0x00, 0x09, 0xc0]);
    assert!(
        zero.channels[0]
            .gain_control
            .as_ref()
            .unwrap()
            .bands
            .is_empty()
    );
    let triple = check_raw(
        &mono,
        &[0x01, 0x68, 0x00, 0x0e, 0x80, 0x1f, 0xf0, 0x80, 0x1f, 0xfe],
    );
    let bands = &triple.channels[0].gain_control.as_ref().unwrap().bands;
    assert_eq!(bands.len(), 3);
    assert!(bands[1].windows[0].adjustments.is_empty());
    assert_eq!(bands[0], bands[2]);
    let pair = check_raw(
        &reader(&[0x19, 0x90]),
        &[0x21, 0x00, 0x05, 0x00, 0xab, 0x2a, 0x00, 0x7f, 0xf8],
    );
    let [left, right] = &pair.channels[..] else {
        panic!("expected CPE")
    };
    assert!(left.common_window && right.common_window);
    assert!(left.gain_control.is_none());
    assert_eq!(right.gain_control.as_ref().unwrap().bands, bands[..1]);
}

#[test]
fn tns_uses_the_ssr_limit_for_the_same_scale_factor_bands() {
    let data = &[0x01, 0x68, 0x18, 0x83, 0xf2, 0x56, 0x22, 0x0f, 0x70];
    for (profile, end) in [(0x19, 240), (0x11, 672)] {
        let block = check_raw(&reader(&[profile, 0x88]), data);
        let ch = &block.channels[0];
        assert_eq!(ch.tns_filters[0].lines, 0..end);
    }
}

#[test]
fn invalid_controls_point_to_the_first_impossible_field() {
    let mono = reader(&[0x19, 0x88]);
    for (data, field, pos, end) in [
        (
            &[0x01, 0x68, 0x40, 0x0a, 0x43, 0x87][..],
            "aloccode",
            38,
            42,
        ),
        (&[0x01, 0x68, 0xc0, 0x0a, 0x43, 0xc7], "aloccode", 38, 42),
        (
            &[0x01, 0x68, 0x00, 0x0a, 0x8c, 0x28, 0x1e],
            "aloccode",
            47,
            52,
        ),
        (
            &[0x01, 0x68, 0x00, 0x0a, 0x80, 0xd4, 0x3e],
            "aloccode",
            47,
            52,
        ),
        (
            &[0x01, 0x68, 0x40, 0x0a, 0x28, 0x20, 0x82, 0x08, 0x3c],
            "adjust_num",
            34,
            37,
        ),
        (
            &[0x01, 0x68, 0x00, 0xff, 0xff, 0xc0, 0x23, 0x80],
            "predictor_data_present",
            25,
            26,
        ),
    ] {
        let bytes = Bytes::copy_from_slice(data);
        let report = mono.inspect(bytes.clone());
        for e in [parse(&mono, bytes).unwrap_err(), report.parsed.unwrap_err()] {
            assert!(
                matches!(e, DecodeError::Invalid {field: name, bit, ..} if field == name && bit == pos)
            );
        }
        let node = report.tree.get(report.tree.diagnostics[0].node_id).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert!(
            report.tree.node_path(node.id).ends_with(field),
            "{}",
            report.tree.node_path(node.id)
        );
        assert_eq!(node.span.start.to_wire_bits(), pos as u64);
        assert_eq!(node.span.end.to_wire_bits(), end);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    for aot in [0x09, 0x11, 0x21] {
        let other = reader(&[aot, 0x88]);
        let data = Bytes::from_static(LONG);
        let report = other.inspect(data.clone());
        for error in [parse(&other, data).unwrap_err(), report.parsed.unwrap_err()] {
            assert!(matches!(
                error,
                DecodeError::Invalid {
                    field: "gain_control_data_present",
                    bit: 38,
                    ..
                }
            ));
        }
        assert!(report.tree.find_by_path("gain_control_data").is_none());
    }
}

#[test]
fn truncated_gain_changes_preserve_the_prefix_in_both_readers() {
    let mut mono = reader(&[0x19, 0x88]);
    for len in 0..LONG.len() {
        let data = Bytes::from_static(&LONG[..len]);
        let report = mono.inspect(data.clone());
        let plain = mono.advance(data).unwrap_err();
        assert!(matches!(
            plain,
            DecodeError::Wire(WireCodecError::UnexpectedEof { .. })
        ));
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated && n.span.end == BitPos::from_byte(len))
        );
        if len == 7 {
            let field = report.tree.find_by_path("adjustments[1].alevcode").unwrap();
            assert_eq!(field.span.start.to_wire_bits(), 53);
            assert_eq!(field.span.end.to_wire_bits(), 56);
            assert_eq!(field.status, NodeStatus::Truncated);
            assert!(report.tree.find_by_path(LOCATION).is_none());
        }
    }
    mono.advance(Bytes::from_static(LONG)).unwrap();
}
