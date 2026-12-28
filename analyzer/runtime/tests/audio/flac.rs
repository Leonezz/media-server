//! FLAC in MP4. Pack the two values in `source` as little-endian signed
//! 24-bit PCM for n = 0..151, then encode with FFmpeg:
//! ffmpeg -f s24le -ar 48000 -ac 2 -i - -c:a flac -strict -2 -frame_size 64
//!   -ch_mode left_side -use_editlist 0 -fflags +bitexact -flags:a +bitexact
//!   -movflags +faststart flac-stereo-24.mp4
use super::*;
use analyzer_playback::{AudioChannels, AudioSampleKind, AudioSharing, IntegerSample};

const FLAC: &[u8] = include_bytes!("../../../decode/tests/flac-stereo-24.mp4");

fn source(n: i32) -> [i32; 2] {
    [n * 100_003 - 8_000_000, 7_500_001 - n * 97_003]
}

fn normalized(range: std::ops::Range<i32>) -> Vec<f32> {
    range
        .flat_map(source)
        .map(|v| v as f32 / 8_388_608.)
        .collect()
}

#[test]
fn flac_seeks_recover_original_integers_and_left_side_origins() {
    let s = open(FLAC);
    let ids = track(&s, 1);
    assert_eq!(ids.len(), 3);
    let mut worker = playback().audio();
    for (index, start, end) in [(2, 128, 151), (0, 0, 64), (1, 64, 128), (0, 0, 64)] {
        let id = ids[index];
        let frame = s.frame(id).unwrap();
        let pcm = worker.decode_audio(&s, id).unwrap();
        assert_eq!(pcm.sample_rate, 48_000);
        assert_eq!(pcm.layout, ChannelLayout::stereo());
        assert_eq!(pcm.samples, normalized(start..end));
        assert!(pcm.gaps.is_empty());
        let a = pcm.analysis();
        let probe = a.probe.as_ref().unwrap();
        assert_eq!(probe.regions.len(), 2);
        let left = &probe.regions[0];
        let side = &probe.regions[1];
        assert_eq!(
            left.channels,
            AudioChannels::routed([0, 1], AudioSharing::StereoDifference)
        );
        assert_eq!(side.channels, AudioChannels::Output(1));
        let header = &probe.sources[0];
        assert_eq!(header.frame_id, id);
        assert_eq!(header.bits.start, frame.payload_range.start as u64 * 8);
        assert_eq!(header.bits.end, left.sources[0].bits.start);
        assert_eq!(left.sources[0].bits.end, side.sources[0].bits.start);
        assert!(side.sources[0].bits.end <= frame.payload_range.end as u64 * 8 - 16);
        for (channel, expected) in [(0, vec![0]), (1, vec![0, 1])] {
            let page = a.region_page(Some(channel), Some(1), 0, 8);
            assert!(page.partial);
            assert_eq!(page.indices, expected);
            assert_eq!(page.sample_codes.len(), expected.len());
            for (i, n) in (start..end).enumerate() {
                let inputs = a.region_page(Some(channel), Some(i), 0, 2);
                assert_eq!(inputs.sample_codes.len(), expected.len());
                for &j in &expected {
                    let field = &inputs.sample_codes[&j];
                    assert!(field.samples.contains(&i));
                    assert_eq!(field.sources.len(), 1);
                    let src = &field.sources[0];
                    assert_eq!(src.frame_id, id);
                    assert!(probe.regions[j].sources[0].covers(src));
                    if index == 2 {
                        assert_eq!(field.kind, AudioSampleKind::Verbatim);
                        let width = 24 + j as u64;
                        let lo = probe.regions[j].sources[0].bits.start + 8 + width * i as u64;
                        assert_eq!(src.bits, lo..lo + width);
                    } else if i < 8 {
                        assert_eq!(field.kind, AudioSampleKind::WarmUp);
                    } else {
                        assert_eq!(field.kind, AudioSampleKind::RiceResidual);
                    }
                }
                assert_eq!(
                    a.integer_sample(channel, i),
                    Some(IntegerSample {
                        value: source(n)[channel],
                        bits_per_sample: 24,
                        native_index: n as u64,
                    }),
                );
            }
            assert_eq!(a.integer_sample(channel, a.samples_per_channel), None);
        }
        assert!(a.region_page(Some(0), None, 0, 2).sample_codes.is_empty());
        let shared = a.region_page(Some(1), Some(1), 0, 1);
        assert_eq!(shared.sample_codes.keys().copied().collect::<Vec<_>>(), [0]);
        let diff = a.region_page(Some(1), Some(1), shared.next_cursor.unwrap(), 1);
        assert_eq!(diff.sample_codes.keys().copied().collect::<Vec<_>>(), [1]);
        for purpose in [AudioPurpose::Pcm, AudioPurpose::Verify] {
            let plain = worker
                .decode_request(&s, id, purpose, &mut || false)
                .unwrap();
            assert_eq!(plain.samples, pcm.samples);
            assert!(plain.probe.is_none());
        }
    }
    let stop = AtomicBool::new(false);
    let c = analyze_audio_context(playback().audio(), &s, ids[1], 1, &stop).unwrap();
    assert_eq!(c.samples(), 151);
    assert_eq!(c.pcm.samples, normalized(0..151));
    assert_eq!(c.frame_sample(63), Some((ids[0], 63)));
    assert_eq!(c.frame_sample(64), Some((ids[1], 0)));
    assert_eq!(c.frame_sample(150), Some((ids[2], 22)));
    let clip = decode_audio_interval(playback().audio(), &s, ids[2], 1_000..3_000, &stop).unwrap();
    assert_eq!(clip.samples, normalized(48..144));
}

