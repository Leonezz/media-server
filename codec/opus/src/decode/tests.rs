use std::num::NonZeroU8;

use super::*;
use crate::head::{AmbisonicsLayout, Q7_8Db};

// FFmpeg libopus, 10 ms VoIP at 24 kbit/s. The 440 Hz and 11 kHz
// input tones exercise both sides of the 8 kHz crossover.
pub(super) const HYBRID: &[u8] = &[
    112, 129, 167, 194, 83, 21, 95, 51, 17, 247, 220, 58, 114, 38, 32, 68, 217, 97, 130, 25, 90,
    212, 80, 83, 252, 244, 121, 130, 145, 28, 203, 152, 211, 211, 103, 252, 200, 250, 21,
];

// An independently encoded narrowband 10 ms SILK packet.
const NARROW: &[u8] = &[
    0, 0x83, 0xca, 0xbc, 0xc3, 0xe9, 0x95, 0xda, 0xd5, 0xa3, 0xd8, 0x4d, 0x48,
];

// Independent medium-band 10 ms stereo SILK packet, TOC included.
pub(super) const MB10_STEREO: &[u8] = &[
    0x24, 0xa7, 0x8c, 0x58, 0x68, 0x2a, 0x85, 0xe1, 0xc5, 0xa6, 0x95, 0xe4, 0x8f, 0x9a, 0xb5, 0xfd,
    0xc9, 0xcd, 0x68, 0x68, 0xbd, 0x06, 0xbe, 0xcb, 0x4e, 0xfb, 0x7b, 0x3d, 0x35,
];

fn mono() -> Decoder {
    Decoder::new(&OpusHead::mono_48k(0)).unwrap()
}

#[test]
fn missing_and_present_frames_share_one_packet_clock() {
    for (bytes, missing, real) in [
        (&[0xfa, 0, 0xff, 0xfe][..], 0, 1),
        (&[0xfa, 2, 0xff, 0xfe], 1, 0),
        (&[0xfb, 0x83, 2, 0, 0xff, 0xfe, 0xff, 0xfe], 1, 2),
    ] {
        let bytes = Bytes::copy_from_slice(bytes);
        let inspected = mono().inspect(bytes.clone(), InspectOptions::default());
        let decoded = mono().decode(bytes.clone()).unwrap();
        assert_eq!(inspected.parsed.unwrap(), decoded);
        assert_eq!(decoded.missing.len(), 1);
        let gap = &decoded.missing[0];
        assert_eq!(gap.index, missing);
        assert!(gap.bytes.is_empty());
        assert_eq!(gap.samples, missing * 960..(missing + 1) * 960);
        assert_eq!(decoded.gaps(), std::slice::from_ref(&gap.samples));
        let frame = decoded.frames.iter().find(|f| f.index == real).unwrap();
        assert_eq!(frame.samples, real * 960..(real + 1) * 960);
        let node = inspected
            .tree
            .find_by_path(&format!("frames[{real}].symbols"))
            .unwrap();
        assert_eq!(node.span.byte_range(), frame.bytes);
        let pcm = mono().decode_pcm(bytes).unwrap();
        assert!(pcm.frames.is_empty());
        assert_eq!(pcm.final_range, decoded.final_range);
        assert_eq!(pcm.samples, decoded.samples);
        assert_eq!(pcm.missing, decoded.missing);
    }
}

#[test]
fn a_one_byte_coded_frame_keeps_time_without_inventing_symbols() {
    for toc in [0x08, 0x70, 0xf8] {
        let report = mono().inspect(Bytes::from(vec![toc, 0]), InspectOptions::default());
        let packet = report.parsed.unwrap();
        assert!(packet.frames.is_empty());
        assert_eq!(packet.missing[0].bytes, 1..2);
        assert_eq!(packet.missing[0].samples, 0..packet.samples.len());
        assert_eq!(packet.final_range, 0);
        assert!(
            report
                .tree
                .find_by_path("frames.symbols.range_coded")
                .is_none()
        );
    }
}

