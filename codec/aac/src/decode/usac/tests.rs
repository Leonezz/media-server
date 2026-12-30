//! Packed AU fixtures. Window/noise checkpoints use FDK AAC 2.0.3,
//! limiter and DRC disabled. Compare in signed 16-bit units. Synthesis
//! itself retains floating-point precision and returns the untrimmed frame.
mod acelp;
mod mixed;
mod mps;
mod pvc;
mod sbr;
mod stereo;
mod tcx;

fn fd_evidence(ch: &ChannelEvidence) -> &FdEvidence {
    let CoreEvidence::Fd(fd) = &ch.core else {
        panic!("expected frequency-domain channel")
    };
    fd
}

use super::*;
use crate::{
    mpeg4_configuration::usac_specific_config::ExtensionType, usac_frame::UnsupportedTool,
};
use std::{error::Error as _, f64::consts::PI};
use wire_codec::WireDecode;

const MONO: &[u8] = &[0x19, 0x08, 0];
const PAIR: &[u8] = &[0x19, 0x10, 0x20];
const FIRST: &[u8] = &[0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c];
const NEXT: &[u8] = &[0x14, 0x80, 0x17, 0xd1, 0x70];
const ROLL: &[u8] = &[0x19, 8, 0xe6, 0, 0];

fn decoder(config: &[u8]) -> Decoder {
    Decoder::try_new(&UsacConfig::decode_exact(config).unwrap()).unwrap()
}

fn decode(d: &mut Decoder, au: &[u8]) -> Vec<f32> {
    d.decode_pcm(Bytes::copy_from_slice(au)).unwrap()
}

fn check(value: f32, expected: i16) {
    let actual = value * 32768.;
    assert!(
        (actual - f32::from(expected)).abs() < 1.2,
        "{actual} vs {expected}"
    );
}

// A direct cosine sum for the first four lines. gain=164 and sine ramps.
fn power(q: [i32; 4]) -> [f64; 4] {
    q.map(|q| {
        let q = f64::from(q);
        q * q.abs().cbrt()
    })
}

fn long(n: usize, i: usize, q: [f64; 4]) -> f64 {
    let n = n as f64;
    let t = i as f64 + 0.5;
    let angle = PI / n * (t + n * 0.5);
    let raw = q
        .into_iter()
        .enumerate()
        .map(|(k, q)| q * ((k as f64 + 0.5) * angle).cos())
        .sum::<f64>();
    raw * (PI * t / (2. * n)).sin() * 2. / n
}

#[test]
fn a_failed_au_never_publishes_arithmetic_or_overlap_history() {
    for (cfg, n) in [(MONO, 1024), (&[0x18, 8, 0][..], 768)] {
        let mut d = decoder(cfg);
        assert!(matches!(
            d.decode_pcm(Bytes::from_static(NEXT)),
            Err(DecodeError::MissingHistory { .. })
        ));
        let a = decode(&mut d, FIRST);
        let err = d.decode_pcm(Bytes::from_static(&NEXT[..4])).unwrap_err();
        assert!(matches!(err, DecodeError::Syntax(_)));
        assert!(err.source().is_some() && err.diagnostic().is_some());
        let b = decode(&mut d, NEXT);
        assert_eq!((a.len(), b.len()), (n, n));
        for i in 0..n {
            let q = power([-13, 5, 0, 2]);
            let expected = long(n, n + i, q) + long(n, i, power([0, 1, -3, 0]));
            assert!((f64::from(a[i]) - long(n, i, q)).abs() < 1e-7);
            assert!((f64::from(b[i]) - expected).abs() < 1e-7);
        }
        d.reset();
        assert!(matches!(
            d.decode_pcm(Bytes::from_static(NEXT)),
            Err(DecodeError::MissingHistory { .. })
        ));
        assert_eq!(decode(&mut d, FIRST), a);
    }
}