#[test]
fn flac_raw_and_implicit_zero_residuals_keep_their_distinct_bit_ranges() {
    use wire_codec::{
        BitWrite, MsbBitWriter,
        crc::{crc8_07, crc16_8005},
    };

    // Mono 16-bit, 48 kHz, one block of 16 samples. Fixed predictor of
    // order zero, two escape partitions with widths zero and three.
    let mut config = vec![
        0, 0, 0, 0, 0x80, 0, 0, 34, 0, 16, 0, 16, 0, 0, 0, 0, 0, 0, 0x0b, 0xb8, 0, 0xf0, 0, 0, 0,
        16,
    ];
    config.extend_from_slice(&[0; 16]);
    let mut packet = vec![0xff, 0xf8, 0x6a, 0x08, 0, 15];
    packet.push(crc8_07(0, &packet));
    let mut bits = MsbBitWriter::new();
    for (width, value) in [(8, 0x10), (2, 0), (4, 1), (4, 15), (5, 0), (4, 15), (5, 3)] {
        bits.write_bits(width, value).unwrap();
    }
    for value in [4, 5, 6, 7, 0, 1, 2, 3] {
        bits.write_bits(3, value).unwrap();
    }
    packet.extend_from_slice(&bits.into_bytes());
    packet.extend_from_slice(&crc16_8005(0, &packet).to_be_bytes());
    let s = single_audio_chunk(b"fLaC", 1, (b"dfLa", &config), 16, &[&packet], None);
    let id = track(&s, 1)[0];
    let start = s.frame(id).unwrap().payload_range.start as u64 * 8;
    let a = playback().audio().decode_audio(&s, id).unwrap().analysis();
    for i in 0..16 {
        let page = a.region_page(Some(0), Some(i), 0, 1);
        let code = &page.sample_codes[&0];
        let integer = a.integer_sample(0, i).unwrap();
        let origin = &code.sources[0];
        assert_eq!(origin.frame_id, id);
        if i < 8 {
            assert_eq!(integer.value, 0);
            assert_eq!(code.kind, AudioSampleKind::ImplicitZero);
            assert_eq!(code.samples, 0..8);
            assert_eq!(origin.bits, start + 74..start + 79);
        } else {
            let lo = start + 88 + (i - 8) as u64 * 3;
            assert_eq!(integer.value, i as i32 - 12);
            assert_eq!(code.kind, AudioSampleKind::RawResidual);
            assert_eq!(code.samples, i..i + 1);
            assert_eq!(origin.bits, lo..lo + 3);
        }
    }
}