fn player() -> PlayoutDecoder {
    PlayoutDecoder::new(&OpusHead::mono_48k(0)).unwrap()
}

#[test]
fn playout_requires_a_trusted_duration_and_never_substitutes_malformed_input() {
    for n in [0, 1, 119, 121, 5761, 5880, u32::MAX] {
        assert!(LostDuration::try_from(n).is_err());
    }
    let mut decoder = player();
    for n in [120, 360, 5760] {
        let lost = decoder.lost(n.try_into().unwrap(), &mut || false).unwrap();
        assert_eq!(lost.samples, vec![0.; n as usize]);
        assert_eq!(
            lost.gaps,
            [PlayoutGap {
                stream: 0,
                samples: 0..n as usize,
                source: GapSource::LostPacket,
                concealment: None
            }]
        );
    }
    let input = Bytes::from_static(NARROW);
    let first = decoder.decode(input.clone(), &mut || false).unwrap();
    assert_eq!(
        first.samples,
        mono().decode_pcm(input.clone()).unwrap().samples
    );
    assert!(first.gaps.is_empty());
    for invalid in [Bytes::new(), Bytes::from_static(&[0x03])] {
        assert!(matches!(
            decoder.decode(invalid, &mut || false),
            Err(DecodeError::Packet(_))
        ));
    }
    let gap = decoder
        .lost(480.try_into().unwrap(), &mut || false)
        .unwrap();
    assert!(gap.gaps[0].concealment.is_some());
    assert!(gap.samples.iter().any(|&v| v != 0.));
    let reset = decoder.decode(input, &mut || false).unwrap();
    assert_eq!(reset.samples, first.samples);
    let short = decoder
        .decode(Bytes::from_static(&[0, 1]), &mut || false)
        .unwrap();
    assert_eq!(
        short.gaps,
        [PlayoutGap {
            stream: 0,
            samples: 0..480,
            source: GapSource::ShortFrame {
                toc_offset: 0,
                index: 0,
                byte_offset: 1
            },
            concealment: None,
        }]
    );
    assert_eq!(short.samples, [0.; 480]);
    let empty = decoder
        .decode(Bytes::from_static(&[0]), &mut || false)
        .unwrap();
    assert!(empty.gaps[0].concealment.is_none());
}

#[test]
fn an_empty_middle_frame_keeps_both_real_neighbors_and_the_inspection_unchanged() {
    // Three 10 ms frames, VBR, with no coded payload for the middle one.
    let mut bytes = vec![0x03, 0x83, (NARROW.len() - 1) as u8, 0];
    bytes.extend_from_slice(&NARROW[1..]);
    bytes.extend_from_slice(&NARROW[1..]);
    let bytes = Bytes::from(bytes);
    let mut regular = mono();
    let measured = regular.decode_pcm(bytes.clone()).unwrap();
    let mut decoder = player();
    let report = decoder
        .decoder()
        .inspect(bytes.clone(), InspectOptions::default());
    let output = decoder.decode(bytes.clone(), &mut || false).unwrap();
    assert_eq!(measured.samples, report.parsed.unwrap().samples);
    assert_eq!(measured.gaps(), std::slice::from_ref(&(480..960)));
    assert!(measured.samples[480..960].iter().all(|&v| v == 0.));
    assert_eq!(output.gaps.len(), 1);
    let gap = &output.gaps[0];
    assert_eq!(
        gap.source,
        GapSource::EmptyFrame {
            toc_offset: 0,
            index: 1
        }
    );
    assert_eq!(gap.samples, 480..960);
    assert_eq!(gap.concealment.as_ref().unwrap().samples.start, 480);
    assert_eq!(output.samples.len(), 1440);
    assert_eq!(output.samples[..480], measured.samples[..480]);
    assert_eq!(output.samples[960..], measured.samples[960..]);
    assert_ne!(output.samples[480..960], measured.samples[480..960]);
    assert_eq!(
        decoder
            .decoder()
            .inspect(bytes.clone(), InspectOptions::default())
            .parsed
            .unwrap(),
        regular.decode(bytes).unwrap()
    );
}

