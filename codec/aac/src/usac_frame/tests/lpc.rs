use super::lpd::{ZERO_PAIR, acelp_blocks, lpd};
use super::*;
use wire_codec::{BitWrite, MsbBitWriter, SyntaxValue};

fn data(frame: &UsacFrame) -> &LpcData {
    let LpdTail::Complete { lpc_data, .. } = &lpd(frame).tail else {
        panic!("missing LPC")
    };
    lpc_data
}

fn filters(frame: &UsacFrame) -> &[LpcFilter] {
    data(frame).filters()
}

#[test]
fn lpc_prefixes_select_the_set_specific_quantizer() {
    use LpcMode::*;
    use LpcSet::*;
    // Table 148. LPC1 and LPC3 assign different meanings to the
    // same prefixes. LPC1 interpolation emits no codebook numbers.
    for (a, bits_a, mode_a) in [(0, 1, Relative2), (2, 2, Absolute), (3, 2, Relative1)] {
        for (b, bits_b, mode_b) in [
            (0, 1, Relative1),
            (2, 2, Absolute),
            (6, 3, Relative2),
            (7, 3, Relative3),
        ] {
            let mut w = MsbBitWriter::new();
            w.write_bits(13, 0x1800).unwrap();
            acelp_blocks(&mut w);
            let mut start = 0;
            for (set, prefix, width, mode) in [
                (Lpc4, 0, 0, Absolute),
                (Lpc0, 0, 1, Absolute),
                (Lpc2, 1, 1, Relative1),
                (Lpc1, a, bits_a, mode_a),
                (Lpc3, b, bits_b, mode_b),
            ] {
                if set == Lpc1 {
                    start = w.bits_written();
                }
                if width != 0 {
                    w.write_bits(width, prefix).unwrap();
                }
                if mode == Absolute {
                    w.write_bits(8, 0xac).unwrap();
                }
                match (set, mode) {
                    (Lpc1, Relative1) => {}
                    (Lpc3, Relative1) => w.write_bits(2, 0).unwrap(),
                    (_, Relative2 | Relative3) => w.write_bits(6, 0b111100).unwrap(),
                    _ => w.write_bits(10, 0b1111_110_110).unwrap(),
                }
            }
            let end = w.bits_written();
            let (frame, tree) = checked(MONO, &w.into_vec());
            let sets = filters(&frame);
            assert!(
                sets.iter()
                    .map(|x| x.set)
                    .eq([Lpc4, Lpc0, Lpc2, Lpc1, Lpc3])
            );
            assert!(
                sets.iter()
                    .map(|x| x.mode)
                    .eq([Absolute, Absolute, Relative1, mode_a, mode_b])
            );
            for f in sets {
                assert_eq!(
                    f.lpc_first_approximation_index,
                    (f.mode == Absolute).then_some(0xac)
                );
                if f.set == Lpc1 && f.mode == Relative1 {
                    assert!(f.code_book_indices.is_none());
                } else {
                    assert!(
                        f.code_book_indices
                            .as_ref()
                            .unwrap()
                            .iter()
                            .all(|v| u8::from(v.qn()) == 0)
                    );
                }
            }
            span(
                &tree,
                "lpc_set[1].binary_code",
                start,
                start + bits_a as usize,
            );
            assert!(tree.find_by_path("lpc_set[4].binary_code").is_none());
            assert_eq!(frame.tail().start, end);
        }
    }
}