fn stereo_packets() -> (Vec<u8>, Vec<&'static [u8]>) {
    let original = open(FLAC);
    let ids = track(&original, 1);
    // dfLa has a FullBox prefix outside the indexed native metadata record.
    let config_id = original.mp4_record(ids[0]).unwrap().config.unwrap();
    let meta = &FLAC[original.frame(config_id).unwrap().byte_range.clone()];
    let config = [&[0u8; 4][..], meta].concat();
    let packets: Vec<_> = ids
        .iter()
        .map(|&id| &FLAC[original.frame(id).unwrap().byte_range.clone()])
        .collect();
    (config, packets)
}

#[test]
fn flac_unconfirmed_short_tail_keeps_its_declared_time_without_claiming_pcm() {
    let (mut config, packets) = stereo_packets();
    // FullBox, metadata header, then STREAMINFO. The stream has no
    // declared total or MD5. A fragmented movie cannot prove a flat end.
    config[22..42].fill(0);
    let s = audio_movie(
        b"fLaC",
        b"dfLa",
        &[(2, 64), (1, 23)],
        &[AudioChunk {
            channels: 2,
            sample_size: 24,
            config: &config,
            packets: &packets,
        }],
        None,
    );
    let mut bytes = s.source.slice(0..s.source.len()).unwrap().to_vec();
    let moov = bytes.windows(4).position(|b| b == b"moov").unwrap() - 4;
    // The fixture's moov follows mdat. Append mvex/trex with track 1.
    bytes.extend(b"\0\0\0\x28mvex\0\0\0\x20trex");
    bytes.extend(
        [0u32, 1, 1, 64, 0, 0]
            .into_iter()
            .flat_map(u32::to_be_bytes),
    );
    let len = (bytes.len() - moov) as u32;
    bytes[moov..moov + 4].copy_from_slice(&len.to_be_bytes());
    let s = open(bytes);
    let ids = track(&s, 1);
    assert!(
        s.diagnostics
            .iter()
            .any(|d| d.code == "MP4_FLAC_BOUNDARY_UNKNOWN" && d.frame_id == Some(ids[2])),
        "{:?}",
        s.diagnostics
    );
    assert!(!s.frame(ids[2]).unwrap().is_corrupted);
    assert!(s.mp4_flac_sample(ids[2]).is_none());
    assert_eq!(
        s.queries()
            .container()
            .unwrap()
            .audible_samples(ids[2], 48_000),
        Some(0..0)
    );
    for &id in &ids {
        let c = analyze_audio_context(playback().audio(), &s, id, 1, &false.into()).unwrap();
        assert_eq!(c.skipped, 1);
        assert_eq!(c.samples(), 151);
        assert_eq!(c.pcm.gaps.as_slice(), std::slice::from_ref(&(128..151)));
        assert_eq!(c.frame_sample(127), Some((ids[1], 63)));
        assert!(c.span(ids[2]).is_none());
    }
}

#[test]
fn flac_edits_trim_playout_only_once_and_keep_the_untrimmed_selection() {
    let (config, packets) = stereo_packets();
    let s = audio_movie(
        b"fLaC",
        b"dfLa",
        &[(2, 64), (1, 23)],
        &[AudioChunk {
            channels: 2,
            sample_size: 24,
            config: &config,
            packets: &packets,
        }],
        Some((11, 99)),
    );
    let ids = track(&s, 1);
    assert_eq!(ids.len(), 3, "{:?}", s.diagnostics);
    assert_eq!(
        s.mp4_record(ids[0]).unwrap().audible_samples(),
        Some(11..64)
    );
    assert_eq!(s.mp4_record(ids[1]).unwrap().audible_samples(), Some(0..46));
    assert_eq!(s.mp4_record(ids[2]).unwrap().audible_samples(), Some(0..0));
    assert_eq!(s.mp4_flac_sample(ids[2]).unwrap().samples(), 128..151);
    let stop = AtomicBool::new(false);
    let shown = analyze_audio_context(playback().audio(), &s, ids[1], 1, &stop).unwrap();
    assert_eq!(shown.pcm.samples, normalized(11..110));
    assert_eq!(shown.frame_sample(0), Some((ids[0], 11)));
    assert_eq!(shown.frame_sample(98), Some((ids[1], 45)));
    let mut decoder = playback().audio();
    let first = decoder.decode_audio(&s, ids[0]).unwrap().analysis();
    assert_eq!(first.integer_sample(1, 0).unwrap().native_index, 0);
    let last = decoder.decode_audio(&s, ids[1]).unwrap().analysis();
    assert_eq!(last.integer_sample(0, 63).unwrap().native_index, 127);
}

