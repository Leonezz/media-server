//! For n = 0..4119 write the two signed values in source(n) as s24le.
//! ffmpeg -v error -nostdin -f s24le -ar 48000 -ac 2 -i - -c:a alac
//!   -use_editlist 0 -map_metadata -1 -fflags +bitexact -flags:a +bitexact
//!   -movflags +faststart alac-stereo-24.m4a
use super::*;
use analyzer_playback::{AudioChannels, AudioSampleKind, AudioSharing, IntegerSample};

const STEREO: &[u8] = include_bytes!("../../../decode/tests/alac-stereo-24.m4a");

fn source(n: i32) -> [i32; 2] {
    let l = (n - 2048) * 3001;
    [l, l + (n % 197) * 181 - 8192]
}

fn normalized(range: std::ops::Range<i32>) -> Vec<f32> {
    range
        .flat_map(source)
        .map(|v| v as f32 / 8_388_608.)
        .collect()
}

#[test]
fn seeks_keep_native_samples_and_distinguish_mixed_high_bits_from_direct_low_bits() {
    let s = open(STEREO);
    let ids = track(&s, 1);
    assert_eq!(ids.len(), 2, "{:?}", s.diagnostics);
    let mut worker = playback().audio();
    for (index, start, end) in [(1, 4096, 4119), (0, 0, 4096), (1, 4096, 4119)] {
        let id = ids[index];
        let frame = s.frame(id).unwrap();
        let pcm = worker.decode_audio(&s, id).unwrap();
        assert_eq!(pcm.sample_rate, 48_000);
        assert_eq!(pcm.layout, ChannelLayout::stereo());
        assert_eq!(pcm.samples, normalized(start..end));
        assert!(pcm.gaps.is_empty());
        let a = pcm.analysis();
        let probe = a.probe.as_ref().unwrap();
        let regions = &probe.regions;
        assert_eq!(regions.len(), 5);
        let origin = frame.payload_range.start as u64 * 8;
        assert_eq!(regions[0].sources[0].bits.start, origin);
        assert_eq!(
            regions[0].channels,
            AudioChannels::routed([0, 1], AudioSharing::BlockHeader)
        );
        // First packet has independent lanes. Both residual streams feed
        // both outputs in the short tail. Low bits never cross channels.
        for ch in 0..2 {
            let high = if index == 0 {
                AudioChannels::Output(ch)
            } else {
                AudioChannels::routed([0, 1], AudioSharing::StereoDifference)
            };
            assert_eq!(regions[3 + ch].channels, high);
            assert_eq!(regions[3 + ch].sources.len(), 2);
            assert_eq!(regions[1 + ch].channels, AudioChannels::Output(ch));
            for (i, n) in (start..end).enumerate() {
                assert_eq!(
                    a.integer_sample(ch, i),
                    Some(IntegerSample {
                        value: source(n)[ch],
                        bits_per_sample: 24,
                        native_index: n as u64,
                    })
                );
                let page = a.region_page(Some(ch), Some(i), 0, 8);
                let expected = if index == 0 {
                    vec![0, 1 + ch, 3 + ch]
                } else {
                    vec![0, 1 + ch, 3, 4]
                };
                assert_eq!(page.indices, expected);
                assert_eq!(page.sample_codes.len(), expected.len() - 1);
                let low = &page.sample_codes[&(1 + ch)];
                assert_eq!(low.kind, AudioSampleKind::LowBits);
                let lo = regions[1 + ch].sources[0].bits.start + (i * 2 + ch) as u64 * 8;
                assert_eq!(low.sources[0].bits, lo..lo + 8);
                for &lane in &expected[2..] {
                    let e = &page.sample_codes[&lane];
                    assert!(e.samples.contains(&i));
                    assert_eq!(e.sources[0].frame_id, id);
                    assert!(regions[lane].sources[1].covers(&e.sources[0]));
                }
            }
        }
        for purpose in [AudioPurpose::Pcm, AudioPurpose::Verify] {
            let plain = worker
                .decode_request(&s, id, purpose, &mut || false)
                .unwrap();
            assert_eq!(plain.samples, pcm.samples);
            assert!(plain.probe.is_none());
        }
    }
    let clip = decode_audio_interval(
        playback().audio(),
        &s,
        ids[0],
        85_000..85_750,
        &false.into(),
    )
    .unwrap();
    assert_eq!(clip.samples, normalized(4080..4116));
}