#[test]
fn explicit_loss_and_framed_absence_share_one_budget_until_real_audio_resumes() {
    let input = Bytes::from_static(NARROW);
    for (warmup, budget) in [(1, 240), (2, 2880)] {
        let mut decoder = player();
        for _ in 0..warmup {
            decoder.decode(input.clone(), &mut || false).unwrap();
        }
        let start = LostDuration::try_from(budget - 120).unwrap();
        assert_eq!(start.samples_48k(), budget - 120);
        let lost = decoder.lost(start, &mut || false).unwrap();
        assert_eq!(
            lost.gaps[0].concealment.as_ref().unwrap().samples.len(),
            start.samples_48k() as usize
        );
        // Two adjacent empty SILK frames. Only the first 2.5 ms can still be filled.
        let empty = decoder
            .decode(Bytes::from_static(&[1]), &mut || false)
            .unwrap();
        assert_eq!(empty.gaps.len(), 2);
        assert_eq!(empty.gaps[0].concealment.as_ref().unwrap().samples, 0..120);
        assert_eq!(empty.gaps[1].samples, 480..960);
        assert!(empty.gaps[1].concealment.is_none());
        assert!(empty.samples[120..].iter().all(|&x| x == 0.));
        let after = decoder.lost(start, &mut || false).unwrap();
        assert!(after.gaps[0].concealment.is_none());
        assert!(after.samples.iter().all(|&x| x == 0.));
        let fresh = decoder.decode(input.clone(), &mut || false).unwrap();
        assert_eq!(
            fresh.samples,
            mono().decode_pcm(input.clone()).unwrap().samples
        );
        let renewed = decoder.lost(start, &mut || false).unwrap();
        assert!(renewed.gaps[0].concealment.is_some());
    }
}

#[test]
fn a_short_frame_breaks_the_burst_until_the_next_coded_signal() {
    let mut decoder = player();
    decoder
        .decode(Bytes::from_static(NARROW), &mut || false)
        .unwrap();
    let mixed = decoder
        .decode(Bytes::from_static(&[3, 0x83, 0, 1, 0xab]), &mut || false)
        .unwrap();
    assert!(mixed.gaps[0].concealment.is_some());
    assert_eq!(
        mixed.gaps[1].source,
        GapSource::ShortFrame {
            toc_offset: 0,
            index: 1,
            byte_offset: 4
        }
    );
    assert!(mixed.gaps[1..].iter().all(|g| g.concealment.is_none()));
    let mut bytes = vec![3, 0x83, 1, (NARROW.len() - 1) as u8, 0xab];
    bytes.extend_from_slice(&NARROW[1..]);
    let mixed = decoder.decode(bytes.into(), &mut || false).unwrap();
    assert_eq!(mixed.gaps.len(), 2);
    assert!(mixed.gaps[0].concealment.is_none());
    assert_eq!(
        mixed.gaps[1].concealment.as_ref().unwrap().samples.start,
        960
    );
}

#[test]
fn late_cancellation_rolls_back_predictors_and_the_remaining_concealment_budget() {
    let input = Bytes::from_static(NARROW);
    let start = || {
        let mut d = player();
        d.decode(input.clone(), &mut || false).unwrap();
        d
    };
    let lost = LostDuration::try_from(120).unwrap();
    for erased in [false, true] {
        let step = |d: &mut PlayoutDecoder, stop: &mut dyn FnMut() -> bool| {
            if erased {
                d.lost(lost, stop)
            } else {
                d.decode(input.clone(), stop)
            }
        };
        let mut calls = 0;
        step(&mut start(), &mut || {
            calls += 1;
            false
        })
        .unwrap();
        let mut actual = start();
        let mut reference = start();
        let result = step(&mut actual, &mut || {
            calls -= 1;
            calls == 0
        });
        assert!(matches!(result, Err(DecodeError::Cancelled)));
        let next = |d: &mut PlayoutDecoder| {
            d.decoder()
                .inspect(input.clone(), InspectOptions::default())
                .parsed
                .unwrap()
        };
        assert_eq!(next(&mut actual), next(&mut reference));
        let a = actual.lost(lost, &mut || false).unwrap();
        let b = reference.lost(lost, &mut || false).unwrap();
        assert_eq!(a.samples, b.samples);
        assert_eq!(a.gaps, b.gaps);
    }
}