#[test]
fn flac_cancel_and_crc_failure_cannot_publish_a_stale_measurement() {
    let s = open(FLAC);
    let ids = track(&s, 1);
    let mut worker = playback().audio();
    let good = worker.decode_audio(&s, ids[0]).unwrap();
    for at in 1..=4 {
        let mut n = 0;
        assert!(matches!(
            worker.decode_request(&s, ids[1], AudioPurpose::Analysis, &mut || {
                n += 1;
                n >= at
            }),
            Err(DecodeError::Cancelled)
        ));
    }
    let packet = s.frame(ids[1]).unwrap().payload_range.clone();
    let mut broken = FLAC.to_vec();
    broken[packet.end - 1] ^= 1;
    let damaged = open(broken);
    let target = damaged
        .frames
        .iter()
        .find(|f| f.payload_range == packet)
        .unwrap();
    assert!(target.is_corrupted);
    assert!(damaged.mp4_flac_sample(target.id).is_none());
    assert!(worker.decode_audio(&damaged, target.id).is_err());
    assert_eq!(worker.decode_audio(&s, ids[0]).unwrap(), good);
}

fn long_block(edit: Option<(u32, u32)>) -> AnalysisSession {
    // FFmpeg -ar 48000 -ac 1 -c:a flac -frame_size 57600. One block of
    // constant signed 16-bit samples (1357). The two pieces are the dfLa
    // payload and the complete frame, including both CRCs.
    let config = &[
        0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x22, 0xe1, 0x00, 0xe1, 0x00, 0x00, 0x00, 0x0d,
        0x00, 0x00, 0x0d, 0x0b, 0xb8, 0x00, 0xf0, 0x00, 0x00, 0xe1, 0x00, 0x95, 0x45, 0x3a, 0x37,
        0xda, 0x25, 0xbd, 0x0a, 0x9b, 0x34, 0xe2, 0xbf, 0xbe, 0xb4, 0x9a, 0x36,
    ];
    let packet = &[
        0xff, 0xf8, 0x7a, 0x08, 0x00, 0xe0, 0xff, 0x77, 0x00, 0x05, 0x4d, 0xd6, 0xc4,
    ];
    single_audio_chunk(b"fLaC", 1, (b"dfLa", config), 57_600, &[packet], edit)
}

#[test]
fn flac_a_single_block_can_cover_an_interval_more_than_one_second_after_its_pts() {
    let s = long_block(None);
    let id = track(&s, 1)[0];
    assert_eq!(s.audio_duration_us(id), Some(1_200_000));
    let a = playback().audio().decode_audio(&s, id).unwrap().analysis();
    let page = a.region_page(Some(0), Some(57_599), 0, 1);
    let code = &page.sample_codes[&0];
    assert_eq!(code.kind, AudioSampleKind::Constant);
    assert_eq!(code.samples, 0..57_600);
    let base = s.frame(id).unwrap().payload_range.start as u64 * 8;
    assert_eq!(code.sources[0].bits, base + 72..base + 88);
    let read = |interval| {
        decode_audio_interval(
            playback().audio(),
            &s,
            id,
            interval,
            &AtomicBool::new(false),
        )
    };
    let tail = read(1_100_000..1_200_000).unwrap();
    assert_eq!(tail.samples.len(), 4_800);
    assert!(tail.samples.iter().all(|v| *v == 1_357. / 32_768.));
    assert!(matches!(
        read(1_100_000..1_200_100),
        Err(AudioContextError::IncompleteInterval { .. })
    ));
    assert!(matches!(
        read(1_300_000..1_400_000),
        Err(AudioContextError::IncompleteInterval { .. })
    ));
}

fn long_pair(edit: Option<(u32, u32)>, damage_tail: bool) -> AnalysisSession {
    long_pair_with_tail(edit, damage_tail, 57_600)
}

