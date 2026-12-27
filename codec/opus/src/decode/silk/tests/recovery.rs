//! Loss and successor must be decoded as a pair through the public
//! playout path. Reuse the independent SILK fixtures and PCM tolerance.
use super::{MB10_MONO, MB40_FEC, WB20, anchors};
use crate::decode::{DecodeError, GapFill, GapSource, LbrrChannels, LbrrInterval, PlayoutDecoder};
use crate::head::OpusHead;
use bytes::Bytes;

fn mono_intervals() -> Vec<LbrrInterval> {
    [0..960, 960..1920]
        .map(|samples| LbrrInterval {
            samples,
            channels: LbrrChannels::Mono,
        })
        .into()
}

#[test]
fn a_complete_mb40_loss_uses_the_carriers_redundancy_before_its_real_frames() {
    // Independent libopus 1.6.1 opus_decode_float reference: decode_fec=1,
    // then the same packet with decode_fec=0. Test cold and warm LP state.
    let packet = Bytes::from_static(MB40_FEC);
    for (warm, prior, current) in [
        (
            false,
            [248, -7583, -3138, -10742, 14728],
            [2795, -1371, -14798, -11187, 5988],
        ),
        (
            true,
            [-8054, -7469, -6487, -11248, 14670],
            [2770, -1343, -14813, -11186, 6005],
        ),
    ] {
        let mut player = PlayoutDecoder::new(&OpusHead::mono_48k(0)).unwrap();
        if warm {
            player
                .decode(Bytes::from_static(MB10_MONO), &mut || false)
                .unwrap();
        }
        let pair = player
            .decode_after_loss(1920.try_into().unwrap(), packet.clone(), &mut || false)
            .unwrap();
        assert_eq!(pair.lost.samples.len(), 1920);
        assert_eq!(pair.following.samples.len(), 1920);
        assert!(pair.following.gaps.is_empty());
        let [gap] = pair.lost.gaps.as_slice() else {
            panic!("one loss")
        };
        assert_eq!(gap.samples, 0..1920);
        assert_eq!(gap.source, GapSource::LostPacket);
        assert_eq!(
            gap.fill,
            GapFill::Lbrr {
                toc_offset: 0,
                bytes: 1..packet.len(),
                intervals: mono_intervals(),
            }
        );
        assert!(gap.concealment().is_none());
        for (pcm, reference) in [
            (&pair.lost.samples, prior),
            (&pair.following.samples, current),
        ] {
            let expected = [40, 100, 200, 960, 1919]
                .into_iter()
                .zip(reference)
                .collect::<Vec<_>>();
            anchors(pcm, &expected);
        }
    }
}

#[test]
fn protection_must_cover_the_exact_missing_interval_in_the_first_frame() {
    let head = OpusHead::mono_48k(0);
    // A second frame's LBRR protects the first frame *in this access unit*.
    let mut later = vec![0x32, 0];
    later.extend_from_slice(&MB40_FEC[1..]);
    for (duration, packet) in [
        (480, Bytes::from_static(MB10_MONO)),
        (960, Bytes::from_static(MB40_FEC)),
        (2880, Bytes::from_static(MB40_FEC)),
        (1920, Bytes::from(later)),
        (480, Bytes::from_static(crate::decode::tests::HYBRID)),
        (960, Bytes::from_static(&[0xf8, 0xff, 0xfe])),
    ] {
        let seeded = || {
            let mut player = PlayoutDecoder::new(&head).unwrap();
            player
                .decode(Bytes::from_static(MB10_MONO), &mut || false)
                .unwrap();
            player
        };
        let n = duration.try_into().unwrap();
        let mut split = seeded();
        let prior = split.lost(n, &mut || false).unwrap();
        let next = split.decode(packet.clone(), &mut || false).unwrap();
        let pair = seeded()
            .decode_after_loss(n, packet, &mut || false)
            .unwrap();
        assert!(!matches!(pair.lost.gaps[0].fill, GapFill::Lbrr { .. }));
        assert_eq!(prior.gaps, pair.lost.gaps);
        assert_eq!(prior.samples, pair.lost.samples);
        assert_eq!(next.gaps, pair.following.gaps);
        assert_eq!(next.samples, pair.following.samples);
    }
}

