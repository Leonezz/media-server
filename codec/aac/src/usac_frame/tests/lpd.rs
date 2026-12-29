use super::*;
use crate::usac_frame::Division::{Acelp, TcxLong, TcxMedium, TcxShort};

use wire_codec::{BitWrite, MsbBitWriter};

pub(super) fn lpd(frame: &UsacFramePrefix) -> &LpdPrefix {
    let CoreElement::Single(ChannelPrefix::LinearPrediction(data)) = &frame.core.element else {
        panic!("expected LPD SCE")
    };
    data
}

const ZERO_PAIR: u64 = 0b1111_110_110; // two escaped Q0 indices, Table 37

fn acelp(w: &mut MsbBitWriter, count: usize, width: u32) {
    w.write_bits(2, 3).unwrap();
    for i in 0..count {
        let bits = if i == 0 || (i == 2 && count == 4) {
            9
        } else {
            6
        };
        w.write_bits(bits, (1 << bits) - 1).unwrap();
        w.write_bit(true);
        w.write_bits(width, u64::MAX >> (64 - width)).unwrap();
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
            assert_eq!(frame.core.coded_data.start, end);
            span(&tree, "lpd_mode", 5, 10);
            span(&tree, "core_mode_last", 11, 12);
            span(&tree, "fac_data[0].code_book_indices[0].qn", 13, 14);
        }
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
            assert_eq!(division.mean_energy, 3);
            assert_eq!(division.subframes.len(), absolute.len());
            let mut pos = 15;
            for (index, (&wide, sf)) in absolute.iter().zip(&division.subframes).enumerate() {
                let expected = if wide {
                    PitchIndex::Absolute(511)
                } else {
                    PitchIndex::Relative(63)
                };
                assert_eq!(sf.acb_index, expected);
                assert!(sf.ltp_filtering_flag);
                assert_eq!(sf.icb_index, u64::MAX >> (64 - width));
                assert_eq!(sf.gains, 127);
                pos += if wide { 10 } else { 7 };
                span(
                    &tree,
                    &format!("acelp_coding[0].subframe[{index}].icb_index"),
                    pos,
                    pos + width,
                );
                pos += width + 7;
            }
            assert_eq!(frame.core.coded_data.start, end);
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
        }
    }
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
        assert_eq!(frame.core.coded_data, stop..bytes.len() * 8);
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
        assert!(tree.find_by_path("core.coded_data").is_none());
    }
}

#[test]
fn a_previous_tcx_cannot_signal_a_leading_fac_before_another_tcx() {
    let (tcx, _) = checked(MONO, TCX);
    let config = UsacConfig::decode_exact(MONO).unwrap();
    let ctx = FrameContext::new(&config).with_previous(&tcx);
    let (bytes, _) = schedule(25, b"LLLL", 1024);
    let (_, tree) = rejected_with(ctx, &bytes);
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
    assert_eq!(cold.core.coded_data.start, reset + 1);
}