fn long_pair_with_tail(edit: Option<(u32, u32)>, damage_tail: bool, tail: u32) -> AnalysisSession {
    // Two blocks encoded as above, optionally damaging the second CRC-16.
    let config = &[
        0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x22, 0xe1, 0x00, 0xe1, 0x00, 0x00, 0x00, 0x0d,
        0x00, 0x00, 0x0d, 0x0b, 0xb8, 0x00, 0xf0, 0x00, 0x01, 0xc2, 0x00, 0x21, 0xa3, 0xd6, 0xf3,
        0x14, 0xab, 0xe8, 0xf3, 0x97, 0xbb, 0x1f, 0x2b, 0x9d, 0x98, 0x6b, 0x43,
    ];
    let first = &[
        0xff, 0xf8, 0x7a, 0x08, 0x00, 0xe0, 0xff, 0x77, 0x00, 0x05, 0x4d, 0xd6, 0xc4,
    ];
    let mut second = [
        0xff, 0xf8, 0x7a, 0x08, 0x01, 0xe0, 0xff, 0x1c, 0x00, 0x05, 0x4d, 0x4b, 0xc5,
    ];
    if damage_tail {
        *second.last_mut().unwrap() ^= 1;
    }
    audio_movie(
        b"fLaC",
        b"dfLa",
        &[(1, 57_600), (1, tail)],
        &[AudioChunk {
            channels: 1,
            sample_size: 16,
            config,
            packets: &[first, &second],
        }],
        edit,
    )
}

#[test]
fn flac_zero_duration_failure_respects_the_authored_edit_end() {
    for (end, expected) in [(57_600, 57_600), (60_000, 60_000), (200_000, 115_200)] {
        let s = long_pair_with_tail(Some((0, end)), false, 0);
        let ids = track(&s, 1);
        assert!(s.frame(ids[1]).unwrap().is_corrupted);
        assert_eq!(s.audio_duration_us(ids[1]), None);
        let c = analyze_audio_context(playback().audio(), &s, ids[1], 5, &false.into()).unwrap();
        assert_eq!(c.samples(), expected);
        assert!(c.span(ids[1]).is_none());
        if end == 57_600 {
            assert!(c.pcm.gaps.is_empty());
        } else {
            assert_eq!(
                c.pcm.gaps.as_slice(),
                std::slice::from_ref(&(57_600..expected))
            );
        }
    }
}

#[test]
fn flac_centered_context_begins_at_the_first_audible_sample_of_a_long_edit() {
    let stop = AtomicBool::new(false);
    for (s, index, source, first, count) in [
        (long_block(Some((52_800, 4_800))), 0, 0, 52_800, 4_800),
        (
            long_pair(Some((96_000, 19_200)), false),
            1,
            1,
            38_400,
            19_200,
        ),
        (
            long_pair(Some((33_600, 81_600)), false),
            0,
            0,
            33_600,
            48_000,
        ),
        (
            long_pair(Some((33_600, 81_600)), false),
            1,
            0,
            33_600,
            48_000,
        ),
    ] {
        let ids = track(&s, 1);
        let id = ids[index];
        assert_eq!(
            s.mp4_record(ids[source]).unwrap().audible_samples(),
            Some(first..57_600)
        );
        let start = (source * 57_600 + first) as i64 * 1_000_000 / 48_000;
        let c = analyze_audio_context(playback().audio(), &s, id, 1, &stop).unwrap();
        assert_eq!(c.start_us, start);
        assert_eq!(c.samples(), count);
        assert_eq!(c.frame_sample(0), Some((ids[source], first)));
        assert!(c.span(id).is_some());
        assert_eq!(c.skipped, 0);
        let interval = start..start + (count as i64 * 1_000_000 / 48_000);
        let clip =
            decode_audio_interval(playback().audio(), &s, ids[source], interval, &stop).unwrap();
        assert_eq!(clip.samples, c.pcm.samples);
    }
}

#[test]
fn flac_in_an_unsupported_container_is_distinct_from_a_damaged_block() {
    let movie = long_block(None);
    let frame = movie.frame(track(&movie, 1)[0]).unwrap();
    let payload = movie.source.slice(frame.payload_range.clone()).unwrap();
    assert_eq!(payload.len(), 13);
    let mut bytes = b"FLV\x01\x04\0\0\0\x09\0\0\0\0\x08\0\0\x12\0\0\0\0\0\0\0\x91fLaC".to_vec();
    bytes.extend_from_slice(payload);
    bytes.extend_from_slice(&29u32.to_be_bytes());
    let s = Inputs::from_bytes("capture.flv", bytes.into(), None).unwrap();
    let id = s.packets[0].frame_id.unwrap();
    assert!(!s.frame(id).unwrap().is_corrupted);
    assert!(matches!(
        playback().audio().decode_audio(&s, id),
        Err(DecodeError::UnsupportedTrack(_))
    ));
}