#[test]
fn edits_affect_playout_but_do_not_renumber_native_samples() {
    let original = open(STEREO);
    let ids = track(&original, 1);
    let config_id = original.mp4_record(ids[0]).unwrap().config.unwrap();
    let cookie = &STEREO[original.frame(config_id).unwrap().byte_range.clone()];
    let config = [&[0u8; 4][..], cookie].concat();
    let packets: Vec<_> = ids
        .iter()
        .map(|&id| &STEREO[original.frame(id).unwrap().byte_range.clone()])
        .collect();
    let s = audio_movie(
        b"alac",
        b"alac",
        &[(1, 4096), (1, 23)],
        &[AudioChunk {
            channels: 2,
            sample_size: 16,
            config: &config,
            packets: &packets,
        }],
        Some((4071, 36)),
    );
    let ids = track(&s, 1);
    assert_eq!(
        s.mp4_record(ids[0]).unwrap().audible_samples(),
        Some(4071..4096)
    );
    assert_eq!(s.mp4_record(ids[1]).unwrap().audible_samples(), Some(0..11));
    let stop = AtomicBool::new(false);
    let clip = analyze_audio_context(playback().audio(), &s, ids[1], 1, &stop).unwrap();
    assert_eq!(clip.pcm.samples, normalized(4071..4107));
    assert_eq!(clip.frame_sample(24), Some((ids[0], 4095)));
    assert_eq!(clip.frame_sample(25), Some((ids[1], 0)));
    let a = playback()
        .audio()
        .decode_audio(&s, ids[1])
        .unwrap()
        .analysis();
    assert_eq!(a.integer_sample(1, 22).unwrap().native_index, 4118);
}

fn description(depth: u8, channels: u8) -> Vec<u8> {
    vec![
        0, 0, 0, 0, 0, 0, 16, 0, 0, depth, 40, 10, 14, channels, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0xbb, 0x80,
    ]
}

#[test]
fn a_shared_zero_run_and_a_broken_packet_do_not_cross_sample_boundaries() {
    // FFmpeg, 4096 mono s16le zeros at 48 kHz.
    const QUIET: &[u8] = &[
        0, 0, 0, 0, 0, 0x0f, 0x08, 1, 0, 0, 0, 0, 0, 0, 0, 0xff, 0x87, 0xff, 0xf0,
    ];
    let config = description(16, 1);
    let s = single_audio_chunk(
        b"alac",
        1,
        (b"alac", &config),
        4096,
        &[QUIET, &QUIET[..16], QUIET],
        None,
    );
    let ids = track(&s, 1);
    assert_eq!(ids.len(), 3);
    let mut worker = playback().audio();
    assert!(s.frame(ids[1]).unwrap().is_corrupted);
    assert!(worker.decode_audio(&s, ids[1]).is_err());
    for &id in &[ids[2], ids[0]] {
        for at in 1..=5 {
            let mut n = 0;
            assert!(matches!(
                worker.decode_request(&s, id, AudioPurpose::Analysis, &mut || {
                    n += 1;
                    n >= at
                }),
                Err(DecodeError::Cancelled)
            ));
        }
        let a = worker.decode_audio(&s, id).unwrap().analysis();
        let base = s.frame(id).unwrap().payload_range.start as u64 * 8;
        for i in [1, 512, 4095] {
            let page = a.region_page(Some(0), Some(i), 0, 8);
            let run = &page.sample_codes[&1];
            assert_eq!(run.kind, AudioSampleKind::ImplicitZero);
            assert_eq!(run.samples, 1..4096);
            assert_eq!(run.sources[0].bits, base + 120..base + 145);
            assert_eq!(a.integer_sample(0, i).unwrap().value, 0);
        }
    }
}

