//! Stereo fixtures use regular USAC channel pairs. The standalone
//! cosine sums are independent of the FFT and the MDST implementation.
use super::*;

fn sample(pcm: &[f32], index: usize, expected: [i16; 2]) {
    check(pcm[2 * index], expected[0]);
    check(pcm[2 * index + 1], expected[1]);
}

#[test]
fn real_and_complex_prediction_reconstruct_both_directions() {
    let downmix = power([-13, 5, 0, 2]);
    let other = power([0, 0, 1, 0]);
    for (au, re, im, sign) in [
        (
            &[0x88, 0x07, 0xcb, 0xa4, 0x04, 0x9e, 0x36, 0xd4, 0x95, 0x80],
            0.2,
            0.,
            1.,
        ),
        (
            &[0x88, 0x07, 0xfa, 0xba, 0x40, 0x49, 0xe3, 0x6d, 0x49, 0x58],
            -0.1,
            0.2,
            -1.,
        ),
    ] {
        let pcm = decode(&mut decoder(PAIR), au);
        // Sine on both halves. The -1 bin mirrors bin 0 and bin 4
        // is inside the transform but outside the coded range.
        let residual: [f64; 4] = std::array::from_fn(|i| {
            let z = (downmix.get(i + 1).copied().unwrap_or(0.) - downmix[i.saturating_sub(1)]) / 2.;
            other[i] - re * downmix[i] - im * z
        });
        let l = std::array::from_fn(|i| downmix[i] + residual[i]);
        let r = std::array::from_fn(|i| sign * (downmix[i] - residual[i]));
        for i in 0..1024 {
            assert!((f64::from(pcm[2 * i]) - long(1024, i, l)).abs() < 1e-7);
            assert!((f64::from(pcm[2 * i + 1]) - long(1024, i, r)).abs() < 1e-7);
        }
    }
}

#[test]
fn full_band_mdst_reflects_the_highest_bin_for_current_and_previous_windows() {
    // 48 kHz, all 49 bands. In the first pair only line 1023 of the
    // downmix is nonzero. The second pair has zero spectra but refers
    // to that previous window. Values from independent FDK AAC decoding.
    let mut d = decoder(PAIR);
    let now = decode(
        &mut d,
        &[
            0x88, 0xc7, 0x80, 0x00, 0x00, 0x2b, 0x54, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1f,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x2f, 0x02, 0xea, 0x40, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x01, 0x80,
        ],
    );
    let prior = decode(
        &mut d,
        &[
            0x08, 0xc7, 0x80, 0x00, 0x00, 0x2c, 0xd5, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04,
            0x6a, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0xc0,
        ],
    );
    for (i, a, b) in [
        (512, [606, 606], [-188, 187]),
        (682, [688, 746], [-233, 12]),
        (896, [569, 828], [-129, -56]),
        (1023, [-425, -788], [20, -19]),
    ] {
        sample(&now, i, a);
        sample(&prior, i, b);
    }
}

#[test]
fn continuous_prediction_uses_the_live_window_instead_of_an_embedded_child() {
    use crate::usac_frame::UsacFrame;
    use wire_codec::{NodeStatus, WireInspectWith};

    let cfg = &[0x19, 0x10, 0xe6, 2, 0];
    let short = &[0x86, 7, 0xf8, 0, 0, 0];
    let roll = &[
        0x41, 0x00, 0x20, 0x00, 0xb0, 0x80, 0x20, 0x00, 0x00, 0x02, 0x01, 0xf7, 0x97, 0x49, 0x04,
        0x9e, 0x36, 0xd4, 0x9a, 0xc0,
    ];
    // The long child can prime the long outer pair on cold entry.
    let mut d = decoder(cfg);
    let cold = decode(&mut d, roll);
    d.reset();
    decode(&mut d, short);
    let error = d.decode_pcm(Bytes::copy_from_slice(roll)).unwrap_err();
    assert!(matches!(
        error,
        DecodeError::Syntax(AACCodecError::InvalidSyntax(_))
    ));
    let ctx =
        FrameContext::new(d.config()).with_synthesis_history(&d.history.as_ref().unwrap().syntax);
    let report = UsacFrame::inspect_slice_with(roll, ctx);
    assert!(matches!(
        report.parsed,
        Err(AACCodecError::InvalidSyntax(_))
    ));
    let field = report.tree.find_by_path("use_prev_frame").unwrap();
    assert_eq!(field.span.start.to_wire_bits(), 94);
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
    d.reset();
    assert_eq!(decode(&mut d, roll), cold);
}