// Three blocks from the same FFmpeg constant signal as long_pair.
fn long_triple(edit: (u32, u32), damage_middle: bool) -> AnalysisSession {
    let config = &[
        0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x22, 0xe1, 0x00, 0xe1, 0x00, 0x00, 0x00, 0x0d,
        0x00, 0x00, 0x0d, 0x0b, 0xb8, 0x00, 0xf0, 0x00, 0x02, 0xa3, 0x00, 0x7e, 0x4e, 0x20, 0xda,
        0x37, 0xfa, 0x3c, 0x80, 0x8b, 0xed, 0x96, 0x55, 0x4d, 0x71, 0x8d, 0x17,
    ];
    let first = &[
        0xff, 0xf8, 0x7a, 0x08, 0x00, 0xe0, 0xff, 0x77, 0x00, 0x05, 0x4d, 0xd6, 0xc4,
    ];
    let mut second = [
        0xff, 0xf8, 0x7a, 0x08, 0x01, 0xe0, 0xff, 0x1c, 0x00, 0x05, 0x4d, 0x4b, 0xc5,
    ];
    let third = &[
        0xff, 0xf8, 0x7a, 0x08, 0x02, 0xe0, 0xff, 0xa1, 0x00, 0x05, 0x4d, 0x6c, 0xc3,
    ];
    if damage_middle {
        *second.last_mut().unwrap() ^= 1;
    }
    single_audio_chunk(
        b"fLaC",
        1,
        (b"dfLa", config),
        57_600,
        &[first, &second, third],
        Some(edit),
    )
}

#[test]
fn flac_priming_is_not_a_gap_before_a_damaged_first_audible_block() {
    let s = long_triple((57_600, 115_200), true);
    let ids = track(&s, 1);
    assert_eq!(s.mp4_record(ids[0]).unwrap().audible_samples(), Some(0..0));
    assert!(s.frame(ids[1]).unwrap().is_corrupted);
    for &id in &ids {
        let c =
            analyze_audio_context(playback().audio(), &s, id, 5, &AtomicBool::new(false)).unwrap();
        assert_eq!(c.start_us, 1_200_000);
        assert_eq!(c.skipped, 1);
        assert_eq!(c.samples(), 115_200);
        assert_eq!(c.pcm.gaps.as_slice(), std::slice::from_ref(&(0..57_600)));
        assert_eq!(c.frame_sample(57_599), None);
        assert_eq!(c.frame_sample(57_600), Some((ids[2], 0)));
    }
}

#[test]
fn flac_trailing_padding_cannot_hide_the_last_damaged_audible_block() {
    let s = long_triple((0, 115_200), true);
    let ids = track(&s, 1);
    assert_eq!(s.mp4_record(ids[2]).unwrap().audible_samples(), Some(0..0));
    for &id in &ids {
        let c =
            analyze_audio_context(playback().audio(), &s, id, 5, &AtomicBool::new(false)).unwrap();
        assert_eq!(c.skipped, 1);
        assert_eq!(c.samples(), 115_200);
        assert_eq!(c.frame_sample(57_599), Some((ids[0], 57_599)));
        assert_eq!(
            c.pcm.gaps.as_slice(),
            std::slice::from_ref(&(57_600..115_200))
        );
    }
}

