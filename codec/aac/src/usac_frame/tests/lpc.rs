use super::lpd::{acelp_blocks, lpd};
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

fn filters(frame: &UsacFrame) -> &[LpcFilter] {
    let LpdTail::Complete { lpc_data, .. } = &lpd(frame).tail else {
        panic!("missing LPC")
    };
    lpc_data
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
    }
}