#[test]
fn selected_measurements_match_pcm_across_window_switches_and_failures() {
    let start = &[0x94, 0x8c, 0x10, 0x49, 0xe3, 0x6c][..];
    let short = &[0x94, 0x94, 0x3f, 0x80][..];
    let stop = &[0x94, 0x98, 0x10, 0x49, 0xe3, 0x6c][..];
    for (config, n) in [(MONO, 1024), (&[0x18, 8, 0][..], 768)] {
        let mut plain = decoder(config);
        let mut analyzed = decoder(config);
        let mut prior = Vec::new();
        for (i, packet) in [FIRST, NEXT, start, start, short, stop, FIRST]
            .into_iter()
            .enumerate()
        {
            if i == 1 {
                assert!(analyzed.decode(Bytes::from_static(&NEXT[..4])).is_err());
            }
            let output = analyzed.decode(Bytes::copy_from_slice(packet)).unwrap();
            assert_eq!(output.pcm, decode(&mut plain, packet));
            let [
                ChannelEvidence {
                    bits,
                    core: CoreEvidence::Fd(ch),
                },
            ] = output.channels.as_slice()
            else {
                panic!("expected one channel")
            };
            let FdInput::Overlap {
                prior: overlap,
                windows,
            } = &ch.input
            else {
                panic!("expected transform overlap");
            };
            assert_eq!(
                overlap.as_ref().map(|p| &p.samples),
                (i > 0).then_some(&prior)
            );
            assert_eq!(ch.windowing == Windowing::StopStart, i == 3);
            if i == 3 {
                assert_eq!(ch.info.window_sequence, WindowSequence::LongStart);
            }
            assert_eq!(ch.spectrum.len(), n);
            assert_eq!(ch.quantized.len(), n);
            assert_eq!(ch.imdct.len(), 2 * n);
            assert_eq!(ch.windowed.len(), 2 * n);
            let support = match i {
                0 => 0,
                3..=5 => n * 9 / 16,
                _ => n,
            };
            let mut offset = 0;
            for span in windows {
                assert_eq!(span.samples.start, offset);
                assert_eq!(span.current[0].bits, *bits);
                assert_eq!(span.current[0].inputs_back, 0);
                for j in span.samples.clone() {
                    assert_eq!(!span.previous.is_empty(), j < support);
                    let tail = if j < support {
                        assert_eq!(span.previous[0].inputs_back, 1);
                        prior[j]
                    } else {
                        0.
                    };
                    assert_eq!(ch.windowed[j] + tail, output.pcm[j]);
                }
                offset = span.samples.end;
            }
            assert_eq!(offset, n);
            if i == 1 {
                assert_eq!(ch.quantized[..4], [0, 1, -3, 0]);
                assert_eq!(*bits, 1..38);
                assert_eq!(windows[0].previous[0].bits, 1..47);
                let samples = &overlap.as_ref().unwrap().samples;
                for j in 0..n {
                    let a = long(n, j, power([0, 1, -3, 0]));
                    let b = long(n, n + j, power([-13, 5, 0, 2]));
                    assert!((f64::from(ch.windowed[j]) - a).abs() < 1e-7);
                    assert!((f64::from(samples[j]) - b).abs() < 1e-7);
                }
            }
            prior = ch.windowed[n..].to_vec();
        }
    }
}

#[test]
fn a_late_lpd_channel_cannot_commit_the_first_channels_overlap() {
    let mut d = decoder(&[0x19, 0x40, 0x80, 0]);
    let mut mono = decoder(MONO);
    let first = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c, 0x52, 0x00, 0x41, 0x27, 0x8d, 0xb0,
    ];
    let next = &[0x14, 0x80, 0x17, 0xd1, 0x70, 0xa4, 0x00, 0xbe, 0x8b, 0x80];
    decode(&mut d, first);
    decode(&mut mono, FIRST);
    let err = d
        .decode_pcm(Bytes::from_static(&[
            0x80, 0x00, 0x04, 0x64, 0x00, 0x03, 0x00, 0xfd, 0xbf, 0xb0,
        ]))
        .unwrap_err();
    assert!(
        matches!(
            err,
            DecodeError::Limit(SynthesisLimit::Unsupported {
                bit: 21,
                tool: UnsupportedTool::LpdRate
            })
        ),
        "{err:?}"
    );
    let expected = decode(&mut mono, NEXT);
    let stereo = decode(&mut d, next);
    assert_eq!(stereo.len(), 2 * expected.len());
    for (&pair, sample) in stereo.as_chunks::<2>().0.iter().zip(expected) {
        assert_eq!(pair, [sample, sample]);
    }
}