#[test]
fn trailing_redundancy_keeps_the_celt_overlap_on_a_switch_to_hybrid() {
    // Two-byte trailing redundancy. Anchors are measured with libopus float.
    let mut decoder = mono();
    let mut low = vec![0x08];
    low.extend([0; 20]);
    let packet = decoder.decode(low.into()).unwrap();
    let transition = packet.frames[0].transition.as_ref().unwrap();
    assert_eq!(transition.position, TransitionPosition::End);
    assert_eq!(transition.entropy.bytes, 2);
    let hybrid = decoder.decode(Bytes::from_static(HYBRID)).unwrap();
    for (i, expected) in [
        (0, 0.0031715627),
        (43, -0.01557898),
        (59, -0.06732142),
        (62, -0.07855104),
    ] {
        assert!(
            (hybrid.samples[i] - expected).abs() < 2e-4,
            "sample {i}: {}",
            hybrid.samples[i]
        );
    }
}

fn mapped(mapping: OpusChannelMapping) -> OpusHead {
    OpusHead {
        output_channel_count: NonZeroU8::new(4).unwrap(),
        channel_mapping: mapping,
        output_gain: Q7_8Db(-6 * 256),
        ..OpusHead::mono_48k(0)
    }
}

fn pair(second: &[u8]) -> Bytes {
    // Appendix B length follows the first TOC, no delimiter on the last stream.
    let mut bytes = vec![NARROW[0], (NARROW.len() - 1) as u8];
    bytes.extend_from_slice(&NARROW[1..]);
    bytes.extend_from_slice(second);
    bytes.into()
}

#[test]
fn acn_projection_and_explicit_channel_maps_use_the_declared_gain_and_order() {
    use ChannelMapEntry::{DecodedChannel as Index, Silence};
    let layout = AmbisonicsLayout {
        order: 1,
        non_diegetic_stereo: false,
    };
    let stream_count = NonZeroU8::new(2).unwrap();
    let input = pair(HYBRID);
    let first = mono().decode(Bytes::from_static(NARROW)).unwrap();
    let second = mono().decode(Bytes::from_static(HYBRID)).unwrap();
    assert_eq!(first.final_range, 0x0544_0776);
    let map = vec![Index(1), Silence, Index(0), Index(1)];
    let projection = OpusChannelMapping::Family3ProjectionAmbisonics {
        layout,
        stream_count,
        coupled_count: 0,
        demixing_matrix_q15: vec![16384, 0, -16384, 8192, 0, 16384, 16384, 8192],
    };
    for mapping in [
        OpusChannelMapping::Family2Ambisonics {
            layout,
            stream_count,
            coupled_count: 0,
            mapping: map.clone(),
        },
        OpusChannelMapping::Family255Discrete {
            stream_count,
            coupled_count: 0,
            mapping: map,
        },
        projection,
    ] {
        let head = mapped(mapping);
        let mut decoder = Decoder::new(&head).unwrap();
        let outputs = |s| decoder.stream_outputs(s, None).collect::<Vec<_>>();
        if head.channel_mapping.family() == 3 {
            assert_eq!(outputs(0), [0, 2, 3]);
            assert_eq!(outputs(1), [1, 2, 3]);
        } else {
            assert_eq!(outputs(0), [2]);
            assert_eq!(outputs(1), [0, 3]);
        }
        assert!(outputs(usize::MAX).is_empty());
        assert!(decoder.stream_outputs(0, Some(usize::MAX)).next().is_none());
        let report = decoder.inspect(input.clone(), InspectOptions::default());
        assert!(report.tree.diagnostics.is_empty());
        let packet = decoder.decode(input.clone()).unwrap();
        assert_eq!(report.parsed.unwrap(), packet);
        assert_eq!(packet.final_range, first.final_range ^ second.final_range);
        assert_eq!(packet.frames[1].toc_offset, NARROW.len() + 1);
        assert_eq!(packet.samples.len(), 4 * 480);
        for (i, row) in packet.samples.as_chunks::<4>().0.iter().enumerate() {
            let a = first.samples[i];
            let b = second.samples[i];
            let expected = if head.channel_mapping.family() == 3 {
                [a * 0.5, b * 0.5, (b - a) * 0.5, (a + b) * 0.25]
            } else {
                [b, 0., a, b]
            };
            for (&actual, sample) in row.iter().zip(expected) {
                assert!((actual - sample * 10_f32.powf(-6. / 20.)).abs() < 1e-7);
            }
        }
    }
}

