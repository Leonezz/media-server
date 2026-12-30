//! Hand-packed ACELP divisions. PCM checkpoints use FDK AAC 2.0.3
//! with DRC and limiter off, checked against libxaac 2fbadd5.
use super::*;
use crate::usac_frame::SynthesisEntry;
use wire_codec::{BitWrite, MsbBitWriter};

const SCE: &[u8] = &[0x31, 8, 0]; // 24 kHz
const ROLL_SCE: &[u8] = &[0x31, 8, 0xe6, 0, 0];

#[derive(Clone, Copy)]
enum Start {
    Initial,
    LongFac,
    ShortFac,
    Continued,
}

fn channel(w: &mut MsbBitWriter, n: usize, start: Start, stereo_word: Option<u64>, bass: bool) {
    // Four ACELP divisions. Use 20-bit innovation for SCE, 64-bit for CPE.
    let pair = stereo_word.is_some();
    let continued = matches!(start, Start::Continued);
    let fac = matches!(start, Start::LongFac | Start::ShortFac);
    w.write_bits(3, if pair { 5 } else { 0 }).unwrap();
    w.write_bits(5, 0).unwrap();
    w.write_bit(bass);
    w.write_bit(continued);
    w.write_bit(fac);
    for _ in 0..4 {
        w.write_bits(2, u64::from(pair)).unwrap();
        for i in 0..n / 256 {
            if i == 0 || (n == 1024 && i == 2) {
                w.write_bits(9, 2).unwrap();
            } else {
                w.write_bits(6, 3).unwrap();
            }
            w.write_bit(pair);
            if let Some(word) = stereo_word {
                w.write_bits(64, word).unwrap();
            } else {
                w.write_bits(20, 0).unwrap();
            }
            w.write_bits(7, if pair { 85 } else { 17 }).unwrap();
        }
    }
    const ZERO_PAIR: u64 = 0b1111_110_110;
    w.write_bits(18, ZERO_PAIR).unwrap(); // LPC4, absolute address 0
    if !continued {
        w.write_bits(11, (1 << 10) | ZERO_PAIR).unwrap();
    } // LPC0
    w.write_bits(11, (1 << 10) | ZERO_PAIR).unwrap(); // LPC2
    w.write_bits(5, 0b11000).unwrap(); // relative LPC1, LPC3
    if fac {
        let short = matches!(start, Start::ShortFac);
        w.write_bit(short);
        w.write_bits(7, 56).unwrap();
        w.write_bits(10, 0b10_00000000).unwrap(); // first FAC vector Q2 index 0
        w.write_bits((n / if short { 16 } else { 8 } / 8 - 1) as u32, 0)
            .unwrap();
    }
}

fn mono(n: usize, start: Start) -> Bytes {
    let mut w = MsbBitWriter::new();
    w.write_bits(2, 0b11).unwrap(); // independent even with a previous LPD core
    channel(&mut w, n, start, None, true);
    w.into_bytes()
}

fn pair(n: usize, start: Start, bass: bool) -> Bytes {
    let mut w = MsbBitWriter::new();
    w.write_bit(!matches!(start, Start::Continued));
    w.write_bits(2, 3).unwrap();
    for seed in [0, 0x7e49] {
        channel(&mut w, n, start, Some(seed), bass);
    }
    w.into_bytes()
}

#[test]
fn fac_spectra_use_an_unscaled_cosine_transform_for_both_window_lengths() {
    for n in [48, 64, 96, 128] {
        let mut input = vec![0.; n];
        input[1] = -4.;
        input[n - 1] = 3.;
        for (i, sample) in filterbank::fac_transform(&input).into_iter().enumerate() {
            let a = PI * (i as f64 + 0.5) / n as f64;
            let expected = -4. * (a * 1.5).cos() + 3. * (a * (n as f64 - 0.5)).cos();
            assert!((f64::from(sample) - expected).abs() < 1e-6);
        }
    }
}