#[test]
fn deferred_fd_tail_reproduces_every_symmetric_window() {
    use crate::decode::WindowShape::{KaiserBessel, Sine};
    use WindowSequence::{EightShort, LongStart, LongStop, OnlyLong};
    use Windowing::{Standard, StopStart};

    for n in [768, 1024] {
        let spectrum: Vec<_> = (0..n).map(|i| ((i * 137) % 101) as f32 - 50.).collect();
        for window in [
            Standard(OnlyLong),
            Standard(LongStart),
            Standard(EightShort),
            Standard(LongStop),
            StopStart,
        ] {
            for shape in [Sine, KaiserBessel] {
                let (raw, block) = filterbank::symmetric(&spectrum, window, Sine, shape);
                let half = window.outgoing_half(&raw, &block);
                assert_eq!(half.len(), n / 2);
                assert!(
                    window
                        .right_slope()
                        .tail_samples(&half, shape)
                        .eq(block[n..].iter().copied()),
                    "{n} {window:?} {shape:?}"
                );
            }
        }
    }
}

#[test]
fn mismatched_fd_slopes_use_the_short_side_without_losing_the_next_tail() {
    let start = &[0x94, 0x88, 0x10, 0x49, 0xe3, 0x6c][..];
    let start_kbd = &[0x94, 0x8c, 0x10, 0x49, 0xe3, 0x6c][..];
    let stop = &[0x94, 0x98, 0x10, 0x49, 0xe3, 0x6c][..];
    let stop_kbd = &[0x94, 0x9c, 0x10, 0x49, 0xe3, 0x6c][..];
    let short = &[0x94, 0x90, 0x3f, 0x80][..];
    // FDK AAC checkpoints inside the ramp. Each reference run has
    // matching slopes and the same spectra as the discontinuous run.
    for (config, n, checkpoints) in [
        (MONO, 1024, [363, 476, 692]),
        (&[0x18, 8, 0][..], 768, [483, 631, 922]),
    ] {
        for (i, (prior, next, regular_prior, regular_next)) in [
            (FIRST, stop_kbd, start_kbd, stop_kbd),
            (FIRST, short, start, short),
            (start, FIRST, start, stop),
        ]
        .into_iter()
        .enumerate()
        {
            let mut d = decoder(config);
            let mut control = decoder(config);
            decode(&mut d, prior);
            decode(&mut control, regular_prior);
            let output = d.decode(Bytes::copy_from_slice(next)).unwrap();
            assert_eq!(output.pcm, decode(&mut control, regular_next));
            check(output.pcm[n * 17 / 32], checkpoints[i]);
            let following = if next == short { stop } else { FIRST };
            assert_eq!(decode(&mut d, following), decode(&mut control, following));
        }
    }
}