#[test]
fn concealed_components_are_projected_once_and_healthy_channels_do_not_change() {
    use ChannelMapEntry::{DecodedChannel as Index, Silence};
    let streams = NonZeroU8::new(2).unwrap();
    let maps = [
        OpusChannelMapping::Family255Discrete {
            stream_count: streams,
            coupled_count: 0,
            mapping: vec![Index(1), Silence, Index(0), Index(1)],
        },
        OpusChannelMapping::Family3ProjectionAmbisonics {
            layout: AmbisonicsLayout {
                order: 1,
                non_diegetic_stereo: false,
            },
            stream_count: streams,
            coupled_count: 0,
            demixing_matrix_q15: vec![16384, 0, -16384, 8192, 0, 16384, 16384, 8192],
        },
        OpusChannelMapping::Family255Discrete {
            stream_count: streams,
            coupled_count: 0,
            mapping: vec![Index(0); 4],
        },
    ];
    for mapping in maps {
        let head = mapped(mapping);
        let mut mixed = PlayoutDecoder::new(&head).unwrap();
        let mut control = Decoder::new(&head).unwrap();
        let mut a = mono();
        let mut b = player();
        let routed = mixed.decoder().stream_outputs(1, None).next().is_some();
        for second in [HYBRID, &[HYBRID[0]][..], HYBRID] {
            let packet = pair(second);
            let full = mixed.decode(packet.clone(), &mut || false).unwrap();
            let measured = control.decode_pcm(packet).unwrap();
            let first = a.decode_pcm(Bytes::from_static(NARROW)).unwrap().samples;
            let second = b
                .decode(Bytes::copy_from_slice(second), &mut || false)
                .unwrap();
            if second.gaps.is_empty() || !routed {
                assert!(full.gaps.is_empty());
                assert_eq!(full.samples, measured.samples);
                continue;
            }
            assert_eq!(full.gaps.len(), 1);
            let gap = &full.gaps[0];
            assert_eq!(gap.stream, 1);
            assert_eq!(
                gap.source,
                GapSource::EmptyFrame {
                    toc_offset: NARROW.len() + 1,
                    index: 0
                }
            );
            assert_eq!(gap.concealment, second.gaps[0].concealment);
            assert_ne!(full.samples, measured.samples);
            for (i, row) in full.samples.as_chunks::<4>().0.iter().enumerate() {
                let a = first[i];
                let b = second.samples[i];
                let expected = if head.channel_mapping.family() == 3 {
                    [a * 0.5, b * 0.5, (b - a) * 0.5, (a + b) * 0.25]
                } else {
                    [b, 0., a, b]
                };
                for (ch, &sample) in row.iter().enumerate() {
                    if !mixed.decoder().stream_outputs(1, None).any(|o| o == ch) {
                        assert_eq!(sample, measured.samples[i * 4 + ch]);
                    }
                    assert!((sample - expected[ch] * 10_f32.powf(-6. / 20.)).abs() < 1e-7);
                }
            }
        }
    }
}