#[test]
fn both_codebook_prefixes_precede_extensions_and_indices() {
    for (ones, qn) in [(0, 5), (1, 6), (2, 0), (3, 7), (32, 36)] {
        let mut w = MsbBitWriter::new();
        // TCX long, LPC4, first subvector escaped, second Q2.
        w.write_bits(28, 0xc650003).unwrap();
        w.write_bits(8, 0x7d).unwrap();
        w.write_bits(4, 0b1100).unwrap();
        for _ in 0..ones {
            w.write_bit(true);
        }
        w.write_bit(false);
        for _ in 0..4 * usize::from(qn) {
            w.write_bit(true);
        }
        w.write_bits(8, 0x5a).unwrap();
        let end = w.bits_written();
        let bytes = w.into_vec();
        let (frame, tree) = checked(MONO, &bytes);
        let [set] = filters(&frame) else { panic!() };
        let [first, second] = set.code_book_indices.as_ref().unwrap();
        assert_eq!(u8::from(first.qn()), qn);
        assert_eq!(u8::from(second.qn()), 2);
        assert_eq!(second.code_book_index(), Some(0x5a));
        assert_eq!(second.coefficients(), [-1, -1, 1, -1, 1, 1, 1, -1]);
        span(&tree, "subvector[1].coefficient[7].avq_value", end, end);
        assert_ordered(available(&data(&frame).line_spectra(None), LpcSet::Lpc4));
        if qn == 36 {
            assert_eq!(first.kv(), Some([u16::MAX; 8]));
        }
        span(&tree, "qn_base[0].qn", 36, 38);
        span(&tree, "qn_base[1].qn", 38, 40);
        span(&tree, "qn_ext[0].qn", 40, 41 + ones);
        span(&tree, "subvector[1].code_book_index", end - 8, end);
        assert_eq!(frame.tail().start, end);
        let (_, bad) = rejected(MONO, &bytes[..bytes.len() - 1]);
        assert!(
            bad.find_by_path("subvector[0].coefficient[7].avq_value")
                .is_some()
        );
        assert!(
            bad.find_by_path("subvector[1].coefficient[0].avq_value")
                .is_none()
        );
        assert!(bad.find_by_path("line[0].lsf_hz").is_none());
        let field = bad.find_by_path("subvector[1].code_book_index").unwrap();
        assert_eq!(field.status, NodeStatus::Truncated);
        assert_eq!(bad.diagnostics[0].node_id, field.id);
    }
}

#[test]
fn invalid_avq_extension_stops_before_the_next_subvector() {
    let bytes = &[0xc6, 0x50, 0x00, 0x30, 0x0f, 0xff, 0xff, 0xff, 0xff, 0x80];
    // 32 ones could still select Q36. Only the 33rd proves it invalid.
    let (_, truncated) = rejected(MONO, &bytes[..9]);
    let node = truncated.find_by_path("qn_ext[0].qn").unwrap();
    assert_eq!(node.status, NodeStatus::Truncated);
    assert_eq!(node.span.end.to_wire_bits(), 72);
    assert_eq!(truncated.diagnostics[0].node_id, node.id);
    let (_, tree) = rejected(MONO, bytes);
    let node = tree.find_by_path("qn_ext[0].qn").unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.end.to_wire_bits(), 73);
    assert_eq!(tree.diagnostics[0].node_id, node.id);
    assert!(tree.find_by_path("qn_ext[1]").is_none());
}

#[test]
fn relative_refinements_use_their_own_escape_order_and_consume_the_terminal_zero() {
    let mut w = MsbBitWriter::new();
    w.write_bits(13, 0x1800).unwrap();
    acelp_blocks(&mut w);
    w.write_bits(18, 0b1111_110_110).unwrap(); // LPC4
    for _ in 0..2 {
        w.write_bits(11, 0b1_1111_110_110).unwrap(); // LPC0, LPC2
    }
    // LPC1 relative 2 (zero-first), two escapes: Q0 and Q5.
    w.write_bits(8, 0b0111_1010).unwrap();
    w.write_bits(20, 0xabcde).unwrap();
    // LPC3 relative 1 (unary), Q0 and Q36.
    w.write_bits(2, 0).unwrap();
    let start = w.bits_written();
    w.write_bits(35, (1 << 35) - 1).unwrap();
    w.write_bit(false);
    w.write_bits(16, 0xbeef).unwrap();
    for _ in 0..8 {
        w.write_bits(16, 0x1234).unwrap();
    }
    let end = w.bits_written();
    let (frame, tree) = checked(MONO, &w.into_vec());
    let sets = filters(&frame);
    let [a, b] = sets[3].code_book_indices.as_ref().unwrap();
    assert_eq!((u8::from(a.qn()), u8::from(b.qn())), (0, 5));
    assert_eq!(b.code_book_index(), Some(0xabc));
    let [a, b] = sets[4].code_book_indices.as_ref().unwrap();
    assert_eq!((u8::from(a.qn()), u8::from(b.qn())), (0, 36));
    assert_eq!(b.code_book_index(), Some(0xbeef));
    assert_eq!(b.kv(), Some([0x1234; 8]));
    span(&tree, "qn_data[1].qn", start, start + 36);
    assert_eq!(frame.tail().start, end);
}