#[test]
fn eight_short_between_two_long_windows_preserves_both_kbd_joins() {
    // A nonzero last transform and internal overlaps. The control uses
    // LONG_START and LONG_STOP with matching slopes and the same spectra.
    let start_kbd = &[0x94, 0x8c, 0x10, 0x49, 0xe3, 0x6c][..];
    let short_kbd = &[
        0x12, 0x94, 0x7b, 0xc0, 0xcc, 0xe4, 0x0f, 0x21, 0x49, 0x50, 0x95, 0xb9, 0xd9, 0xcf, 0x06,
        0x33, 0x54,
    ][..];
    let stop = &[0x94, 0x98, 0x10, 0x49, 0xe3, 0x6c][..];
    for (config, n, left, right) in [(MONO, 1024, -356, 194), (&[0x18, 8, 0][..], 768, -480, 262)] {
        let mut d = decoder(config);
        let mut control = decoder(config);
        decode(&mut d, FIRST);
        decode(&mut control, start_kbd);
        let a = decode(&mut d, short_kbd);
        assert_eq!(a, decode(&mut control, short_kbd));
        check(a[n * 17 / 32], left);
        let b = decode(&mut d, FIRST);
        assert_eq!(b, decode(&mut control, stop));
        check(b[n * 17 / 32], right);
        assert_eq!(decode(&mut d, FIRST), decode(&mut control, FIRST));
    }
}

#[test]
fn both_transform_lengths_resolve_stop_start_and_previous_shape() {
    // LONG_START, STOP_START, eight short windows with no active bands,
    // STOP_START again, LONG_STOP and ONLY_LONG. Every AU is independent.
    let start_kbd = &[0x94, 0x8c, 0x10, 0x49, 0xe3, 0x6c][..];
    let frames = [
        start_kbd,
        &[0x94, 0x88, 0x10, 0x49, 0xe3, 0x6c],
        &[0x94, 0x94, 0x3f, 0x80],
        start_kbd,
        &[0x94, 0x98, 0x10, 0x49, 0xe3, 0x6c],
        FIRST,
    ];
    for (cfg, n, points) in [
        (
            MONO,
            1024,
            [
                [-59, -352, -76, 23, 1441],
                [1823, 1544, 1116, 794, 1445],
                [1823, 1544, 1036, 832, 0],
                [0, 0, -42, 26, 1445],
                [1823, 1544, 1116, 794, 1445],
                [1496, 813, 828, 900, 1870],
            ],
        ),
        (
            &[0x18, 8, 0][..],
            768,
            [
                [-79, -470, -133, 42, 1922],
                [2431, 2057, 1551, 1019, 1927],
                [2431, 2057, 1440, 1087, 0],
                [0, 0, -55, 47, 1927],
                [2431, 2057, 1551, 1019, 1927],
                [1995, 1082, 1082, 1207, 2493],
            ],
        ),
    ] {
        let mut d = decoder(cfg);
        for (au, expected) in frames.into_iter().zip(points) {
            let pcm = decode(&mut d, au);
            assert_eq!(pcm.len(), n);
            for (i, v) in [n / 8, n / 3, n / 2 - 16, n / 2 + 4, 5 * n / 6]
                .into_iter()
                .zip(expected)
            {
                check(pcm[i], v);
            }
        }
    }
}

#[test]
fn noise_sequence_survives_independent_frames_and_zero_level() {
    // Band 22 starts at line 160. It is all zero before filling,
    // so noise_offset=20 adds four to its scalefactor.
    let active = &[0x94, 0x96, 0x81, 0x70, 0, 0, 0x1b, 0x0f, 0x80][..];
    let silent = &[0x94, 0x82, 0x81, 0x70, 0, 0, 0x1b, 0x0f, 0x80][..];
    let mut d = decoder(&[0x19, 8, 8]);
    for (first, expected) in [
        (active, [32, 19, 5, -64, -70, -77, -61, -77, -110]),
        (silent, [9, -3, -16, -34, -50, -67, -60, -79, -110]),
    ] {
        d.reset();
        let pcm = [first, active, active]
            .into_iter()
            .flat_map(|au| decode(&mut d, au))
            .collect::<Vec<_>>();
        for (i, v) in [256, 550, 700, 888, 1111, 1355, 1700, 2002, 2500]
            .into_iter()
            .zip(expected)
        {
            check(pcm[i], v);
        }
    }
}