#[test]
fn an_unselected_band_still_contributes_to_the_adjacent_mdst() {
    // Only the odd final band is predicted. The left impulse on line
    // seven stays unchanged. Its half-amplitude downmix induces a
    // residual on line eight. Gain 176 gives a scale of eight.
    for (code, sign) in [(0x96, -1.), (0x9e, 1.)] {
        let pcm = decode(
            &mut decoder(PAIR),
            &[0x88, 0x0f, code, 0xee, 0xc0, 0xe0, 0xc5, 0x60, 0x0c],
        );
        for i in 0..1024 {
            let t = i as f64 + 0.5;
            let angle = PI / 1024. * (t + 512.);
            let weight = 8. * (PI * t / 2048.).sin() / 512.;
            let pulse = weight * (7.5 * angle).cos();
            let residual = weight * 0.05 * (8.5 * angle).cos();
            assert!((f64::from(pcm[2 * i]) - pulse - residual).abs() < 1e-7);
            assert!((f64::from(pcm[2 * i + 1]) - sign * residual).abs() < 1e-7);
        }
    }
}

#[test]
fn temporal_deltas_clear_imaginary_and_unselected_history() {
    // Complex, real, complex in the other direction, disabled, then
    // complex. Each dependent AU reuses the preceding group's deltas.
    let mut d = decoder(PAIR);
    for (au, l, r) in [
        (
            &[0x88, 0x07, 0xfa, 0xca, 0x40, 0x49, 0xe3, 0x6d, 0x49, 0x58][..],
            -594,
            442,
        ),
        (
            &[0x08, 0x07, 0xee, 0xa9, 0x20, 0x93, 0xc6, 0xda, 0x93, 0x58],
            718,
            -865,
        ),
        (
            &[
                0x08, 0x07, 0xde, 0x5d, 0x24, 0x12, 0x78, 0xdb, 0x52, 0x6b, 0,
            ],
            768,
            -2362,
        ),
        (
            &[0x08, 0x07, 0x9f, 0x49, 0x04, 0x9e, 0x36, 0xd4, 0x9a, 0xc0],
            684,
            1447,
        ),
        (
            &[0x08, 0x07, 0xdd, 0x94, 0x90, 0x49, 0xe3, 0x6d, 0x49, 0xac],
            790,
            -534,
        ),
    ] {
        sample(&decode(&mut d, au), 349, [l, r]);
    }
}

#[test]
fn short_windows_chain_within_and_across_groups() {
    // Start, two groups of four short windows (sine -> KBD), then
    // two groups of two and six (KBD -> sine). The last frame has no
    // coded spectral energy and still uses the previous MDST input.
    let start = &[
        0x8a, 0x07, 0xdb, 0xaa, 0x40, 0x49, 0xe3, 0x6d, 0x48, 0x09, 0x3c, 0x6d, 0x80,
    ];
    let a = &[
        0x0d, 0x1e, 0xff, 0xb3, 0x2e, 0x52, 0x03, 0x33, 0x90, 0x3c, 0x85, 0x25, 0x42, 0x56, 0xe7,
        0x67, 0x3c, 0x18, 0xcd, 0x55, 0x20, 0x33, 0x39, 0x03, 0xc8, 0x52, 0x54, 0x25, 0x6e, 0x76,
        0x73, 0xc1, 0x8c, 0xd5, 0x00,
    ];
    let b = &[
        0x0c, 0x1b, 0xfe, 0xf5, 0x79, 0x29, 0x11, 0x81, 0x02, 0x04, 0x08, 0x10, 0x20, 0x54, 0x88,
        0xc0, 0x81, 0x02, 0x04, 0x08, 0x10, 0x20,
    ];
    for (cfg, first, second) in [
        (
            PAIR,
            [
                [6125, 322],
                [1272, 1601],
                [-503, 1241],
                [-2183, 1222],
                [-4046, 1203],
            ],
            [[-10856, 2440], [-104, 104]],
        ),
        (
            &[0x18, 0x10, 0x20],
            [
                [9717, 471],
                [7629, 1603],
                [4206, 1175],
                [1044, 1296],
                [-2388, 1341],
            ],
            [[-15036, 3544], [-133, 133]],
        ),
    ] {
        let mut d = decoder(cfg);
        decode(&mut d, start);
        let pcm = decode(&mut d, a);
        let step = pcm.len() / 32;
        for (index, exp) in [7, 9, 11, 13, 15].into_iter().zip(first) {
            sample(&pcm, index * step + 21, exp);
        }
        let pcm = decode(&mut d, b);
        for (index, exp) in [7, 9].into_iter().zip(second) {
            sample(&pcm, index * step + 21, exp);
        }
    }
}