#[test]
fn an_unprotected_sibling_uses_its_own_fallback_before_output_mapping() {
    use crate::head::{ChannelMapEntry::DecodedChannel, OpusChannelMapping};
    use std::num::NonZeroU8;

    let mut head = OpusHead::stereo_48k(0);
    head.channel_mapping = OpusChannelMapping::Family255Discrete {
        stream_count: NonZeroU8::new(2).unwrap(),
        coupled_count: 0,
        mapping: vec![DecodedChannel(1), DecodedChannel(0)],
    };
    // A self-delimited 40 ms mono stream and a pair of 20 ms WB frames.
    let mut bytes = vec![MB40_FEC[0], (MB40_FEC.len() - 1) as u8];
    bytes.extend_from_slice(&MB40_FEC[1..]);
    bytes.push(0x49);
    bytes.extend_from_slice(&WB20[1..]);
    bytes.extend_from_slice(&WB20[1..]);
    let bytes = Bytes::from(bytes);
    let n = 1920.try_into().unwrap();
    let seeded = || {
        let mut player = PlayoutDecoder::new(&head).unwrap();
        player.decode(bytes.clone(), &mut || false).unwrap();
        player
    };
    let mut reference = seeded();
    let prior = reference.lost(n, &mut || false).unwrap();
    let current = reference.decode(bytes.clone(), &mut || false).unwrap();
    let pair = seeded()
        .decode_after_loss(n, bytes.clone(), &mut || false)
        .unwrap();
    assert_eq!(pair.lost.gaps.len(), 2);
    assert_eq!(
        pair.lost.gaps[0].fill,
        GapFill::Lbrr {
            toc_offset: 0,
            bytes: 2..MB40_FEC.len() + 1,
            intervals: mono_intervals(),
        }
    );
    assert_eq!(pair.lost.gaps[1], prior.gaps[1]);
    assert!(pair.lost.gaps[1].concealment().is_some());
    let mut mono = PlayoutDecoder::new(&OpusHead::mono_48k(0)).unwrap();
    let fec = Bytes::from_static(MB40_FEC);
    mono.decode(fec.clone(), &mut || false).unwrap();
    let both = mono.decode_after_loss(n, fec, &mut || false).unwrap();
    for (actual, protected, plain) in [
        (pair.lost, both.lost, prior),
        (pair.following, both.following, current),
    ] {
        for (i, row) in actual.samples.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!(*row, [plain.samples[i * 2], protected.samples[i]]);
        }
    }
    // Roll back even after a valid first recovery if the final TOC gives
    // the second stream a different duration.
    let mut bad = bytes.to_vec();
    bad.truncate(MB40_FEC.len() + 1);
    bad.extend_from_slice(WB20);
    let mut retry = seeded();
    assert!(
        retry
            .decode_after_loss(n, bad.into(), &mut || false)
            .is_err()
    );
    let retried = retry
        .decode_after_loss(n, bytes.clone(), &mut || false)
        .unwrap();
    let original = seeded()
        .decode_after_loss(n, bytes.clone(), &mut || false)
        .unwrap();
    assert_eq!(retried.lost.samples, original.lost.samples);
    assert_eq!(retried.following.samples, original.following.samples);
}