#[test]
fn compressed_tns_filters_the_signalled_side_of_the_stereo_matrix() {
    // libxaac 1.41. One left filter, resolution three, compressed
    // taps +1 and -2. Only tns_on_lr differs. The right channel is
    // affected by this filter only when it runs before M/S.
    for (selector, expected) in [
        (
            0x05,
            [
                [-52, -48],
                [-1648, -1710],
                [2838, 2945],
                [1365, 1388],
                [395, 304],
            ],
        ),
        (
            0x25,
            [
                [-53, -131],
                [-1643, -548],
                [2830, 961],
                [1373, 1474],
                [402, 1610],
            ],
        ),
    ] {
        let pcm = decode(
            &mut decoder(PAIR),
            &[
                0x98, 0x07, selector, 0x22, 0xc4, 0x96, 0x04, 0x9e, 0x36, 0xd4, 0x95, 0x80,
            ],
        );
        assert_eq!(pcm.len(), 2048);
        // Derive the two-tap response directly from the transmitted
        // indices. This also checks every sample without PCM rounding.
        let k2 = (-2. * PI / 9.).sin();
        let k1 = (PI / 7.).sin() * (1. + k2);
        let filter = |mut v: [f64; 4]| {
            v[1] -= k1 * v[0];
            v[2] -= k1 * v[1] + k2 * v[0];
            v[3] -= k1 * v[2] + k2 * v[1];
            v
        };
        let m = power([-13, 5, 0, 2]);
        let s = power([0, 0, 1, 0]);
        let sum = |m: [f64; 4], sign: f64| std::array::from_fn(|i| m[i] + sign * s[i]);
        let (l, r) = if selector == 0x05 {
            (sum(filter(m), 1.), sum(filter(m), -1.))
        } else {
            (filter(sum(m, 1.)), sum(m, -1.))
        };
        for i in 0..1024 {
            assert!((f64::from(pcm[2 * i]) - long(1024, i, l)).abs() < 1e-7);
            assert!((f64::from(pcm[2 * i + 1]) - long(1024, i, r)).abs() < 1e-7);
        }
        for (i, [left, right]) in [55, 349, 682, 897, 1023].into_iter().zip(expected) {
            check(pcm[i * 2], left);
            check(pcm[i * 2 + 1], right);
        }
    }
}

#[test]
fn asymmetric_bands_keep_each_channels_own_tns_limit() {
    // An impulse on line 4 of the wider channel, no side information
    // above band 0 of the narrower one. Both share an order-2 filter.
    // libxaac 1.41 for both placements, FDK AAC 2.0.3 for post-M/S.
    for (au, expected) in [
        (
            &[
                0x98, 0x08, 0x0d, 0x2c, 0x49, 0x6a, 0xc6, 0x85, 0x75, 0x66, 0x00,
            ],
            [[86, 86], [-96, -96], [5, 5], [-51, -51]],
        ),
        (
            &[
                0x98, 0x08, 0x0d, 0xac, 0x49, 0x6a, 0xc6, 0x85, 0x75, 0x66, 0x00,
            ],
            [[86, 102], [-96, -157], [5, 205], [-51, -179]],
        ),
        (
            &[
                0x98, 0x04, 0x15, 0x2c, 0x49, 0x6a, 0xcc, 0xac, 0x68, 0x57, 0x00,
            ],
            [[86, -86], [-96, 96], [5, -5], [-51, 51]],
        ),
        (
            &[
                0x98, 0x04, 0x15, 0xac, 0x49, 0x6a, 0xcc, 0xac, 0x68, 0x57, 0x00,
            ],
            [[102, -86], [-157, 96], [205, -5], [-179, 51]],
        ),
    ] {
        let pcm = decode(&mut decoder(PAIR), au);
        for (i, [l, r]) in [349, 682, 897, 1023].into_iter().zip(expected) {
            check(pcm[2 * i], l);
            check(pcm[2 * i + 1], r);
        }
    }
}