#[test]
fn fac_residual_seeds_excitation_and_synthesis_at_both_frame_lengths() {
    for (n, clock, expected) in [
        (768, 0x30, [798, -19, 47, 100, 20, -22]),
        (1024, 0x31, [799, -14, 52, 110, 63, 11]),
    ] {
        let mut d = decoder(&[clock, 8, 0]);
        let first = d.decode(mono(n, Start::LongFac)).unwrap();
        let half = n / 2;
        assert_eq!(first.pcm.len(), n);
        assert!(first.pcm[..half - n / 8 - 12].iter().all(|&x| x == 0.));
        for (i, v) in [half - n / 8, half - 1, half, half + 1, half + 6, half + 34]
            .into_iter()
            .zip(expected)
        {
            check(first.pcm[i], v);
        }
        let next = d.decode(mono(n, Start::Continued)).unwrap();
        check(next.pcm[half], 66);
        check(next.pcm[half + 1], 136);
        let CoreEvidence::Acelp(ac) = &next.channels[0].core else {
            panic!()
        };
        let AcelpInput::Prediction(prior) = &ac.input else {
            panic!()
        };
        assert_eq!(prior.inputs_back, 1);
        assert_eq!(prior.bits, first.channels[0].bits);
        assert!(ac.bpf_control_info);
        assert_eq!(ac.core_pcm, next.pcm);
        assert_ne!(ac.excitation, ac.enhanced);
        assert_eq!(ac.synthesis.len(), n);
    }
}

#[test]
fn low_rate_bass_filter_reaches_the_leading_part_of_a_96_sample_fac() {
    let mut d = decoder(&[0x58, 8, 0]); // 8 kHz, 768 samples
    let first = d.decode_pcm(mono(768, Start::LongFac)).unwrap();
    for (i, v) in [
        (271, 2),
        (287, -3),
        (288, 794),
        (383, -17),
        (384, 31),
        (418, -11),
    ] {
        check(first[i], v);
    }
    let next = d.decode_pcm(mono(768, Start::Continued)).unwrap();
    check(next[0], 26);
    check(next[512], 28);
}

#[test]
fn sustained_maximum_gain_only_rolls_back_a_nonfinite_frame() {
    // 8 kHz, absolute and relative pitch addresses zero. Repeated maximum
    // pitch gain pushes energy above the f32 range before samples overflow.
    let loud = |continued: bool| {
        let mut w = MsbBitWriter::new();
        w.write_bits(13, 0x1800 | (u64::from(continued) << 1))
            .unwrap();
        for _ in 0..4 {
            w.write_bits(2, 0).unwrap();
            for width in [37, 34, 37, 34] {
                w.write_bits(width, (1 << 27) | 127).unwrap();
            }
        }
        w.write_bits(18, 0x3f6).unwrap();
        if !continued {
            w.write_bits(11, 0x7f6).unwrap();
        }
        w.write_bits(11, 0x7f6).unwrap();
        w.write_bits(5, 0x18).unwrap();
        w.into_bytes()
    };
    let mut d = decoder(&[0x59, 8, 0]);
    let mut reference = decoder(&[0x59, 8, 0]);
    for i in 0..19 {
        let bytes = loud(i != 0);
        let pcm = d.decode_pcm(bytes.clone()).unwrap();
        assert_eq!(pcm, reference.decode_pcm(bytes).unwrap());
    }
    assert!(matches!(
        d.decode(loud(true)),
        Err(DecodeError::NonFinite { channel: 0 })
    ));
    let retry = mono(1024, Start::Continued);
    assert_eq!(
        d.decode_pcm(retry.clone()).unwrap(),
        reference.decode_pcm(retry).unwrap()
    );
}

#[test]
fn separate_predictors_survive_pcm_only_reads_and_late_parse_failure() {
    // The fixed-point decoder and the floating reference differ by up to
    // two signed steps here, notably at left sample 13 of the 1024 run.
    for (n, clock, fdk, xaac) in [
        (
            768,
            0x30,
            [
                [337, 204],
                [924, 823],
                [291, 223],
                [1879, 1361],
                [-434, -312],
            ],
            [
                [336, 204],
                [924, 822],
                [290, 222],
                [1879, 1361],
                [-433, -311],
            ],
        ),
        (
            1024,
            0x31,
            [
                [339, 190],
                [959, 852],
                [383, 316],
                [2233, 1721],
                [-462, -335],
            ],
            [
                [339, 190],
                [959, 852],
                [381, 315],
                [2233, 1721],
                [-461, -335],
            ],
        ),
    ] {
        let cfg = &[clock, 0x10, 0x20];
        let start = pair(n, Start::Initial, true);
        let next = pair(n, Start::Continued, true);
        let mut d = decoder(cfg);
        let mut plain = decoder(cfg);
        assert_eq!(
            d.decode_pcm(start.clone()).unwrap(),
            plain.decode_pcm(start).unwrap()
        );
        assert!(matches!(
            d.decode(next.slice(..next.len() - 1)),
            Err(DecodeError::Syntax(_))
        ));
        let output = d.decode(next.clone()).unwrap();
        assert_eq!(output.pcm, plain.decode_pcm(next).unwrap());
        for (i, (fixed, float)) in [0, 1, 13, 200, 277]
            .into_iter()
            .zip(fdk.into_iter().zip(xaac))
        {
            for side in 0..2 {
                let actual = output.pcm[2 * i + side];
                check(actual, float[side]);
                assert!((actual * 32768. - f32::from(fixed[side] as i16)).abs() < 2.);
            }
        }
        for (side, channel) in output.channels.iter().enumerate() {
            let CoreEvidence::Acelp(ac) = &channel.core else {
                panic!()
            };
            assert!(
                ac.core_pcm
                    .iter()
                    .copied()
                    .eq(output.pcm.iter().skip(side).step_by(2).copied())
            );
        }
        let off = pair(n, Start::Continued, false);
        assert_eq!(
            d.decode_pcm(off.clone()).unwrap(),
            plain.decode(off).unwrap().pcm
        );
    }
}