#[test]
fn routed_stereo_columns_survive_projection_and_mid_mix_cancellation() {
    let head = mapped(OpusChannelMapping::Family3ProjectionAmbisonics {
        layout: AmbisonicsLayout {
            order: 1,
            non_diegetic_stereo: false,
        },
        stream_count: NonZeroU8::new(2).unwrap(),
        coupled_count: 1,
        // The second (uncoupled) stream is inaudible.
        demixing_matrix_q15: vec![16384, 0, -16384, 8192, 0, 16384, 16384, 8192, 0, 0, 0, 0],
    });
    let mut packet = vec![MB10_STEREO[0], (MB10_STEREO.len() - 1) as u8];
    packet.extend_from_slice(&MB10_STEREO[1..]);
    packet.push(NARROW[0]);
    let packet = Bytes::from(packet);
    let initial = Decoder::new(&head)
        .unwrap()
        .decode_pcm(packet.clone())
        .unwrap();
    let seeded = || {
        let mut d = PlayoutDecoder::new(&head).unwrap();
        let mixed = d.decode(packet.clone(), &mut || false).unwrap();
        assert!(mixed.gaps.is_empty());
        assert_eq!(mixed.samples, initial.samples);
        assert!(
            mixed
                .samples
                .as_chunks::<4>()
                .0
                .iter()
                .any(|row| row[0] != row[1])
        );
        d
    };
    let mut calls = 0;
    let duration = LostDuration::try_from(480).unwrap();
    let expected = seeded()
        .lost(duration, &mut || {
            calls += 1;
            false
        })
        .unwrap();
    assert_eq!(expected.gaps.len(), 1);
    assert_eq!(expected.gaps[0].stream, 0);
    assert!(
        expected
            .samples
            .as_chunks::<4>()
            .0
            .iter()
            .any(|row| row[0] != row[1])
    );
    // Abort at every cancellation point, including after the first
    // signal was filled and between projection columns.
    for stop in 1..=calls {
        let mut d = seeded();
        let mut at = 0;
        assert!(matches!(
            d.lost(duration, &mut || {
                at += 1;
                at == stop
            }),
            Err(DecodeError::Cancelled)
        ));
        let actual = d.lost(duration, &mut || false).unwrap();
        assert_eq!(actual.samples, expected.samples);
        assert_eq!(actual.gaps, expected.gaps);
    }
}

#[test]
fn a_rejected_second_stream_cannot_seed_concealment_and_a_new_layout_starts_cold() {
    let head = mapped(OpusChannelMapping::Family255Discrete {
        stream_count: NonZeroU8::new(2).unwrap(),
        coupled_count: 0,
        mapping: vec![ChannelMapEntry::DecodedChannel(0); 4],
    });
    let mut decoder = PlayoutDecoder::new(&head).unwrap();
    assert!(
        decoder
            .decode(pair(&[0xf8, 0xff, 0xfe]), &mut || false)
            .is_err()
    );
    let duration = LostDuration::try_from(480).unwrap();
    let absent = decoder.lost(duration, &mut || false).unwrap();
    assert_eq!(absent.gaps.len(), 1);
    assert!(absent.gaps[0].concealment.is_none());
    decoder.decode(pair(NARROW), &mut || false).unwrap();
    let warm = decoder.lost(duration, &mut || false).unwrap();
    assert_eq!(warm.gaps.len(), 1);
    assert!(warm.gaps[0].concealment.is_some());
    let mut stereo = PlayoutDecoder::new(&OpusHead::stereo_48k(0)).unwrap();
    let empty = stereo.lost(duration, &mut || false).unwrap();
    assert_eq!(empty.samples, [0.; 960]);
    assert!(empty.gaps[0].concealment.is_none());
    stereo
        .decode(Bytes::from_static(NARROW), &mut || false)
        .unwrap();
    let mono_toc = stereo.lost(duration, &mut || false).unwrap();
    assert_eq!(mono_toc.samples.len(), 960);
    assert!(mono_toc.samples.iter().any(|&v| v != 0.));
    assert!(
        mono_toc
            .samples
            .as_chunks::<2>()
            .0
            .iter()
            .all(|row| row[0] == row[1])
    );
}