#[test]
fn cancelled_recovery_cannot_advance_either_packet() {
    let packet = Bytes::from_static(MB40_FEC);
    let n = 1920.try_into().unwrap();
    let player = || PlayoutDecoder::new(&OpusHead::mono_48k(0)).unwrap();
    let mut calls = 0;
    let reference = player()
        .decode_after_loss(n, packet.clone(), &mut || {
            calls += 1;
            false
        })
        .unwrap();
    for stop in 1..=calls {
        let mut current = player();
        let mut step = 0;
        let result = current.decode_after_loss(n, packet.clone(), &mut || {
            step += 1;
            step == stop
        });
        assert!(matches!(result, Err(DecodeError::Cancelled)));
        let retry = current
            .decode_after_loss(n, packet.clone(), &mut || false)
            .unwrap();
        assert_eq!(retry.lost.samples, reference.lost.samples);
        assert_eq!(retry.following.samples, reference.following.samples);
    }
}

#[test]
fn stereo_recovery_distinguishes_intended_mid_only_from_an_unprotected_side() {
    // Local libopus 1.6.1 VoIP, 10 ms stereo, independent modulated tones,
    // in-band FEC and 25% loss. NB at 25 kb/s and WB at 48 kb/s.
    const BOTH: &[u8] = &[
        0x04, 0xf7, 0xfd, 0x15, 0x0f, 0x09, 0x85, 0x67, 0xac, 0xa6, 0x19, 0x1d, 0x44, 0xa6, 0xdc,
        0xae, 0x47, 0xd6, 0xfb, 0x5e, 0x71, 0xb2, 0x47, 0xa0, 0xcc, 0x7b, 0xb5, 0xf9, 0x0d, 0x1d,
        0x7d, 0x9b, 0xae, 0x70, 0x58, 0xbf, 0x0c, 0x7d, 0xb2, 0xe0,
    ];
    const MID_ONLY: &[u8] = &[
        0x04, 0xc8, 0x03, 0x05, 0xe1, 0x32, 0x6b, 0xc4, 0xf7, 0xc1, 0x26, 0x8e, 0xc1, 0x54, 0xe7,
        0x32, 0x80, 0xac, 0xc9, 0x0e, 0x29, 0x3c, 0x94, 0x13, 0xaf, 0x13, 0x1c, 0x50, 0x82, 0xab,
        0x1b, 0xfd, 0x65,
    ];
    const MISSING_SIDE: &[u8] = &[
        0x44, 0xc7, 0x96, 0x09, 0x34, 0xea, 0x1c, 0x77, 0xc4, 0x17, 0x76, 0xa3, 0x50, 0x88, 0xeb,
        0x0e, 0x06, 0x22, 0xeb, 0xc4, 0x00, 0x50, 0xdc, 0x5f, 0x5b, 0x9e, 0x6b, 0x50, 0x87, 0x9f,
        0xac, 0x5e, 0xd8, 0x53, 0xdc, 0x7c, 0xa9, 0x73, 0xf0, 0xc2, 0x7c, 0x0a, 0x1b, 0xa2, 0x7c,
        0x64, 0xfb, 0x03, 0x17, 0x47, 0x0c, 0xd8, 0x55, 0xdb, 0x81, 0x38, 0xeb, 0x8b, 0xef, 0x61,
        0x71, 0x08, 0x05, 0x8d, 0x3f, 0x9f, 0x3a, 0xfa, 0xb3, 0xc8, 0xda, 0xe0, 0x60,
    ];
    let n = 480.try_into().unwrap();
    let player = || PlayoutDecoder::new(&OpusHead::stereo_48k(0)).unwrap();
    for (packet, channels, lost, current) in [
        (
            BOTH,
            LbrrChannels::MidSide,
            [179, 163, 270, 216, -607, -576, 2000, 2091, -3134, -2727],
            [-2930, -1394, 502, 973, 187, -1355, 371, 131, 2125, -4787],
        ),
        (
            MID_ONLY,
            LbrrChannels::MidOnly,
            [23, 23, -17, -17, 243, 243, -1700, -1700, 2833, 2833],
            [
                -2863, -2863, -2401, -2401, 3401, 3401, -2578, -2578, 3586, 3586,
            ],
        ),
    ] {
        let pair = player()
            .decode_after_loss(n, Bytes::from_static(packet), &mut || false)
            .unwrap();
        assert_eq!(
            pair.lost.gaps[0].fill,
            GapFill::Lbrr {
                toc_offset: 0,
                bytes: 1..packet.len(),
                intervals: vec![LbrrInterval {
                    samples: 0..480,
                    channels
                }],
            }
        );
        for (pcm, reference) in [
            (&pair.lost.samples, lost),
            (&pair.following.samples, current),
        ] {
            let expected = [70, 71, 128, 129, 360, 361, 644, 645, 942, 943]
                .into_iter()
                .zip(reference)
                .collect::<Vec<_>>();
            anchors(pcm, &expected);
        }
    }
    // A coded side precedes an explicit mid-only LBRR. RFC 6716
    // §4.2.7.2 requires zero side input to unmixing, not a concealed
    // residual from the previous packet. For this transition only,
    // reference anchors use libopus 1.6.1 with has_side forced false
    // for an explicit mid-only LBRR (silk/dec_API.c).
    let mut warm = player();
    warm.decode(Bytes::from_static(BOTH), &mut || false)
        .unwrap();
    let pair = warm
        .decode_after_loss(n, Bytes::from_static(MID_ONLY), &mut || false)
        .unwrap();
    anchors(
        &pair.lost.samples,
        &[
            (70, 344),
            (71, 960),
            (258, 82),
            (259, 80),
            (360, -2743),
            (361, -2759),
            (942, 2151),
            (943, 2151),
        ],
    );
    anchors(
        &pair.following.samples,
        &[
            (46, -1532),
            (47, -1532),
            (360, 3356),
            (361, 3356),
            (942, 3864),
            (943, 3864),
        ],
    );
    for packet in [MISSING_SIDE, &BOTH[..3]] {
        let packet = Bytes::copy_from_slice(packet);
        let normal = player().decode(packet.clone(), &mut || false).unwrap();
        let pair = player()
            .decode_after_loss(n, packet, &mut || false)
            .unwrap();
        assert_eq!(pair.lost.gaps[0].fill, GapFill::Unavailable);
        assert_eq!(pair.following.samples, normal.samples);
    }
}