#[test]
fn short_window_filters_and_grouped_scalefactors_use_different_indices() {
    // Two groups of four windows. Only window zero has TNS in the
    // second packet. The second group codes a scalefactor delta of -1.
    for (au, expected) in [
        (
            &[
                0x12, 0x90, 0x7b, 0xc0, 0xcc, 0xe4, 0x0f, 0x21, 0x49, 0x50, 0x95, 0xb9, 0xd9, 0xcf,
                0x06, 0x33, 0x54,
            ][..],
            [1300, 1356, 384, -376, -478, -243, -233, -367, -27, 53],
        ),
        (
            &[
                0x32, 0x90, 0x7b, 0xcb, 0x92, 0xc0, 0x03, 0x33, 0x90, 0x3c, 0x85, 0x25, 0x42, 0x56,
                0xe7, 0x67, 0x3c, 0x18, 0xcd, 0x50,
            ],
            [1298, 1423, 9, -71, -506, -243, -233, -367, -27, 53],
        ),
    ] {
        let mut d = decoder(MONO);
        decode(&mut d, &[0x94, 0x88, 0x10, 0x49, 0xe3, 0x6c]);
        let pcm = decode(&mut d, au);
        for (i, v) in [448, 478, 530, 576, 686, 795, 922, 956, 987, 1023]
            .into_iter()
            .zip(expected)
        {
            check(pcm[i], v);
        }
    }
}

#[test]
fn grouped_short_window_noise_uses_the_transform_specific_start_line() {
    // All six bands are zero before filling. The same payload crosses
    // a different fill threshold in 96- and 128-point windows.
    for (cfg, expected) in [
        (&[0x18, 8, 8], [84, -172, -127, 5, 74, -250, 81, 61, 68]),
        (&[0x19, 8, 8], [48, -205, -21, 88, -102, 145, -94, 151, 97]),
    ] {
        let mut d = decoder(cfg);
        decode(&mut d, &[0x94, 2, 8, 0]);
        let pcm = decode(
            &mut d,
            &[
                0x94, 0x12, 0x91, 0xbb, 0x80, 1, 0x81, 2, 4, 8, 0x10, 0x20, 0x40,
            ],
        );
        for (i, v) in (7..16).zip(expected) {
            check(pcm[pcm.len() * i / 16 + 25], v);
        }
    }
}

#[test]
fn rejected_outer_frame_does_not_commit_a_partially_primed_decoder() {
    // Two independent FD children followed by a TCX transition.
    let mut d = decoder(ROLL);
    let err = d
        .decode_pcm(Bytes::from_static(&[
            0xc1, 0xc0, 0x40, 0, 0xd0, 0xc8, 1, 4, 0x9e, 0x36, 0xc0, 0, 0x70, 0, 0, 0x11, 0x90, 0,
            0x0c, 3, 0xf6, 0xfe, 0xc0,
        ]))
        .unwrap_err();
    assert!(
        matches!(
            err,
            DecodeError::Limit(SynthesisLimit::Unsupported {
                bit: 123,
                tool: UnsupportedTool::LpdRate
            })
        ),
        "{err:?}"
    );
    assert!(d.history.is_none());
    assert!(matches!(
        d.decode_pcm(Bytes::from_static(&[6, 0x40, 0x0b, 0xe8, 0xb8])),
        Err(DecodeError::MissingHistory { .. })
    ));
}

#[test]
fn pre_roll_primes_once_never_emits_a_child_and_restarts_after_reset() {
    let mut d = decoder(ROLL);
    let first = &[0x86, 0x40, 0x08, 0x24, 0xf1, 0xb6];
    let empty = &[0x80, 0, 0];
    let ipf = &[
        0xc1, 0x20, 0x20, 0x00, 0xd0, 0xc8, 0x01, 0x04, 0x9e, 0x36, 0xc0, 0x00, 0x00,
    ];
    decode(&mut d, first);
    let tail = decode(&mut d, empty);
    assert!(tail.iter().any(|x| *x != 0.));
    assert_eq!(decode(&mut d, ipf), vec![0.; 1024]);
    d.reset();
    assert_eq!(decode(&mut d, ipf), tail);
    assert_eq!(decode(&mut d, empty), vec![0.; 1024]);

    // A dependent outer frame can use the arithmetic model of its child.
    d.reset();
    let packet = &[
        0x41, 0x20, 0x20, 0, 0xd0, 0xc8, 1, 4, 0x9e, 0x36, 0xc3, 0x20, 5, 0xf4, 0x5c,
    ];
    let mut reference = decoder(ROLL);
    decode(&mut reference, first);
    assert_eq!(
        decode(&mut d, packet),
        decode(&mut reference, &[6, 0x40, 0x0b, 0xe8, 0xb8])
    );
}