#[test]
fn multiple_descriptions_bind_each_verbatim_channel_to_its_own_precision_and_order() {
    use wire_codec::{BitWrite, MsbBitWriter};
    let packet = |width: u32, peak: i32| {
        let mut writer = MsbBitWriter::new();
        // Two samples per channel. One SCE then one CPE, each with its
        // own explicit count and no prediction or channel decorrelation.
        for (kind, values) in [
            (0, &[peak, peak - 1][..]),
            (1, &[-peak - 1, 7, -peak, -11][..]),
        ] {
            writer.write_bits(3, kind).unwrap();
            writer.write_bits(16, 0).unwrap();
            writer.write_bits(4, 9).unwrap();
            writer.write_bits(32, 2).unwrap();
            for &n in values {
                writer.write_signed(width, n.into()).unwrap();
            }
        }
        writer.write_bits(3, 7).unwrap();
        writer.into_bytes()
    };
    let cfg20 = description(20, 3);
    let mut cfg32 = description(32, 3);
    // ALACChannelLayoutInfo MPEG 3.0 B orders C L R.
    cfg32.extend(b"\0\0\0\x18chan\0\0\0\0\0\x71\0\x03\0\0\0\0\0\0\0\0");
    let raw20 = packet(20, 524_287);
    let raw32 = packet(32, i32::MAX);
    let s = audio_movie(
        b"alac",
        b"alac",
        &[(2, 2)],
        &[
            AudioChunk {
                channels: 2,
                sample_size: 16,
                config: &cfg20,
                packets: &[&raw20],
            },
            AudioChunk {
                channels: 2,
                sample_size: 16,
                config: &cfg32,
                packets: &[&raw32],
            },
        ],
        None,
    );
    let ids = track(&s, 1);
    assert_eq!(ids.len(), 2, "{:?}", s.diagnostics);
    assert_ne!(
        s.mp4_record(ids[0]).unwrap().config,
        s.mp4_record(ids[1]).unwrap().config
    );
    let mut worker = playback().audio();
    for (index, depth, peak) in [(1, 32, i32::MAX), (0, 20, 524_287), (1, 32, i32::MAX)] {
        let id = ids[index];
        let start = s.frame(id).unwrap().payload_range.start as u64 * 8;
        let pcm = worker.decode_audio(&s, id).unwrap();
        if index == 0 {
            assert_eq!(pcm.layout, ChannelLayout::discrete(3));
        } else {
            assert_eq!(
                pcm.layout,
                ChannelLayout::new([
                    Speaker::FrontCenter,
                    Speaker::FrontLeft,
                    Speaker::FrontRight
                ])
            );
            assert_eq!(pcm.samples[0], pcm.samples[3]);
        }
        let a = pcm.analysis();
        let width = u64::from(depth);
        for (i, values) in [[peak, -peak - 1, 7], [peak - 1, -peak, -11]]
            .into_iter()
            .enumerate()
        {
            for (ch, value) in values.into_iter().enumerate() {
                assert_eq!(
                    a.integer_sample(ch, i),
                    Some(IntegerSample {
                        value,
                        bits_per_sample: depth,
                        native_index: (index * 2 + i) as u64,
                    })
                );
                let page = a.region_page(Some(ch), Some(i), 0, 10);
                assert_eq!(page.sample_codes.len(), 1);
                let code = page.sample_codes.values().next().unwrap();
                assert_eq!(code.kind, AudioSampleKind::Verbatim);
                let offset = if ch == 0 {
                    55 + i as u64 * width
                } else {
                    110 + (2 + i * 2 + ch - 1) as u64 * width
                };
                assert_eq!(code.sources[0].bits, start + offset..start + offset + width);
            }
        }
    }
}