#[test]
fn a_leading_celt_switch_rules_out_a_silk_only_loss_but_a_trailing_switch_does_not() {
    use crate::decode::{Decoder, TransitionPosition};
    // Two arithmetic terminations of the MB40 signal, followed by a
    // 5 ms CELT transition. Independently verified with libopus 1.6.1
    // using OPUS_GET_FINAL_RANGE on both complete 1920-sample outputs.
    for (last, position, range) in [
        (0x96, TransitionPosition::Beginning, 0x76d5_e200),
        (0x98, TransitionPosition::End, 0x02a4_b96d),
    ] {
        let mut bytes = MB40_FEC.to_vec();
        *bytes.last_mut().unwrap() = last;
        bytes.extend_from_slice(&[0, 0xff, 0xff]);
        let packet = Bytes::from(bytes);
        let head = OpusHead::mono_48k(0);
        let evidence = Decoder::new(&head).unwrap().decode(packet.clone()).unwrap();
        assert_eq!(evidence.final_range, range);
        assert_eq!(
            evidence.frames[0].transition.as_ref().unwrap().position,
            position
        );
        for warm in [false, true] {
            let seeded = || {
                let mut player = PlayoutDecoder::new(&head).unwrap();
                if warm {
                    player
                        .decode(Bytes::from_static(MB10_MONO), &mut || false)
                        .unwrap();
                }
                player
            };
            let duration = 1920.try_into().unwrap();
            let mut joined = seeded();
            let pair = joined
                .decode_after_loss(duration, packet.clone(), &mut || false)
                .unwrap();
            if position == TransitionPosition::End {
                assert!(matches!(pair.lost.gaps[0].fill, GapFill::Lbrr { .. }));
                continue;
            }
            let mut split = seeded();
            let lost = split.lost(duration, &mut || false).unwrap();
            let real = split.decode(packet.clone(), &mut || false).unwrap();
            assert_eq!(pair.lost.gaps, lost.gaps);
            assert_eq!(pair.lost.samples, lost.samples);
            assert_eq!(pair.following.samples, real.samples);
            let next = Bytes::from_static(MB10_MONO);
            assert_eq!(
                joined.decode(next.clone(), &mut || false).unwrap().samples,
                split.decode(next, &mut || false).unwrap().samples
            );
        }
    }
}