#[test]
fn flac_selected_padding_uses_the_edited_extent_of_a_damaged_predecessor() {
    let s = long_triple((0, 60_000), true);
    let ids = track(&s, 1);
    // No packet data can be trusted for PCM. The MP4 clock and edit
    // independently place the missing last 2,400 samples.
    assert!(s.frame(ids[1]).unwrap().is_corrupted);
    assert_eq!(s.mp4_record(ids[1]).unwrap().audible_samples(), Some(0..0));
    assert_eq!(s.mp4_record(ids[2]).unwrap().audible_samples(), Some(0..0));
    for id in [ids[2], ids[1]] {
        for (seconds, start, first) in [(1, 250_000, 12_000), (5, 0, 0)] {
            let c =
                analyze_audio_context(playback().audio(), &s, id, seconds, &false.into()).unwrap();
            assert_eq!(c.skipped, 1);
            assert_eq!(c.start_us, start);
            assert_eq!(c.samples(), 60_000 - first);
            assert_eq!(c.frame_sample(0), Some((ids[0], first)));
            assert_eq!(
                c.pcm.gaps.as_slice(),
                std::slice::from_ref(&(57_600 - first..60_000 - first))
            );
            assert!(c.span(ids[1]).is_none());
            assert!(c.span(ids[2]).is_none());
        }
    }
}

#[test]
fn flac_a_fully_trimmed_damaged_packet_does_not_reserve_playback_time() {
    let s = long_triple((0, 57_600), true);
    let ids = track(&s, 1);
    let c = analyze_audio_context(playback().audio(), &s, ids[2], 5, &false.into()).unwrap();
    assert_eq!(c.samples(), 57_600);
    assert!(c.pcm.gaps.is_empty());
    assert!(c.span(ids[1]).is_none());
}

#[test]
fn flac_borrows_from_the_first_block_when_a_long_padding_packet_follows_the_edit() {
    let s = long_triple((0, 60_000), false);
    let ids = track(&s, 1);
    assert_eq!(
        s.mp4_record(ids[1]).unwrap().audible_samples(),
        Some(0..2400)
    );
    assert_eq!(s.mp4_record(ids[2]).unwrap().audible_samples(), Some(0..0));
    for &id in &ids[1..] {
        let c =
            analyze_audio_context(playback().audio(), &s, id, 1, &AtomicBool::new(false)).unwrap();
        assert_eq!(c.start_us, 250_000);
        assert_eq!(c.samples(), 48_000);
        assert_eq!(c.frame_sample(0), Some((ids[0], 12_000)));
        assert_eq!(c.frame_sample(47_999), Some((ids[1], 2399)));
        assert!(c.pcm.gaps.is_empty());
    }
}

#[test]
fn flac_high_rate_eof_preserves_the_final_sample_of_a_short_block() {
    // FFmpeg aevalsrc=1234/32768:s=384000, atrim=end_sample=386045,
    // flac s16, -frame_size 4096 -use_editlist 0. The final block
    // starts and ends at different fractional microseconds.
    let s = open(Bytes::from_static(include_bytes!(
        "../../../decode/tests/flac-384k.mp4"
    )));
    let ids = track(&s, 1);
    assert_eq!(ids.len(), 95);
    let c =
        analyze_audio_context(playback().audio(), &s, ids[94], 1, &AtomicBool::new(false)).unwrap();
    assert_eq!(c.pcm.sample_rate, 384_000);
    assert_eq!(c.samples(), 384_000);
    assert_eq!(c.frame_sample(0), Some((ids[0], 2045)));
    assert_eq!(c.frame_sample(383_999), Some((ids[94], 1020)));
    assert!(c.pcm.gaps.is_empty());
}

#[test]
fn flac_damaged_long_tail_remains_visible_without_a_measured_span() {
    let s = long_pair(None, true);
    let ids = track(&s, 1);
    assert!(s.frame(ids[1]).unwrap().is_corrupted);
    let stop = AtomicBool::new(false);
    let c = analyze_audio_context(playback().audio(), &s, ids[1], 5, &stop).unwrap();
    assert_eq!(c.skipped, 1);
    assert_eq!(c.samples(), 115_200);
    assert_eq!(c.frame_sample(57_599), Some((ids[0], 57_599)));
    assert_eq!(c.frame_sample(57_600), None);
    assert_eq!(c.frame_sample(115_199), None);
    assert!(
        decode_audio_interval(playback().audio(), &s, ids[0], 1_100_000..2_400_000, &stop).is_err()
    );
}