#[test]
fn decoder_reports_the_affected_record_and_preserves_the_typed_failure() {
    // A 16-bit low plane exhausts a 16-bit mono element. A 32-bit
    // compressed pair with no shift needs a 33-bit residual word.
    use analyzer_inputs::ingest::mp4::AlacSampleError;
    for (depth, channels, header, unsupported) in [
        (16, 1, [0, 0, 0x08], false),
        (32, 2, [0x20, 0, 0], true),
        (16, 1, [0x40, 0, 0], true),
    ] {
        let config = description(depth, channels);
        let s = single_audio_chunk(
            b"alac",
            channels,
            (b"alac", &config),
            4096,
            &[&header],
            None,
        );
        let id = track(&s, 1)[0];
        assert_eq!(s.frame(id).unwrap().is_corrupted, !unsupported);
        let failure = playback().audio().decode_audio(&s, id).unwrap_err();
        let error = match &failure {
            DecodeError::UnsupportedTrack(e) if unsupported => e,
            DecodeError::DecoderFailed(e) if !unsupported => e,
            _ => panic!("{failure:?}"),
        };
        assert_eq!(error.frame_id(), id);
        assert_eq!(error.stage(), "alac.decode");
        let cause = yams_diagnostics::find_source::<AlacSampleError>(&failure).unwrap();
        assert_eq!(cause.is_unsupported(), unsupported);
    }
}

#[test]
fn deep_inspection_distinguishes_unsupported_tools_from_invalid_headers() {
    use analyzer_core::InspectMessage;
    for (depth, channels, header, code) in [
        (32, 2, [0x20, 0, 0], "alac.residual_width"),
        (16, 1, [0x40, 0, 0], "alac.unsupported_element"),
    ] {
        let config = description(depth, channels);
        let original = single_audio_chunk(
            b"alac",
            channels,
            (b"alac", &config),
            4096,
            &[&header],
            None,
        );
        let id = track(&original, 1)[0];
        let unit = original.sub_units_of(id)[0];
        let read = playback().unit_inspector(&original, unit.id).unwrap();
        let view = read(&original, unit, None, &mut || false).unwrap();
        let Some(InspectMessage::Unsupported { summary, cause }) = view.error_message else {
            panic!("lost {code}")
        };
        assert_eq!(cause.code(), code);
        assert_eq!(summary, "Unsupported Apple Lossless feature");
    }
    let config = description(16, 1);
    let s = single_audio_chunk(b"alac", 1, (b"alac", &config), 4096, &[&[0, 0, 0x08]], None);
    let unit = s.sub_units_of(track(&s, 1)[0])[0];
    let read = playback().unit_inspector(&s, unit.id).unwrap();
    let view = read(&s, unit, None, &mut || false).unwrap();
    assert!(matches!(
        view.error_message,
        Some(InspectMessage::Invalid(_))
    ));
}

#[test]
fn an_unsupported_element_does_not_disguise_a_damaged_frame() {
    let config = description(16, 1);
    let original = single_audio_chunk(b"alac", 1, (b"alac", &config), 4096, &[&[0x40, 0, 0]], None);
    let id = track(&original, 1)[0];
    for propagated in [false, true] {
        let mut s = original.clone();
        let frame = &mut s.frames[id.0 as usize];
        frame.is_corrupted = !propagated;
        frame.is_error_propagated = propagated;
        let failure = playback().audio().decode_audio(&s, id).unwrap_err();
        assert!(
            matches!(failure, DecodeError::DecoderFailed(ref e) if e.frame_id()==id),
            "{failure:?}"
        );
    }
}

#[test]
fn a_valid_local_packet_never_overrides_external_damage() {
    let original = open(STEREO);
    let ids = track(&original, 1);
    let mut worker = playback().audio();
    for propagated in [false, true] {
        let mut s = original.clone();
        let id = ids[1];
        let frame = &mut s.frames[id.0 as usize];
        frame.is_corrupted = !propagated;
        frame.is_error_propagated = propagated;
        for purpose in [
            AudioPurpose::Analysis,
            AudioPurpose::Pcm,
            AudioPurpose::Verify,
        ] {
            let failure = worker
                .decode_request(&s, id, purpose, &mut || false)
                .unwrap_err();
            assert!(matches!(failure, DecodeError::DecoderFailed(e) if e.frame_id() == id));
        }
        let good = worker.decode_audio(&s, ids[0]).unwrap();
        assert_eq!(good.samples, normalized(0..4096));
    }
}