#[test]
fn a_failed_second_stream_does_not_advance_the_first_one() {
    let head = mapped(OpusChannelMapping::Family255Discrete {
        stream_count: NonZeroU8::new(2).unwrap(),
        coupled_count: 0,
        mapping: vec![ChannelMapEntry::DecodedChannel(0); 4],
    });
    let mut decoder = Decoder::new(&head).unwrap();
    let mut reference = Decoder::new(&head).unwrap();
    for _ in 0..2 {
        // Different stream durations invalidate the entire access unit.
        assert!(decoder.decode(pair(&[0xf8, 0xff, 0xfe])).is_err());
        let sample = decoder.decode(pair(&[0x00])).unwrap();
        assert_eq!(sample, reference.decode(pair(&[0x00])).unwrap());
        assert_eq!(sample.missing.len(), 1);
        assert!(!sample.missing[0].affects_output);
        assert!(sample.gaps().is_empty());
    }
}

#[test]
fn syntax_and_history_omit_output_work_and_cancel_without_advancing_any_stream() {
    let mut decoder = mono();
    let input = Bytes::from_static(HYBRID);
    let full = decoder.inspect(input.clone(), InspectOptions::default());
    let syntax = decoder.inspect_syntax(input.clone(), InspectOptions::default(), &mut || false);
    syntax.parsed.unwrap();
    assert_eq!(syntax.tree.nodes.len(), full.tree.nodes.len());
    for (a, b) in syntax.tree.nodes.iter().zip(&full.tree.nodes) {
        assert_eq!((a.span, &a.value, a.status), (b.span, &b.value, b.status));
    }
    let mut checks = 0;
    let packet = Bytes::from_static(&[0xfb, 3, 0xff, 0xfe, 0xff, 0xfe, 0xff, 0xfe]);
    let cancelled = decoder.decode_with(packet.clone(), DecodeMode::Pcm, &mut || {
        checks += 1;
        checks == 3
    });
    assert!(matches!(cancelled, Err(DecodeError::Cancelled)));
    let history = decoder
        .decode_with(input.clone(), DecodeMode::History, &mut || false)
        .unwrap();
    let mut reference = mono();
    let decoded = reference.decode(input.clone()).unwrap();
    assert_eq!(history.final_range, decoded.final_range);
    assert!(history.frames.is_empty() && history.samples.is_empty());
    assert_eq!(
        decoder.decode(input.clone()).unwrap(),
        reference.decode(input).unwrap()
    );
    let limited = decoder
        .decode_with(
            packet.clone(),
            DecodeMode::Analysis {
                frames_per_stream: 1,
            },
            &mut || false,
        )
        .unwrap();
    let all = reference.decode(packet).unwrap();
    assert_eq!(limited.frames, all.frames[..1]);
    assert_eq!(limited.omitted_frames, 2);
    assert_eq!(limited.samples, all.samples);
    assert_eq!(limited.final_range, all.final_range);
}