#[test]
fn esbr_consumes_the_delayed_core_at_each_output_ratio() {
    for (config, n, out, first, second) in [
        (0x1a, 768, 2048, (1735, 1261), (628, 145)),
        (0x1b, 1024, 2048, (1735, 1256), (1223, 202)),
        (0x1c, 1024, 4096, (2890, 1281), (2127, 160)),
    ] {
        let mut d = decoder(&[config, 8, 0, 0x59, 0]);
        for (start, (index, expected)) in [(true, first), (false, second)] {
            let mut w = MsbBitWriter::new();
            w.write_bit(start);
            w.write_bit(true);
            if start {
                channel(&mut w, n, Start::LongFac, None, false);
                // FIXFIX with three tones, matching the SBR-only controls.
                w.write_bytes(&[0x82, 0, 1, 0x91, 0xd0, 5, 0xd9, 0x48, 1])
                    .unwrap();
            } else {
                channel(&mut w, n, Start::Continued, None, true);
                w.write_bits(53, 0xe000_0000_0000).unwrap();
            }
            let output = d.decode(w.into_bytes()).unwrap();
            let CoreEvidence::Acelp(ac) = &output.channels[0].core else {
                panic!()
            };
            assert_eq!(ac.core_pcm.len(), n);
            assert_eq!(output.pcm.len(), out);
            assert_eq!(output.sbr.len(), 1);
            check(output.pcm[index], expected);
        }
    }
}

// FDK AAC, cross-checked with libxaac. The short spectrum has energy
// in the last transform as well as the internal overlaps.
#[test]
fn switching_from_fd_uses_the_unwindowed_tail_and_the_actual_fac_length() {
    let short = &[
        0x12, 0x90, 0x7b, 0xc0, 0xcc, 0xe4, 0x0f, 0x21, 0x49, 0x50, 0x95, 0xb9, 0xd9, 0xcf, 0x06,
        0x33, 0x54,
    ][..];
    let long_start = &[0x94, 0x88, 0x10, 0x49, 0xe3, 0x6c][..];
    let kbd = &[0x94, 0x84, 0x10, 0x49, 0xe3, 0x6c][..];
    for (n, prefix, start, expected) in [
        (
            768,
            &[FIRST][..],
            Start::LongFac,
            [2210, 1725, 2485, 1143, 1025, 469],
        ),
        (
            1024,
            &[FIRST][..],
            Start::LongFac,
            [1657, 1217, 1976, 843, 769, 302],
        ),
        (
            768,
            &[kbd][..],
            Start::Initial,
            [2210, 1904, 1899, 1140, 1014, 448],
        ),
        (
            1024,
            &[kbd][..],
            Start::Initial,
            [1657, 1431, 1428, 845, 762, 317],
        ),
        (
            768,
            &[long_start, short][..],
            Start::ShortFac,
            [60, -409, 371, -385, -247, 102],
        ),
        (
            1024,
            &[long_start, short][..],
            Start::ShortFac,
            [46, -423, 362, -277, -57, -76],
        ),
        (
            768,
            &[long_start, short][..],
            Start::Initial,
            [60, -409, -410, -374, -250, -128],
        ),
        (
            1024,
            &[long_start, short][..],
            Start::Initial,
            [46, -311, -312, -283, -176, -104],
        ),
    ] {
        let clock = if n == 768 { 0x30 } else { 0x31 };
        let config = &[clock, 8, 0];
        let mut d = decoder(config);
        let mut plain = decoder(config);
        for packet in prefix {
            assert_eq!(decode(&mut d, packet), decode(&mut plain, packet));
        }
        let short = prefix.len() == 2;
        let wrong = if short {
            Start::LongFac
        } else {
            Start::ShortFac
        };
        assert!(matches!(
            d.decode(mono(n, wrong)),
            Err(DecodeError::Syntax(_))
        ));
        let current = d.decode(mono(n, start)).unwrap();
        assert_eq!(current.pcm, plain.decode_pcm(mono(n, start)).unwrap());
        let half = n / 2;
        let edge = half - n / if short { 16 } else { 8 };
        for (i, sample) in [0, edge - 1, edge, half - 1, half, half + 19]
            .into_iter()
            .zip(expected)
        {
            check(current.pcm[i], sample);
        }
        let CoreEvidence::Acelp(ac) = &current.channels[0].core else {
            panic!()
        };
        let AcelpInput::Overlap {
            prior: Some(prior),
            samples,
        } = &ac.input
        else {
            panic!()
        };
        assert_eq!(prior.inputs_back, 1);
        assert_eq!(prior.bits.start, 1);
        assert_eq!(samples.len(), half);
        assert!((samples[0] - current.pcm[0] * 32768.).abs() < 1e-3);
        let next = mono(n, Start::Continued);
        assert_eq!(
            d.decode_pcm(next.clone()).unwrap(),
            plain.decode_pcm(next).unwrap()
        );
    }
}