#[test]
fn pre_roll_fades_the_outer_output_once_per_channel_without_touching_history() {
    // Each outer AU and its single child have the same spectrum. The
    // controls carry the child directly, without an extension payload.
    for (config, first, entry, left, right) in [
        (
            ROLL,
            &[0x8a, 0x40, 8, 0x24, 0xf1, 0xb6][..],
            &[
                0xc1, 0x21, 0x20, 0, 0xd1, 0x48, 1, 4, 0x9e, 0x36, 0xc5, 0x20, 4, 0x12, 0x78, 0xdb,
                0,
            ][..],
            [0, 406, 796, 1487, 1496],
            None,
        ),
        (
            &[0x18, 0x10, 0xe6, 2, 0],
            &[
                0x82, 0x90, 2, 9, 0x3c, 0x6d, 0xa9, 8, 0x20, 0x93, 0xc6, 0xd8,
            ],
            &[
                0xc1, 0xe1, 0x20, 1, 0x90, 0x52, 0, 0x41, 0x27, 0x8d, 0xb5, 0x21, 4, 0x12, 0x78,
                0xdb, 1, 0x48, 1, 4, 0x9e, 0x36, 0xd4, 0x84, 0x10, 0x49, 0xe3, 0x6c,
            ],
            [0, 538, 1044, 1851, 1861],
            Some([0, 571, 1170, 2283, 2299]),
        ),
    ] {
        let mut control = decoder(config);
        decode(&mut control, first);
        let plain = decode(&mut control, first);
        let mut d = decoder(config);
        let out = d.decode(Bytes::copy_from_slice(entry)).unwrap();
        let fade = out.fade_in.unwrap();
        assert_eq!(fade.flag_bit, 15);
        let channels = out.channels.len();
        assert_eq!(fade.input, plain[..128 * channels]);
        for (index, &v) in plain.iter().enumerate() {
            let i = index / channels;
            assert_eq!(out.pcm[index], v * (i.min(128) as f32 / 128.));
        }
        // Independent FDK AAC checkpoints at both ends of the ramp.
        for (channel, expected) in [Some(left), right].into_iter().flatten().enumerate() {
            for (i, point) in [0, 32, 64, 127, 128].into_iter().zip(expected) {
                check(out.pcm[i * channels + channel], point);
            }
        }
        let next = d.decode(Bytes::copy_from_slice(entry)).unwrap();
        assert!(next.fade_in.is_none());
        assert_eq!(next.pcm, decode(&mut control, first));
        d.reset();
        assert_eq!(decode(&mut d, entry), out.pcm);
    }
}

#[test]
fn a_startup_fade_needs_no_child_and_creates_no_seek_history() {
    let packet = &[0xc0, 0x21, 0x05, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x00][..];
    let mut d = decoder(ROLL);
    let frame = UsacFrame::decode_with_exact(packet, FrameContext::new(d.config())).unwrap();
    assert_eq!(
        frame.synthesis_entry(d.config()),
        Ok(crate::usac_frame::SynthesisEntry::Initial)
    );
    let pcm = decode(&mut d, packet);
    for (i, point) in [(0, 0), (32, -20), (64, -77), (127, -287), (128, -292)] {
        check(pcm[i], point);
    }
}