#[test]
fn a_redundancy_length_cannot_relabel_consumed_silk_as_a_transition() {
    use wire_codec::{BitHit, NodeStatus, SyntaxValue};

    // Synthetic Hybrid frame declaring a 70-byte redundant tail after
    // SILK has already advanced well beyond the implied split point.
    let mut bytes = vec![
        96, 70, 227, 142, 248, 252, 186, 10, 100, 124, 29, 68, 211, 23, 228, 161, 156, 103, 227,
        24, 109, 255, 158, 148, 2, 52, 247, 5, 196, 172, 23, 75, 214, 140, 48, 165, 54, 110, 240,
        60, 235, 138, 171, 245, 123, 163, 157, 183, 10, 185, 212, 170, 239, 128, 144, 68, 161, 37,
        60, 18, 49, 232, 59, 143, 205, 124, 64,
    ];
    bytes.resize(91, 0);
    let input = Bytes::from(bytes);
    let report = mono().inspect(input.clone(), InspectOptions::default());
    for result in [report.parsed, mono().decode(input)] {
        let DecodeError::Frame {
            stream: 0,
            frame: 0,
            source,
        } = result.unwrap_err()
        else {
            panic!("expected a frame error")
        };
        assert!(matches!(
            *source,
            DecodeError::Invalid("redundancy overlaps the main frame")
        ));
    }
    let field = report
        .tree
        .find_by_path("transition[0].redundancy_size_minus_2")
        .unwrap();
    assert_eq!(field.value, SyntaxValue::UInt(68));
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.byte_range(), 66..67);
    assert_eq!(
        report.tree.node_at_bit(field.span.start),
        BitHit::Node(field.id)
    );
    assert!(
        report
            .tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == field.id && d.span == field.span)
    );
    assert!(
        report
            .tree
            .find_by_path("termination_and_padding")
            .is_none()
    );
}

#[test]
fn decode_trace_nodes_expose_silk_celt_range_and_switch_semantics() {
    let hybrid_report = mono().inspect(Bytes::from_static(HYBRID), InspectOptions::default());
    assert!(hybrid_report.parsed.is_ok());

    for (path, expected_citation) in [
        ("silk_channel_header[0].vad_flag", "RFC 6716 §4.2.3"),
        ("silk_frame[0].frame_type", "RFC 6716 §4.2.7.3"),
        ("silk_frame[0].gain_msb", "RFC 6716 §4.2.7.4"),
        ("silk_frame[0].nlsf_stage1_index", "RFC 6716 §4.2.7.5.1"),
        ("silk_frame[0].rate_level", "RFC 6716 §4.2.7.8.1"),
        ("celt_header[0].transient", "RFC 6716 §4.3.1"),
        ("celt_header[0].intra", "RFC 6716 §4.3.2.1"),
        ("coarse_energy[17].energy_residual", "RFC 6716 §4.3.2.1"),
        ("celt_allocation[0].spread", "RFC 6716 §4.3.4.3"),
        (
            "symbols.spectral_shape[18].pvq_codeword[0]",
            "RFC 6716 §4.3.4.2",
        ),
        (
            "raw_bits.spectral_shape[18].pvq_codeword",
            "RFC 6716 §4.3.4.2",
        ),
        ("raw_bits", "RFC 6716 §4.1.4"),
    ] {
        let node = hybrid_report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in hybrid tree"));
        let sem = node.semantics();
        assert!(sem.field.semantics.summary.is_some(), "{path}");
        assert_eq!(
            sem.refs().next().unwrap().citation(),
            expected_citation,
            "{path}"
        );
    }
    assert_eq!(
        hybrid_report
            .tree
            .find_by_path("coarse_energy[17].energy_residual")
            .unwrap()
            .desc
            .unit,
        Some("6 dB")
    );

    let silence_report = mono().inspect(
        Bytes::from_static(&[0xf8, 0xff, 0xfe]),
        InspectOptions::default(),
    );
    assert!(silence_report.parsed.is_ok());
    let silence_node = silence_report
        .tree
        .find_by_path("celt_header[0].silence")
        .unwrap();
    assert_eq!(
        silence_node.semantics().refs().next().unwrap().citation(),
        "RFC 6716 §4.3"
    );

    let mut low = vec![0x08];
    low.extend([0; 20]);
    let switch_report = mono().inspect(Bytes::from(low), InspectOptions::default());
    assert!(switch_report.parsed.is_ok());
    for path in ["transition[0].redundancy_position", "redundant_celt"] {
        let node = switch_report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path} in transition tree"));
        let sem = node.semantics();
        assert!(sem.field.semantics.summary.is_some(), "{path}");
        assert_eq!(
            sem.refs().next().unwrap().citation(),
            "RFC 6716 §4.5",
            "{path}"
        );
    }
}