#[test]
fn unfinished_filter_prefixes_report_the_selected_set_at_the_au_boundary() {
    // Vary LPC4's second subvector so each prefix ends on a byte boundary.
    for (qn, set, prefix_bits) in [(5, 1, 1), (0, 3, 1), (6, 3, 2)] {
        let mut w = MsbBitWriter::new();
        w.write_bits(13, 0x1800).unwrap();
        acelp_blocks(&mut w);
        w.write_bits(15, 0b1111_110).unwrap(); // approximation, bases and Q0
        match qn {
            5 => w.write_bit(false),
            6 => w.write_bits(2, 0b10).unwrap(),
            _ => w.write_bits(3, 0b110).unwrap(),
        }
        if qn != 0 {
            w.write_bits(4 * qn, 0).unwrap();
        }
        for _ in 0..2 {
            w.write_bits(11, 0b1_1111_110_110).unwrap();
        }
        if set == 3 {
            w.write_bits(2, 3).unwrap(); // interpolated LPC1
        }
        let start = w.bits_written();
        for _ in 0..prefix_bits {
            w.write_bit(true);
        }
        assert!(w.bits_written().is_multiple_of(8));
        let (_, tree) = rejected(MONO, &w.into_vec());
        let node = tree
            .find_by_path(&format!("lpc_set[{set}].binary_code"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Truncated);
        assert_eq!(node.id, tree.diagnostics[0].node_id);
        assert_eq!(node.span.start.to_wire_bits(), start as u64);
        assert_eq!(node.span.end.to_wire_bits(), (start + prefix_bits) as u64);
        assert!(tree.find_by_path("acelp_prediction[2]").is_none());
        if set == 3 {
            span(
                &tree,
                "acelp_prediction[1].lp_filter[3].tap[16].lp_coefficient",
                start,
                start,
            );
            assert_eq!(
                tree.nodes
                    .iter()
                    .filter(|n| n.name() == "lp_coefficient")
                    .count(),
                2 * 4 * 17
            );
        } else {
            assert!(tree.find_by_path("acelp_prediction[0]").is_none());
        }
    }
}

fn available(spectra: &LpcSpectra, set: LpcSet) -> LineSpectrum {
    let LpcBoundary::Available(spectrum) = spectra.get(set) else {
        panic!("missing {set:?}")
    };
    spectrum
}

fn assert_ordered(spectrum: LineSpectrum) {
    let lines = spectrum.hz();
    assert!(lines[0] >= 50.0 && lines[15] <= 6350.0);
    assert!(lines.windows(2).all(|pair| pair[1] - pair[0] >= 50.0));
}

#[test]
fn reordering_preserves_the_gap_across_a_float_exponent_change() {
    let mut w = MsbBitWriter::new();
    w.write_bits(28, 0xc650003).unwrap(); // long TCX
    w.write_bits(8, 0).unwrap();
    w.write_bits(7, 0b1110_110).unwrap(); // Q0 followed by Q4
    w.write_bits(16, 0x5712).unwrap();
    let (frame, _) = checked(MONO, &w.into_vec());
    let lines = available(&data(&frame).line_spectra(None), LpcSet::Lpc4);
    // Adding 50 crosses 4096 Hz and rounds down. Check the actual
    // distance rather than repeating the rounded addition in the test.
    assert!(lines.hz()[10] < 4096.0 && lines.hz()[11] > 4096.0);
    assert_eq!(lines.hz()[11] - lines.hz()[10], 50.0);
}

#[test]
fn interpolation_orders_the_rounded_mean_as_well_as_each_endpoint() {
    let mut w = MsbBitWriter::new();
    w.write_bits(13, 0x1800).unwrap();
    acelp_blocks(&mut w);
    w.write_bits(18, ZERO_PAIR).unwrap(); // LPC4
    for rank in [0xfcc0, 0xf691] {
        w.write_bits(9, 0).unwrap(); // absolute LPC0 and LPC2, address 0
        w.write_bits(7, 0b1110_110).unwrap(); // Q0/Q4
        w.write_bits(16, rank).unwrap();
    }
    w.write_bits(5, 0b11000).unwrap();
    let (frame, _) = checked(MONO, &w.into_vec());
    let spectra = data(&frame).line_spectra(None);
    let a = available(&spectra, LpcSet::Lpc0);
    let b = available(&spectra, LpcSet::Lpc2);
    let mean = |i: usize| (a.hz()[i] + b.hz()[i]) * 0.5;
    assert_ordered(a);
    assert_ordered(b);
    assert!(mean(10) - mean(9) < 50.0);
    let lines = available(&spectra, LpcSet::Lpc1);
    assert_ordered(lines);
    assert_eq!(lines.hz()[10] - lines.hz()[9], 50.0);
    assert!(
        a.acelp_filters(
            lines,
            UsacConfig::decode_exact(MONO).unwrap().frame_length()
        )
        .all(|filter| filter.coefficients().iter().all(|v| v.is_finite()))
    );
}

#[test]
fn extreme_refinements_bind_both_endpoints_and_reserve_all_remaining_lines() {
    for rank in [0xfff0, 0xfff8] {
        let mut w = MsbBitWriter::new();
        w.write_bits(28, 0xc650003).unwrap();
        w.write_bits(8, 0).unwrap();
        w.write_bits(4, 0b1111).unwrap(); // both extensions
        w.write_bits(32, u32::MAX.into()).unwrap();
        w.write_bits(4, 0b0110).unwrap(); // Q36 stop and Q0
        w.write_bits(16, rank).unwrap(); // first component ±20 before scaling
        for _ in 0..8 {
            w.write_bits(16, 0).unwrap();
        }
        let (frame, tree) = checked(MONO, &w.into_vec());
        let lines = available(&data(&frame).line_spectra(None), LpcSet::Lpc4);
        assert_ordered(lines);
        if rank == 0xfff0 {
            assert_eq!(
                *lines.hz(),
                std::array::from_fn(|i| 5600.0 + 50.0 * i as f32)
            );
        } else {
            assert_eq!(lines.hz()[0], 50.0);
        }
        assert_eq!(
            tree.find_by_path("lpc_set[4].line[0].lsf_hz")
                .unwrap()
                .value,
            SyntaxValue::Float(lines.hz()[0].into())
        );
    }
}

#[test]
fn weighted_lines_use_the_original_neighbors_and_the_set_specific_predictor() {
    use LpcSet::*;
    // libxaac 2fbadd5, ixheaacd_alg_vec_dequant. Check the endpoints
    // and both sides of the RE8 boundary, including a clamped gap.
    for (one, three, expected_one, expected_three) in [
        (
            (2, 0b11),
            (21, 0x0a_d68b),
            [440.153, 2255.898, 2954.359, 5896.26],
            [368.877, 2284.39, 2932.901, 5851.721],
        ),
        (
            (21, 0x1dac),
            (23, 0x60_d68b),
            [509.258, 2185.644, 2911.443, 5896.26],
            [370.325, 2227.405, 2911.443, 5896.26],
        ),
        (
            (30, 0x2350_1dac),
            (23, 0x70_d68b),
            [359.609, 2402.655, 2684.837, 5996.837],
            [370.325, 2341.376, 2954.359, 5807.181],
        ),
    ] {
        let mut w = MsbBitWriter::new();
        w.write_bits(13, 0x1800).unwrap();
        acelp_blocks(&mut w);
        w.write_bits(28, 0x0730_5a81).unwrap(); // LPC4 absolute, Q2/Q2
        w.write_bits(21, 0x10_473b).unwrap(); // LPC0 relative to LPC4
        w.write_bits(21, 0x10_c318).unwrap(); // LPC2 relative to LPC4
        w.write_bits(one.0, one.1).unwrap();
        w.write_bits(three.0, three.1).unwrap();
        let (frame, tree) = checked(MONO, &w.into_vec());
        let spectra = data(&frame).line_spectra(None);
        for (set, expected) in [
            (Lpc0, [417.359, 2284.39, 2997.275, 5896.26]),
            (Lpc1, expected_one),
            (Lpc2, [462.947, 2227.405, 2911.443, 5896.26]),
            (Lpc3, expected_three),
            (Lpc4, [462.947, 2341.376, 2954.359, 5807.181]),
        ] {
            let spectrum = available(&spectra, set);
            assert_ordered(spectrum);
            let path = format!("lpc_set[{}]", set as u8);
            let end = tree.find_by_path(&path).unwrap().span.end.to_wire_bits() as usize;
            for (i, reference) in [0, 7, 8, 15].into_iter().zip(expected) {
                let actual = spectrum.hz()[i];
                assert!(
                    (actual - reference).abs() < 0.002,
                    "{set:?} line {i}: {actual}"
                );
                let field = format!("{path}.line[{i}].lsf_hz");
                span(&tree, &field, end, end);
                assert_eq!(
                    tree.find_by_path(&field).unwrap().value,
                    SyntaxValue::Float(actual.into())
                );
            }
        }
        let lpc0 = available(&spectra, Lpc0);
        assert_eq!(lpc0.hz()[9], lpc0.hz()[8] + 50.0);
    }
}

fn long_tcx(w: &mut MsbBitWriter, index: u8) {
    w.write_bits(26, 0x65_0003).unwrap(); // independent, immediate stop
    w.write_bits(8, u64::from(index)).unwrap();
    w.write_bits(10, ZERO_PAIR).unwrap();
}

fn continued_acelp(w: &mut MsbBitWriter) {
    w.write_bits(11, 6).unwrap(); // previous LPD, no FAC
    acelp_blocks(w);
    w.write_bits(18, ZERO_PAIR).unwrap(); // LPC4 address 0
    w.write_bits(11, (1 << 10) | ZERO_PAIR).unwrap(); // LPC2 from LPC4
    w.write_bits(5, 0b11000).unwrap(); // interpolate LPC1 and LPC3
}

fn interpolated_lines(tree: &SyntaxTree) -> Vec<f32> {
    tree.nodes
        .iter()
        .filter(|n| {
            n.name() == "lsf_hz" && tree.node_path(n.id).ends_with("lpc_set[1].line[0].lsf_hz")
        })
        .map(|n| match n.value {
            SyntaxValue::Float(v) => v as f32,
            _ => panic!(),
        })
        .collect()
}

#[test]
fn missing_lpc0_only_suppresses_the_first_filter_interval_when_lpc1_is_known() {
    for (width, lpc1) in [
        (20, (2 << 18) | ZERO_PAIR), // absolute address 0
        (7, 0b011_1100),             // relative to LPC2, both residuals zero
    ] {
        let mut w = MsbBitWriter::new();
        w.write_bits(13, (1 << 11) | 6).unwrap(); // previous LPD
        acelp_blocks(&mut w);
        w.write_bits(18, ZERO_PAIR).unwrap(); // LPC4
        w.write_bits(11, (1 << 10) | ZERO_PAIR).unwrap(); // LPC2
        w.write_bits(width, lpc1).unwrap();
        let end = w.bits_written();
        w.write_bits(3, 0).unwrap(); // LPC3
        let (_, tree) = checked(MONO, &w.into_vec());
        span(&tree, "acelp_prediction[0].lp_history_missing", end, end);
        assert!(
            tree.find_by_path("acelp_prediction[0].lp_filter[0]")
                .is_none()
        );
        span(
            &tree,
            "acelp_prediction[1].lp_filter[3].tap[16].lp_coefficient",
            end,
            end,
        );
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|n| n.name() == "lp_coefficient")
                .count(),
            3 * 4 * 17
        );
    }
}