#[test]
fn an_unrouted_signal_is_checked_but_has_no_recovery_buffer() {
    use crate::decode::{Decoder, PacketMode};
    use crate::head::{AmbisonicsLayout, ChannelMapEntry, OpusChannelMapping};
    use std::num::NonZeroU8;
    let stream_count = NonZeroU8::new(2).unwrap();
    for mapping in [
        OpusChannelMapping::Family255Discrete {
            stream_count,
            coupled_count: 0,
            mapping: vec![ChannelMapEntry::DecodedChannel(1); 4],
        },
        OpusChannelMapping::Family3ProjectionAmbisonics {
            layout: AmbisonicsLayout {
                order: 1,
                non_diegetic_stereo: false,
            },
            stream_count,
            coupled_count: 0,
            demixing_matrix_q15: vec![0, 0, 0, 0, 16384, 0, -16384, 8192],
        },
    ] {
        let head = OpusHead {
            output_channel_count: NonZeroU8::new(4).unwrap(),
            channel_mapping: mapping,
            ..OpusHead::mono_48k(0)
        };
        let decoder = Decoder::new(&head).unwrap();
        let n = 1920.try_into().unwrap();
        for first in [MB40_FEC, &MB40_FEC[..2]] {
            let mut bytes = vec![first[0], (first.len() - 1) as u8];
            bytes.extend_from_slice(&first[1..]);
            bytes.extend_from_slice(MB40_FEC);
            let bytes = Bytes::from(bytes);
            let (_, candidate) = decoder
                .prepare(bytes.clone(), PacketMode::AfterLoss(n), &mut || false)
                .unwrap();
            assert_eq!(candidate.recovered.len(), 1);
            assert_eq!(candidate.recovered[0].stream, 1);
            let pair = PlayoutDecoder::new(&head)
                .unwrap()
                .decode_after_loss(n, bytes, &mut || false)
                .unwrap();
            assert_eq!(pair.lost.gaps.len(), 1);
            assert_eq!(pair.lost.gaps[0].stream, 1);
            assert!(pair.following.gaps.is_empty());
        }
        // Even though the first stream is inaudible, an impossible
        // Appendix B length must still reject the whole access unit.
        let mut valid = vec![MB40_FEC[0], (MB40_FEC.len() - 1) as u8];
        valid.extend_from_slice(&MB40_FEC[1..]);
        valid.extend_from_slice(MB40_FEC);
        let valid = Bytes::from(valid);
        let seeded = || {
            let mut player = PlayoutDecoder::new(&head).unwrap();
            player.decode(valid.clone(), &mut || false).unwrap();
            player
        };
        let mut retry = seeded();
        assert!(
            retry
                .decode_after_loss(n, Bytes::from_static(&[0x30, 0x7f, 0]), &mut || false)
                .is_err()
        );
        let actual = retry
            .decode_after_loss(n, valid.clone(), &mut || false)
            .unwrap();
        let expected = seeded()
            .decode_after_loss(n, valid.clone(), &mut || false)
            .unwrap();
        assert_eq!(actual.lost.gaps, expected.lost.gaps);
        assert_eq!(actual.lost.samples, expected.lost.samples);
        assert_eq!(actual.following.samples, expected.following.samples);
    }
}