#[test]
fn rejected_pre_roll_keeps_the_live_spectrum_and_overlap() {
    for (cfg, bad, expected) in [
        // A real configuration switch with applyCrossfade set.
        (
            ROLL,
            &[0xc0, 0xca, 0x30, 0x11, 0xcc, 0, 1, 0, 0, 0][..],
            UnsupportedTool::ConfigurationChange,
        ),
        // A fragment cannot supply a complete pre-roll decision.
        (
            &[0x19, 8, 0xe6, 8, 0],
            &[0xc0, 0x35, 0xb0, 0xc8, 1, 4, 0x9e, 0x36, 0xc0],
            UnsupportedTool::FragmentedPreRoll,
        ),
    ] {
        let first = &[0x86, 0x40, 0x08, 0x24, 0xf1, 0xb6];
        let dependent = &[6, 0x40, 0x0b, 0xe8, 0xb8];
        let mut control = decoder(cfg);
        let mut live = decoder(cfg);
        decode(&mut control, first);
        decode(&mut live, first);
        assert!(matches!(live.decode(Bytes::copy_from_slice(bad)),
          Err(DecodeError::Limit(SynthesisLimit::Unsupported{tool,..})) if tool == expected));
        assert_eq!(
            decode(&mut live, dependent),
            decode(&mut control, dependent)
        );
    }
}

#[test]
fn unsupported_transitions_and_configurations_do_not_return_partial_pcm() {
    for (cfg, au, tool) in [
        (
            MONO,
            &[0xc6, 0x50, 0, 0x30, 0x0f, 0xd8][..],
            UnsupportedTool::LpdRate,
        ),
        (MONO, &[0x8c, 0x80, 0x0c, 0x50, 0, 0], UnsupportedTool::Fac),
        (
            ROLL,
            &[0xc0, 0xca, 0x30, 0x11, 0xcc, 0x00, 0x00, 0x00, 0x00, 0x00],
            UnsupportedTool::ConfigurationChange,
        ),
        (
            &[0x19, 8, 0xe6, 8, 0],
            &[0xc0, 0x35, 0xb0, 0xc8, 1, 4, 0x9e, 0x36, 0xc0],
            UnsupportedTool::FragmentedPreRoll,
        ),
    ] {
        let mut d = decoder(cfg);
        let err = d.decode_pcm(Bytes::copy_from_slice(au)).unwrap_err();
        let DecodeError::Limit(limit @ SynthesisLimit::Unsupported { tool: actual, .. }) = err
        else {
            panic!("unexpected failure: {err:?}");
        };
        assert_eq!(actual, tool);
        assert_eq!(
            err.source().unwrap().downcast_ref::<SynthesisLimit>(),
            Some(&limit)
        );
        assert_eq!(err.diagnostic(), limit.diagnostic());
        assert!(d.history.is_none());
    }
    let cfg = UsacConfig::decode_exact(&[0x19, 0, 0, 0][..]).unwrap();
    assert!(matches!(
        Decoder::try_new(&cfg),
        Err(DecodeError::Limit(SynthesisLimit::Layout))
    ));
    let cfg = UsacConfig::decode_exact(&[0x19, 8, 0x86, 0x82, 0, 0][..]).unwrap();
    assert!(matches!(
        Decoder::try_new(&cfg),
        Err(DecodeError::Limit(SynthesisLimit::Extension(
            ExtensionType::UniDrc
        )))
    ));

    let cfg = UsacConfig::decode_exact(&[0x19, 8, 0x18][..]).unwrap();
    assert!(matches!(
        Decoder::try_new(&cfg),
        Err(DecodeError::Limit(SynthesisLimit::TimeWarp))
    ));
}

#[test]
fn lfe_has_no_mode_bit_and_cannot_disappear_from_output() {
    let mut d = decoder(&[0x19, 0x00, 0x46, 0x10]);
    let pcm = decode(&mut d, &[0xb2, 0x01, 0xc0, 0xfc, 0x92, 0x80]);
    assert_eq!(pcm.len(), 1024);
    assert!(pcm.iter().any(|x| *x != 0.));
}