#[test]
fn stereo_transition_uses_each_reconstructed_channel_after_upmix() {
    let stereo = &[0x88, 0x07, 0xcb, 0xa4, 0x04, 0x9e, 0x36, 0xd4, 0x95, 0x80];
    for (n, clock, expected) in [
        (
            768,
            0x30,
            [[1828, 2591], [899, 1532], [1118, 1798], [496, 758]],
        ),
        (
            1024,
            0x31,
            [[1371, 1943], [651, 1119], [856, 1367], [301, 423]],
        ),
    ] {
        let mut d = decoder(&[clock, 0x10, 0x20]);
        let mut plain = decoder(&[clock, 0x10, 0x20]);
        assert_eq!(decode(&mut d, stereo), decode(&mut plain, stereo));
        let switch = pair(n, Start::Initial, true);
        let output = d.decode(switch.clone()).unwrap();
        assert_eq!(output.pcm, plain.decode_pcm(switch).unwrap());
        for (side, ch) in output.channels.iter().enumerate() {
            let CoreEvidence::Acelp(ac) = &ch.core else {
                panic!()
            };
            let AcelpInput::Overlap {
                prior: Some(prior),
                samples,
            } = &ac.input
            else {
                panic!()
            };
            assert_eq!(prior.inputs_back, 1);
            assert_eq!(samples.len(), n / 2);
            assert_eq!(samples[0], output.pcm[side] * 32768.);
        }
        let next = pair(n, Start::Continued, true);
        assert_eq!(
            d.decode_pcm(next.clone()).unwrap(),
            plain.decode(next).unwrap().pcm
        );
        for (i, pair) in [0, n / 2 - 3, n / 2, n - 1].into_iter().zip(expected) {
            check(output.pcm[2 * i], pair[0]);
            check(output.pcm[2 * i + 1], pair[1]);
        }
    }
}

#[test]
fn separate_windows_select_the_fac_length_per_channel_and_retry_atomically() {
    // Independent CPE, no common window. Empty EightShort on the left,
    // the OnlyLong spectrum of FIRST on the right.
    let fd = &[0x85, 0x25, 0x0f, 0xea, 0x40, 0x08, 0x24, 0xf1, 0xb6];
    let switch = |right| {
        let mut w = MsbBitWriter::new();
        w.write_bits(3, 7).unwrap();
        channel(&mut w, 1024, Start::ShortFac, Some(0), true);
        channel(&mut w, 1024, right, Some(0x7e49), true);
        w.into_bytes()
    };
    let mut d = decoder(&[0x31, 0x10, 0x20]);
    let mut plain = decoder(&[0x31, 0x10, 0x20]);
    assert_eq!(decode(&mut d, fd), decode(&mut plain, fd));
    assert!(matches!(
        d.decode_pcm(switch(Start::ShortFac)),
        Err(DecodeError::Syntax(_))
    ));
    let frame = d.decode(switch(Start::LongFac)).unwrap();
    assert_eq!(frame.pcm, plain.decode_pcm(switch(Start::LongFac)).unwrap());
    for (side, ch) in frame.channels.iter().enumerate() {
        let CoreEvidence::Acelp(ac) = &ch.core else {
            panic!()
        };
        let AcelpInput::Overlap { samples, .. } = &ac.input else {
            panic!()
        };
        if side == 0 {
            assert!(samples[..448].iter().all(|&x| x == 0.));
            assert!(samples[448].abs() > 1.);
        } else {
            assert!(samples[0].abs() > 1.);
        }
    }
}