// FFmpeg 9.1 stereo s16le, 16,384 samples at 48 kHz. In each channel
// write 1 when i % 37 == 0 and 0 otherwise. Encode with -map 0:a -map 0:a
// -c:a flac -ch_mode indep -strict -2 -compression_level 0
// -min_partition_order 7 -max_partition_order 7 -frame_size 16384
// -use_editlist 0 -fflags +bitexact -flags:a +bitexact -movflags +faststart.
// Both tracks use identical bytes. Point the second stco at the first
// sample, omit the duplicate packet and reduce the mdat size accordingly.
const ROWS: &[u8] = include_bytes!("../../../decode/tests/flac-rows.mp4");

#[test]
fn flac_bit_pages_reveal_the_next_rice_code_in_the_same_byte() {
    use wire_codec::{BitHit, BitPos, InspectFocus, SyntaxValue};
    let s = open(ROWS);
    let id = track(&s, 1)[0];
    let uid = s.frame(id).unwrap().sub_units[0];
    let unit = s.sub_unit(uid).unwrap();
    let read = playback().unit_inspector(&s, uid).unwrap();
    assert!(read(&s, unit, None, &mut || true).is_err());
    assert!(
        read(
            &s,
            unit,
            Some(InspectFocus::Byte(unit.byte_range.len())),
            &mut || false
        )
        .is_err()
    );
    for anchor in [EntityAnchor::Frame(id), EntityAnchor::SubUnit(uid)] {
        let stack = s.resolve_lineage(anchor);
        let initial = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        let mut page = initial.clone();
        assert!(page.tree.has_omitted_ranges());
        assert!(page.tree.find_by_path("partitions[64]").is_none());
        // The first two samples are warm-up values. The default 64
        // residuals end three bits into the same byte as sample 66.
        for (index, bit) in [
            (66, 171u32),
            (128, 251),
            (191, 328),
            (8260, 10175),
            (16383, 20083),
            (66, 171),
        ] {
            let region = page.region_for_unit(&s, uid).unwrap();
            let pos = BitPos::new(bit / 8, (bit % 8) as u8);
            let detail = read(
                &s,
                unit,
                Some(InspectFocus::Byte(pos.byte as usize)),
                &mut || false,
            )
            .unwrap();
            page = page.with_unit_page(&s, region, detail).unwrap();
            assert_eq!(page.raw_bytes, initial.raw_bytes);
            assert!(page.unit_loaded(uid));
            assert!(page.unit_error(uid).is_none());
            assert!(page.tree.find_by_path("crc16").is_some());
            let field = page
                .tree
                .find_by_path(&format!(
                    "subframes[0].samples.residual.partitions[{}].sample[{index}].values",
                    index / 128
                ))
                .unwrap();
            assert_eq!(field.value, SyntaxValue::Int(0));
            assert_eq!(field.span.start, pos.shifted_bytes(region.start));
            assert_eq!(field.span.effective_bits, 1);
            assert_eq!(
                page.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
        }
    }
}

#[test]
fn flac_pages_preserve_a_bad_crc_and_the_indexed_prefix() {
    let original = open(ROWS);
    let last = original
        .frame(track(&original, 1)[0])
        .unwrap()
        .payload_range
        .end;
    let mut corrupt = ROWS.to_vec();
    corrupt[last - 1] ^= 1;
    let s = open(corrupt);
    let id = track(&s, 1)[0];
    assert!(s.mp4_flac_sample(id).is_none());
    let uid = s.frame(id).unwrap().sub_units[0];
    let unit = s.sub_unit(uid).unwrap();
    let stack = s.resolve_lineage(EntityAnchor::Frame(id));
    let initial = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
    let region = initial.region_for_unit(&s, uid).unwrap();
    let read = playback().unit_inspector(&s, uid).unwrap();
    let detail = read(
        &s,
        unit,
        Some(wire_codec::InspectFocus::Byte(2510)),
        &mut || false,
    )
    .unwrap();
    let page = initial.with_unit_page(&s, region, detail).unwrap();
    assert!(matches!(
        page.unit_error(uid),
        Some(analyzer_core::InspectMessage::Invalid(_))
    ));
    assert!(page.tree.find_by_path("sample[16383].values").is_some());
    let crc = page.tree.find_by_path("crc16").unwrap();
    assert_eq!(crc.status, wire_codec::NodeStatus::Invalid);
    assert!(page.tree.diagnostics.iter().any(|d| d.node_id == crc.id));
}