#[test]
fn history_is_required_only_for_the_interpolated_lpc1() {
    use LpcSet::*;
    let mut w = MsbBitWriter::new();
    w.write_bits(2, 1).unwrap();
    continued_acelp(&mut w);
    let bytes = w.into_vec();
    let (cold, tree) = checked(MONO, &bytes);
    assert_eq!(cold.end, FrameEnd::Aligned);
    let spectra = data(&cold).line_spectra(None);
    assert_eq!(spectra.get(Lpc0), LpcBoundary::MissingPrevious);
    assert_eq!(spectra.get(Lpc1), LpcBoundary::MissingPrevious);
    for set in [Lpc2, Lpc3, Lpc4] {
        assert_ordered(available(&spectra, set));
    }
    let marker = tree
        .find_by_path("lpc_set[1].previous_lpc4_missing")
        .unwrap();
    assert_eq!(marker.value, SyntaxValue::Bool(true));
    assert_eq!(marker.span.start, marker.span.end);
    assert!(tree.find_by_path("lpc_set[1].line[0]").is_none());
    assert_eq!(
        tree.nodes.iter().filter(|n| n.name() == "lsf_hz").count(),
        48
    );

    let mut w = MsbBitWriter::new();
    w.write_bits(2, 3).unwrap();
    long_tcx(&mut w, 1);
    let (previous, _) = checked(MONO, &w.into_vec());
    let prior = data(&previous).line_spectra(None);
    for set in [Lpc1, Lpc2, Lpc3] {
        assert_eq!(prior.get(set), LpcBoundary::Omitted);
    }
    let (warm, tree) = after(MONO, &previous, &bytes);
    assert_eq!(data(&cold), data(&warm));
    assert_eq!(cold.tail(), warm.tail());
    let restored = data(&warm).line_spectra(Some(available(&prior, Lpc4)));
    assert_eq!(restored.get(Lpc0), prior.get(Lpc4));
    let line = available(&restored, Lpc1).hz()[0];
    assert!((line - 489.4436).abs() < 0.001);
    assert_eq!(interpolated_lines(&tree), [line]);
    assert!(tree.find_by_path("lp_history_missing").is_none());
    assert_eq!(
        tree.nodes
            .iter()
            .filter(|n| n.name() == "lp_coefficient")
            .count(),
        4 * 4 * 17
    );
    assert!(tree.find_by_path("previous_lpc4_missing").is_none());
    assert!(tree.find_by_path("lpc_set[0]").is_none());

    // Same slots, different core clock. Both history representations
    // forget LPC4 without rejecting the self-contained bitstream.
    let other: &[u8] = &[0xd1, 0x08, 0x00];
    let (_, tree) = after(other, &previous, &bytes);
    assert!(tree.find_by_path("previous_lpc4_missing").is_some());
    let config = UsacConfig::decode_exact(MONO).unwrap();
    let saved = previous.syntax_history(&config).unwrap();
    let config = UsacConfig::decode_exact(other).unwrap();
    let report =
        UsacFrame::inspect_slice_with(&bytes, FrameContext::new(&config).with_history(&saved));
    assert_eq!(report.tree.nodes, tree.nodes);
}