#[test]
fn entropy_reset_does_not_replace_excitation_or_short_window_history() {
    let mut d = decoder(SCE);
    let continued = mono(1024, Start::Continued);
    for packet in [continued.clone(), mono(1024, Start::ShortFac)] {
        let frame =
            UsacFrame::decode_with_exact(packet.clone(), FrameContext::new(d.config())).unwrap();
        assert_eq!(
            frame.synthesis_entry(d.config()),
            Ok(SynthesisEntry::Dependent)
        );
        assert!(matches!(
            d.decode_pcm(packet),
            Err(DecodeError::MissingHistory { bit: 1 })
        ));
    }
    let start = mono(1024, Start::Initial);
    assert!(matches!(
        decoder(MONO).decode_pcm(start.clone()),
        Err(DecodeError::Limit(SynthesisLimit::Unsupported {
            bit: 1,
            tool: UnsupportedTool::AcelpRate
        }))
    ));
    d.decode_pcm(start).unwrap();
    assert!(matches!(
        d.decode_pcm(Bytes::from_static(FIRST)),
        Err(DecodeError::Limit(SynthesisLimit::Unsupported {
            tool: UnsupportedTool::CoreTransition,
            ..
        }))
    ));
    d.decode_pcm(continued.clone()).unwrap();
    d.reset();
    assert!(matches!(
        d.decode_pcm(continued),
        Err(DecodeError::MissingHistory { bit: 1 })
    ));
}

#[test]
fn embedded_acelp_primes_once_and_retains_physical_child_offsets() {
    let mut child = MsbBitWriter::new();
    child.write_bits(3, 0b101).unwrap();
    channel(&mut child, 1024, Start::LongFac, None, true);
    let child = child.into_bytes();
    let mut w = MsbBitWriter::new();
    w.write_bits(3, 0b110).unwrap(); // independent, explicit length
    w.write_bits(8, (child.len() + 3) as u64).unwrap();
    w.write_bits(8, 1).unwrap(); // unchanged config, no crossfade, one child
    w.write_bits(16, child.len() as u64).unwrap();
    w.write_bytes(&child).unwrap();
    w.write_bit(true);
    channel(&mut w, 1024, Start::Continued, None, true);
    let packet = w.into_bytes();
    let mut d = decoder(ROLL_SCE);
    let parsed =
        UsacFrame::decode_with_exact(packet.clone(), FrameContext::new(d.config())).unwrap();
    assert_eq!(
        parsed.synthesis_entry(d.config()),
        Ok(SynthesisEntry::PreRoll)
    );
    // A pending FD spectrum is syntax evidence, not an FD predecessor
    // for the first embedded child.
    let cold = FrameContext::new(d.config());
    let pending = UsacFrame::decode_with_exact(&[0x06, 0x40, 0x0b, 0xe8, 0xb8][..], cold).unwrap();
    let partial = pending.syntax_history(d.config()).unwrap();
    let ctx = cold.with_history(&partial);
    let recovered = UsacFrame::decode_with_exact(packet.clone(), ctx).unwrap();
    assert_eq!(recovered.synthesis_priming(ctx).unwrap().len(), 1);
    let mut plain = decoder(SCE);
    plain.decode_pcm(mono(1024, Start::LongFac)).unwrap();
    for back in [0, 1] {
        let measured = d.decode(packet.clone()).unwrap();
        assert_eq!(
            measured.pcm,
            plain.decode_pcm(mono(1024, Start::Continued)).unwrap()
        );
        let CoreEvidence::Acelp(ac) = &measured.channels[0].core else {
            panic!()
        };
        let AcelpInput::Prediction(prior) = &ac.input else {
            panic!()
        };
        assert_eq!(prior.inputs_back, back);
        if back == 0 {
            assert_eq!(prior.bits.start, 3 + 8 + 8 + 16 + 2);
            assert!(prior.bits.end <= measured.channels[0].bits.start);
        } else {
            assert_eq!(prior.bits, measured.channels[0].bits);
        }
    }
}
