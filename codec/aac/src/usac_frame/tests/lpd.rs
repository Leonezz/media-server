use super::*;
use crate::usac_frame::Division::{Acelp, TcxLong, TcxMedium, TcxShort};

fn lpd(frame: &UsacFramePrefix) -> &LpdPrefix {
    let CoreElement::Single(ChannelPrefix::LinearPrediction(data)) = &frame.core.element else {
        panic!("expected LPD SCE")
    };
    data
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
        // Only two octets. Leading FAC prevents consuming more syntax.
        let bytes = 0xc01fu16 | (u16::from(code) << 6);
        let Some(row) = rows.get(usize::from(code)) else {
            let (_, tree) = rejected(MONO, &bytes.to_be_bytes());
            let field = tree.find_by_path("lpd_mode").unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(field.id, tree.diagnostics[0].node_id);
            assert!(tree.find_by_path("bpf_control_info").is_none());
            continue;
        };
        let (frame, tree) = checked(MONO, &bytes.to_be_bytes());
        let data = lpd(&frame);
        assert_eq!(u8::from(data.lpd_mode), code);
        let modes = data.lpd_mode.divisions().map(|v| match v {
            Acelp => b'A',
            TcxShort => b'S',
            TcxMedium => b'M',
            TcxLong => b'L',
        });
        assert_eq!(modes.as_slice(), row.as_bytes());
        assert_eq!(data.data, LpdData::LeadingFac);
        span(&tree, "lpd_mode", 5, 10);
        span(&tree, "core_mode_last", 11, 12);
        span(&tree, "core.coded_data", 13, 16);
    }
}

#[test]
fn acelp_uses_each_codebook_width_and_the_core_clock() {
    // One ACELP division followed by TCX. Stop at the transition FAC.
    // All codebook, filtering and gains bits are one, even across octets.
    let short = &[0x18, 0x08, 0x00][..];
    for (config, absolute) in [
        (MONO, &[true, false, true, false][..]),
        (short, &[true, false, false]),
    ] {
        for (code, width) in [20, 28, 36, 44, 52, 64].into_iter().enumerate() {
            let mut bytes = [0xff; 42];
            bytes[0] = 0xc0 | (code as u8) << 3;
            bytes[1] = 0xaf;
            let (frame, tree) = checked(config, &bytes);
            let lp = lpd(&frame);
            assert_eq!(u8::from(lp.acelp_core_mode), code as u8);
            assert_eq!(lp.lpd_mode.divisions(), [Acelp, TcxShort, Acelp, Acelp]);
            assert!(lp.bpf_control_info && lp.fac_data_present);
            assert_eq!(lp.core_mode_last, CoreMode::FrequencyDomain);
            let LpdData::Acelp(divisions) = &lp.data else {
                panic!()
            };
            let [division] = divisions.as_slice() else {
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
            assert_eq!(frame.core.coded_data, pos..336);
            let (_, truncated) = rejected(config, &bytes[..(pos - 7) / 8]);
            let node = truncated.get(truncated.diagnostics[0].node_id).unwrap();
            assert_eq!(node.status, NodeStatus::Truncated);
            assert_eq!(node.span.end.to_wire_bits(), ((pos - 7) / 8 * 8) as u64);
        }
    }
}

#[test]
fn independent_tcx_omits_the_reset_signal() {
    for (bytes, reset, stop) in [
        (&[0xd6, 0x53, 0x83][..], None, 23),
        (&[0x56, 0x53, 0x82, 0x7f], Some(false), 24),
        (&[0x56, 0x53, 0x83, 0x7f], Some(true), 24),
    ] {
        let (frame, tree) = checked(MONO, bytes);
        let header = lpd(&frame);
        assert_eq!(header.acelp_core_mode, AcelpCoreMode::Bits36);
        assert_eq!(header.lpd_mode.divisions(), [TcxLong; 4]);
        assert_eq!(
            header.data,
            LpdData::Tcx(TcxHeader {
                noise_factor: 3,
                global_gain: 65,
                arith_reset_flag: reset,
            })
        );
        span(&tree, "tcx_coding.noise_factor", 13, 16);
        span(&tree, "tcx_coding.global_gain", 16, 23);
        assert_eq!(
            tree.find_by_path("arith_reset_flag").is_some(),
            reset.is_some()
        );
        assert_eq!(frame.core.coded_data, stop..bytes.len() * 8);
    }
    // A dependent frame can't borrow its first arithmetic bit from the next AU.
    let (_, tree) = rejected(MONO, &[0x56, 0x53, 0x83]);
    assert_eq!(
        tree.find_by_path("core.coded_data").unwrap().status,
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