#[test]
fn terminal_lpc_is_bound_to_the_channel_and_the_active_pre_roll() {
    let mut pair = MsbBitWriter::new();
    pair.write_bits(3, 7).unwrap();
    long_tcx(&mut pair, 1);
    long_tcx(&mut pair, 255);
    let (previous, _) = checked(PAIR, &pair.into_vec());
    let mut next = MsbBitWriter::new();
    next.write_bits(3, 3).unwrap();
    continued_acelp(&mut next);
    continued_acelp(&mut next);
    let (_, tree) = after(PAIR, &previous, &next.into_vec());
    let [left, right]: [f32; 2] = interpolated_lines(&tree).try_into().unwrap();
    assert!((left - 489.4436).abs() < 0.001);
    assert!((right - 342.6435).abs() < 0.001);

    let previous = |index| {
        let mut w = MsbBitWriter::new();
        w.write_bits(3, 0b101).unwrap();
        long_tcx(&mut w, index);
        w.into_vec()
    };
    let config = &[0x19, 0x08, 0xe6, 0, 0];
    let (continuous, _) = checked(config, &previous(1));
    let child = previous(255);
    let mut outer = MsbBitWriter::new();
    outer.write_bits(3, 0b010).unwrap();
    outer.write_bits(8, (3 + child.len()) as u64).unwrap();
    outer.write_bits(8, 1).unwrap(); // same config, no crossfade, one child
    outer.write_bits(16, child.len() as u64).unwrap();
    outer.write_bytes(&child).unwrap();
    outer.write_bit(true);
    continued_acelp(&mut outer);
    let bytes = outer.into_vec();
    let (_, cold) = checked(config, &bytes);
    let (_, warm) = after(config, &continuous, &bytes);
    assert_eq!(interpolated_lines(&cold), [right]);
    assert_eq!(interpolated_lines(&warm), [left]);
    let tap = |tree: &SyntaxTree| {
        tree.find_by_path("acelp_prediction[0].lp_filter[0].tap[1].lp_coefficient")
            .unwrap()
            .value
            .clone()
    };
    assert_ne!(tap(&cold), tap(&warm));
    let last = "acelp_prediction[3].lp_filter[3].tap[1].lp_coefficient";
    assert_eq!(
        cold.find_by_path(last).unwrap().value,
        warm.find_by_path(last).unwrap().value
    );
}