#[test]
fn cold_kbd_and_stop_start_select_distinct_filters() {
    let mut d = decoder(PAIR);
    for (au, expected) in [
        (
            &[0x8b, 0x07, 0xda, 0x94, 0x80, 0x93, 0xc6, 0xda, 0x92, 0xb0][..],
            [-355, -361],
        ),
        (
            &[
                0x0a, 0x07, 0xfe, 0x65, 0x24, 0x12, 0x78, 0xdb, 0x52, 0x6b, 0x00,
            ],
            [1885, 1160],
        ),
        (
            &[
                0x0f, 0x07, 0xdf, 0x77, 0x49, 0x04, 0x9e, 0x36, 0xd4, 0x9a, 0xc0,
            ],
            [1263, -1782],
        ),
    ] {
        sample(&decode(&mut d, au), 349, expected);
    }
}

#[test]
fn mdst_keeps_the_coded_sequence_when_synthesis_shortens_the_ramp() {
    let mut d = decoder(&[0x31, 0x10, 0x20]);
    // Two KBD LONG_START channels followed by a common ONLY_LONG.
    // Switching the MDST to LONG_STOP as well changes both channels.
    decode(
        &mut d,
        &[
            0x85, 0x23, 0x04, 0x12, 0x78, 0xdb, 0x52, 0x30, 0x41, 0x27, 0x8d, 0xb0,
        ],
    );
    let pcm = decode(
        &mut d,
        &[0x88, 0x07, 0xda, 0x96, 0x00, 0x93, 0xc6, 0xda, 0xc2, 0xb0],
    );
    sample(&pcm, 944, [13822, 10876]);
}

#[test]
fn complex_prediction_after_a_mixed_pair_keeps_the_left_fd_window() {
    // KBD LONG_START on the left, a full-frame TCX on the right.
    // The common LONG_STOP has no previous downmix, but its MDST
    // still uses the left slope. Check both channels against FDK AAC.
    let mut d = decoder(&[0x31, 0x10, 0x20]);
    decode(
        &mut d,
        &[
            0xaa, 0x46, 0x08, 0x24, 0xf1, 0xb6, 0x19, 0x16, 0x10, 0xc0, 0x3f, 0x6f, 0xec,
        ],
    );
    let pcm = decode(
        &mut d,
        &[0x8e, 0x07, 0xda, 0x96, 0x00, 0x93, 0xc6, 0xda, 0xc2, 0xb0],
    );
    sample(&pcm, 933, [13838, 10649]);
}

#[test]
fn pairs_keep_distinct_history_and_reject_partial_advancement() {
    let mut joint = decoder(&[0x19, 1, 0, 0x12, 0x14, 0x51, 0]);
    let mut front = decoder(PAIR);
    let mut surround = decoder(PAIR);
    let initial = &[
        0x88, 7, 0xdb, 0x52, 2, 0x4f, 0x1b, 0x6a, 0x4a, 0xc2, 1, 0xf6, 0xea, 0x90, 0x12, 0x78,
        0xdb, 0x52, 0x56,
    ];
    let next = &[
        8, 7, 0xde, 0x5d, 0x24, 0x12, 0x78, 0xdb, 0x52, 0x6b, 8, 7, 0xfa, 0x6a, 0x92, 9, 0x3c,
        0x6d, 0xa9, 0x35, 0x80,
    ];
    decode(&mut joint, initial);
    decode(
        &mut front,
        &[0x88, 7, 0xdb, 0x52, 2, 0x4f, 0x1b, 0x6a, 0x4a, 0xc0],
    );
    decode(
        &mut surround,
        &[0x88, 7, 0xdb, 0xaa, 0x40, 0x49, 0xe3, 0x6d, 0x49, 0x58],
    );
    assert!(matches!(
        joint.decode_pcm(Bytes::copy_from_slice(&next[..20])),
        Err(DecodeError::Syntax(_))
    ));
    let pcm = decode(&mut joint, next);
    let a = decode(
        &mut front,
        &[8, 7, 0xde, 0x5d, 0x24, 0x12, 0x78, 0xdb, 0x52, 0x6b, 0],
    );
    let b = decode(
        &mut surround,
        &[8, 7, 0xfa, 0x6a, 0x92, 9, 0x3c, 0x6d, 0xa9, 0x35, 0x80],
    );
    assert_ne!(a, b);
    assert_eq!(pcm.len(), 4 * 1024);
    for (i, &v) in pcm.as_chunks::<4>().0.iter().enumerate() {
        assert_eq!(v, [a[2 * i], a[2 * i + 1], b[2 * i], b[2 * i + 1]]);
    }
    joint.reset();
    assert!(matches!(
        joint.decode_pcm(Bytes::from_static(next)),
        Err(DecodeError::MissingHistory { .. })
    ));
}
