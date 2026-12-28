//! An independent ISO BMFF sample table exercises the complete dOps path.
use std::sync::atomic::AtomicBool;

use analyzer_core::{
    AnalysisSession, EntityAnchor, FrameId, FrameKind, InspectView, inspect_lineage_node,
};
use analyzer_decode::playback;
use analyzer_inputs::{Movie, codecs::OPUS, targets, units};
use analyzer_playback::{AudioDecoder, AudioPurpose, ChannelLayout, DecodeError, Speaker};
use analyzer_runtime::context::analyze_audio_context;
use wire_codec::{BitHit, BitPos, SyntaxValue};

use super::{element, single_audio_chunk, track};

// Three consecutive 5 ms packets from a local libopus 1.6.1 multistream
// encode at 48 kHz and 112 kb/s in restricted low delay mode. The input
// tones in Vorbis order were 400, 600, 800, 1000, 1200 and 90 Hz. Each
// packet holds two coupled streams followed by two uncoupled streams.
const PACKETS: [&[u8]; 3] = [
    &[
        0xec, 0x1a, 0x7e, 0x75, 0x83, 0xc8, 0x59, 0xad, 0xd3, 0xee, 0x39, 0x66, 0x82, 0xd6, 0xac,
        0x34, 0x81, 0x4d, 0xf0, 0x90, 0xcf, 0xda, 0xd8, 0x56, 0xda, 0x1d, 0x1e, 0x84, 0xec, 0x1b,
        0x71, 0x04, 0x19, 0x17, 0x76, 0x8c, 0x16, 0x06, 0x71, 0xc9, 0xa8, 0x78, 0x8c, 0xd0, 0xc8,
        0x1f, 0x9d, 0xdd, 0x21, 0xad, 0xe2, 0x43, 0x67, 0xdf, 0xfb, 0xf2, 0x40, 0xa8, 0x0d, 0x74,
        0x38, 0x9c, 0xf8, 0x3c, 0x78, 0x28, 0x61, 0xe8, 0x37, 0x8b, 0x92, 0xa4, 0xa8, 0x7d, 0xe4,
        0x95, 0xe1, 0x8c, 0xe3, 0xb7, 0xc3, 0x80, 0x70, 0xec, 0x71, 0xea, 0x2d, 0xa7,
    ],
    &[
        0xec, 0x17, 0xb3, 0x59, 0x57, 0xc8, 0x08, 0xa5, 0x34, 0x56, 0x37, 0x4c, 0x48, 0xa5, 0x5b,
        0x02, 0xcc, 0xd3, 0x13, 0x21, 0x02, 0x13, 0xd3, 0x01, 0xb9, 0xec, 0x18, 0xc9, 0x03, 0x84,
        0x83, 0x70, 0x09, 0x8f, 0xca, 0xf7, 0xa9, 0x09, 0x8c, 0x8e, 0xea, 0x02, 0x71, 0x9b, 0x56,
        0x9b, 0x14, 0x3b, 0xd7, 0x02, 0xc7, 0xa8, 0x0c, 0xb1, 0x28, 0xa9, 0xea, 0xaa, 0x4a, 0x75,
        0xb2, 0xff, 0x44, 0x23, 0xd1, 0xa8, 0xf0, 0xdd, 0x05, 0xd8, 0x0e, 0x3f, 0x9f, 0xfc, 0xe2,
        0x0e, 0x1d,
    ],
    &[
        0xec, 0x18, 0xb3, 0x8c, 0xae, 0x5f, 0xcf, 0x50, 0xfa, 0x5c, 0xbf, 0x1c, 0x65, 0x86, 0x23,
        0x89, 0x8d, 0x72, 0x8d, 0x07, 0x2e, 0x8a, 0xe7, 0x17, 0xa7, 0xb9, 0xec, 0x1b, 0xc9, 0x41,
        0x27, 0x62, 0xda, 0x4a, 0x52, 0xbe, 0x96, 0xf9, 0xe2, 0x7d, 0xb0, 0xc0, 0xf1, 0x7a, 0x9c,
        0x86, 0x2b, 0x77, 0x71, 0xbd, 0x86, 0x48, 0x81, 0xa3, 0x71, 0xa8, 0x0c, 0xb1, 0x58, 0x9c,
        0x56, 0x4c, 0x7c, 0x6b, 0x98, 0x94, 0x80, 0xab, 0xd1, 0xa8, 0xf3, 0x5f, 0xb6, 0x99, 0x88,
        0x12, 0x1e, 0x17, 0x64, 0x05, 0x5e, 0x12,
    ],
];

// Version 0. Pre-skip spans a complete packet and part of its successor.
// The original 44.1 kHz rate is informational. Output gain is -3 dB.
const SURROUND: &[u8] = &[
    0, 6, 1, 56, 0, 0, 0xac, 0x44, 0xfd, 0, 1, 4, 2, 0, 4, 1, 2, 3, 5,
];
const STEREO: &[u8] = &[0, 2, 0, 120, 0, 0, 0xbb, 0x80, 0, 0, 0];

fn movie(dops: &[u8], packets: [&[u8]; 3]) -> AnalysisSession {
    single_audio_chunk(b"Opus", dops[1], (b"dOps", dops), 240, &packets, None)
}

fn view(s: &AnalysisSession, anchor: EntityAnchor) -> InspectView {
    let stack = s.resolve_lineage(anchor);
    inspect_lineage_node(s, stack.active_node().unwrap()).unwrap()
}

fn webm_header() -> Vec<u8> {
    let mut opus = b"OpusHead\x01\x06\x38\x01\x44\xac\0\0\0\xfd".to_vec();
    opus.extend_from_slice(&SURROUND[10..]);
    opus_track(&opus, 6_500_000)
}

fn opus_track(head: &[u8], delay_ns: u32) -> Vec<u8> {
    let mut track = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x02\x86\x86A_OPUS".to_vec();
    track.extend(element(&[0x63, 0xa2], head));
    track.extend(element(&[0x56, 0xaa], &delay_ns.to_be_bytes()));
    let mut bytes = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\x18\x53\x80\x67\xff".to_vec();
    bytes.extend(element(
        &[0x16, 0x54, 0xae, 0x6b],
        &element(&[0xae], &track),
    ));
    bytes.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\0");
    bytes
}

#[test]
fn matroska_preserves_opus_history_across_a_single_quantized_tick() {
    let recording = |jitter: u8| {
        let mut bytes = webm_header();
        for (&t, p) in [0, 5 + jitter, 10 + jitter].iter().zip(PACKETS) {
            let mut body = vec![0x81, 0, t, 0x80];
            body.extend_from_slice(p);
            bytes.extend(element(&[0xa3], &body));
        }
        analyzer_inputs::Inputs::from_bytes("opus.webm", bytes.into(), None).unwrap()
    };
    let decode = |s: &AnalysisSession, position: i32| {
        let mut decoder = playback().audio();
        let mut pcm = vec![];
        for i in position..=2 {
            pcm = decoder
                .decode_request(s, FrameId(i as u32), AudioPurpose::Pcm, &mut || false)
                .unwrap()
                .samples;
        }
        pcm
    };
    let exact = recording(0);
    let rounded = recording(1);
    let broken = recording(2);
    let expected = decode(&exact, 1);
    assert!(decode(&rounded, 1) == expected);
    assert!(decode(&rounded, 2) == expected);
    assert!(decode(&broken, 1) != expected);
    assert!(decode(&broken, 2) != expected);
    assert_eq!(rounded.frame_time(FrameId(2)).unwrap().micros(), -500);
    let context = |s: &AnalysisSession| {
        analyze_audio_context(
            playback().audio(),
            s,
            FrameId(3),
            1,
            &AtomicBool::new(false),
        )
        .unwrap()
    };
    assert!(context(&rounded).pcm.samples == context(&exact).pcm.samples);
}

#[test]
fn matroska_lace_preserves_multistream_sources_and_trims_priming_and_padding_once() {
    // The same packets as the dOps case, now in a single Xiph lace.
    // The negative presentation origin and OpusHead describe the same delay.
    let mut body = vec![0x81, 0, 0, 2, 2];
    for p in &PACKETS[..2] {
        assert!(p.len() < 255);
        body.push(p.len() as u8);
    }
    body.extend(PACKETS.concat());
    let mut block = element(&[0xa1], &body);
    block.extend(element(&[0x75, 0xa2], &1_000_000i32.to_be_bytes()));
    let mut bytes = webm_header();
    bytes.extend(element(&[0xa0], &block));
    let s = analyzer_inputs::Inputs::from_bytes("opus.webm", bytes.into(), None).unwrap();
    assert_multistream_window(&s, [FrameId(1), FrameId(2), FrameId(3)]);
}

#[test]
fn ogg_granule_trim_matches_the_same_multistream_webm_packets() {
    fn page(n: u32, flags: u8, granule: u64, packets: &[&[u8]]) -> Vec<u8> {
        let mut data = b"OggS\0".to_vec();
        data.push(flags);
        data.extend(granule.to_le_bytes());
        data.extend(7_u32.to_le_bytes());
        data.extend(n.to_le_bytes());
        data.extend([0, 0, 0, 0, packets.len() as u8]);
        for packet in packets {
            assert!(packet.len() < 255);
            data.push(packet.len() as u8);
        }
        data.extend(packets.concat());
        let mut checksum = 0_u32;
        for b in &data {
            checksum ^= u32::from(*b) << 24;
            for _ in 0..8 {
                checksum = (checksum << 1) ^ ((checksum >> 31) * 0x04c11db7);
            }
        }
        data[22..26].copy_from_slice(&checksum.to_le_bytes());
        data
    }
    let mut opus = b"OpusHead\x01\x06\x38\x01\x44\xac\0\0\0\xfd".to_vec();
    opus.extend_from_slice(&SURROUND[10..]);
    let file = [
        page(0, 2, 0, &[&opus]),
        page(1, 0, 0, &[b"OpusTags\x01\0\0\0v\0\0\0\0"]),
        page(2, 0, 240, &PACKETS[..1]),
        page(3, 4, 672, &PACKETS[1..]),
    ]
    .concat();
    let s = analyzer_inputs::Inputs::from_bytes("sample.opus", file.into(), None).unwrap();
    assert_multistream_window(&s, [FrameId(2), FrameId(3), FrameId(4)]);
}

fn assert_multistream_window(s: &AnalysisSession, ids: [FrameId; 3]) {
    let projection = s.queries().container().unwrap();
    let mut decoder = playback().audio();
    let mut samples = Vec::new();
    for (i, id) in ids.into_iter().enumerate() {
        let frame = s.frame(id).unwrap();
        assert_eq!(s.sample_bytes(frame, 256).unwrap().as_ref(), PACKETS[i]);
        assert_eq!(s.frame_time(id).unwrap().micros(), [-6500, -1500, 3500][i]);
        assert_eq!(
            projection.audible_samples(id, 48000),
            Some([0..0, 72..240, 0..192][i].clone())
        );
        let pcm = decoder
            .decode_request(s, id, AudioPurpose::Pcm, &mut || false)
            .unwrap();
        assert_eq!(pcm.layout.len(), 6);
        assert_eq!(pcm.samples.len(), 240 * 6);
        samples.extend(pcm.samples);
    }
    assert_contextual_streams(s, ids[2], &[0, 26, 55, 69, 82]);
    let context =
        analyze_audio_context(playback().audio(), s, ids[2], 1, &AtomicBool::new(false)).unwrap();
    assert_eq!(context.start_us, 0);
    assert_eq!(context.skipped, 0);
    assert_eq!(context.samples(), 360);
    assert_eq!(context.frame_sample(0), Some((ids[1], 72)));
    assert_eq!(context.frame_sample(359), Some((ids[2], 191)));
    assert_eq!(context.pcm.samples, samples[312 * 6..672 * 6]);
}

#[test]
fn dops_an_empty_priming_packet_does_not_reserve_missing_time() {
    let s = movie(SURROUND, [&[], PACKETS[1], PACKETS[2]]);
    let ids = track(&s, 1);
    assert!(s.frame(ids[0]).unwrap().is_corrupted);
    assert_eq!(
        s.queries()
            .container()
            .unwrap()
            .audible_samples(ids[0], 48_000),
        Some(0..0)
    );
    let c = analyze_audio_context(playback().audio(), &s, ids[2], 1, &false.into()).unwrap();
    assert_eq!(c.samples(), 408);
    assert!(c.pcm.gaps.is_empty());
}

#[test]
fn dops_pre_skip_is_the_only_priming_source_even_with_a_movie_edit() {
    let session = single_audio_chunk(
        b"Opus",
        SURROUND[1],
        (b"dOps", SURROUND),
        240,
        &PACKETS,
        Some((312, 408)),
    );
    let ids = track(&session, 1);
    let projection = session.queries().container().unwrap();
    for (id, expected) in ids.into_iter().zip([0..0, 72..240, 0..240]) {
        assert_eq!(projection.audible_samples(id, 48_000), Some(expected));
        assert!(
            session
                .mp4_record(id)
                .unwrap()
                .presentation
                .unwrap()
                .play_samples
                .is_none()
        );
    }
}

#[test]
fn dops_surround_routes_pcm_and_trims_only_the_playback_window() {
    use Speaker::*;
    let s = movie(SURROUND, PACKETS);
    assert_eq!(s.tracks.len(), 1);
    let t = &s.tracks[0];
    assert_eq!(t.codec, OPUS);
    assert_eq!(t.channels, Some(6));
    assert_eq!(t.timescale, 48_000);
    assert_eq!(t.sample_rate, Some(48_000));
    assert_eq!(t.decoder_config.as_deref(), Some(SURROUND));
    assert!(
        t.container_info
            .as_ref()
            .unwrap()
            .capabilities
            .preview_compatible
    );
    let ids = track(&s, 1);
    assert_eq!(ids.len(), 3);
    let layout = ChannelLayout::new([FrontLeft, FrontCenter, FrontRight, BackLeft, BackRight, Lfe]);
    let mut decoder = playback().audio();
    let mut samples = Vec::new();
    for (i, &id) in ids.iter().enumerate() {
        let frame = s.frame(id).unwrap();
        assert_eq!(s.audio_configuration(id), Some(s.frames[0].id));
        assert_eq!(s.sample_bytes(frame, 256).unwrap().as_ref(), PACKETS[i]);
        let packet = s.mp4_record(id).unwrap();
        assert_eq!(packet.dts_ns, i as u64 * 5_000_000);
        assert_eq!(packet.pts_ns, packet.dts_ns);
        assert_eq!(s.audio_duration_us(id), Some(5_000));
        assert_eq!(
            packet.audible_samples().as_ref(),
            Some(&[0..0, 72..240, 0..240][i])
        );
        let pcm = decoder
            .decode_request(&s, id, AudioPurpose::Pcm, &mut || false)
            .unwrap();
        assert_eq!(pcm.layout, layout);
        assert_eq!(pcm.sample_rate, 48_000);
        assert_eq!(pcm.samples.len(), 240 * 6);
        assert!(pcm.probe.is_none());
        samples.extend(pcm.samples);
    }
    // A cold seek has to restore both stereo streams and both mono
    // streams, including the first packet which owns no audible samples.
    let selected = playback().audio().decode_audio(&s, ids[2]).unwrap();
    assert!(selected.samples == samples[480 * 6..]);
    let analysis = selected.analysis();
    assert_eq!(analysis.layout, layout);
    assert_eq!(analysis.samples_per_channel, 240);
    assert_eq!(analysis.channels.len(), 6);
    // Independent libopus multistream decoder, with -3 dB header gain.
    for (channel, (rms, sample)) in analysis.channels.iter().zip([
        (0.03837148, -0.06034036),
        (0.05533372, 0.07865219),
        (0.06011514, -0.08568109),
        (0.10002285, 0.08711658),
        (0.10406728, -0.02270818),
        (0.13636783, 0.19030951),
    ]) {
        assert!((channel.rms - rms).abs() < 0.0001);
        assert!((channel.samples[219] - sample).abs() < 0.0001);
    }
    let probe = analysis.probe.as_ref().unwrap();
    assert_eq!(probe.title, "Opus");
    for (key, expected) in [
        ("Mapping family", "1"),
        ("Coded streams", "4"),
        ("Output channels", "6"),
        ("Pre-skip", "312 samples"),
        ("Output gain", "-3.00 dB"),
        ("Output routing", "0, 4, 1, 2, 3, 5"),
        ("Final range", "0x055bd234"),
    ] {
        assert!(
            probe
                .fields
                .iter()
                .any(|(name, value)| *name == key && value == expected),
            "{key}"
        );
    }
    let base = s.frame(ids[2]).unwrap().payload_range.start;
    assert_eq!(probe.sources.len(), 4);
    assert_eq!(probe.regions.len(), 12);
    // Vorbis order 0,4,1,2,3,5. The entropy and stereo decisions of
    // each coupled stream are shared. The independent energy vectors are
    // mapped to the output columns, not the coded stream number.
    for (output, expected) in [
        &[0, 1, 2][..],
        &[8, 9],
        &[0, 1, 3],
        &[4, 5, 6],
        &[4, 5, 7],
        &[10, 11],
    ]
    .into_iter()
    .enumerate()
    {
        let page = analysis.region_page(Some(output), Some(120), 0, 20);
        assert_eq!(page.indices, expected);
        assert!(page.partial && page.next_cursor.is_none());
        let last = &probe.regions[*expected.last().unwrap()];
        assert_eq!(
            last.channels,
            analyzer_playback::AudioChannels::Output(output)
        );
        assert!(
            last.series
                .iter()
                .any(|p| p.label.starts_with("Reconstructed energy"))
        );
    }
    for (stream, (begin, body, end)) in [(0, 2, 26), (26, 28, 55), (55, 57, 69), (69, 70, 82)]
        .into_iter()
        .enumerate()
    {
        let toc = &probe.sources[stream];
        assert_eq!(toc.frame_id, ids[2]);
        let bit = |offset: usize| (base + offset) as u64 * 8;
        assert_eq!(toc.bits, bit(begin)..bit(begin + 1));
        let start = [0, 4, 8, 10][stream];
        let main = &probe.regions[start];
        assert_eq!(main.samples, 0..240);
        assert_eq!(main.sources.len(), 1);
        assert_eq!(main.sources[0].frame_id, ids[2]);
        assert_eq!(main.sources[0].bits, bit(body)..bit(end));
        let celt = &probe.regions[start + 1];
        assert_eq!(celt.channels, main.channels);
        assert_eq!(celt.samples, main.samples);
        assert_eq!(celt.sources, main.sources);
        if stream < 2 {
            assert_eq!(
                main.channels.sharing(),
                Some(analyzer_playback::AudioSharing::CoupledStream)
            );
        }
        let pulses = celt
            .series
            .iter()
            .find(|p| p.label == "PVQ pulses")
            .unwrap();
        assert!(!pulses.values.is_empty());
        assert!(pulses.values.iter().all(|v| v.is_finite()));
        for component in 0..if stream < 2 { 2 } else { 1 } {
            let energy = if stream < 2 {
                &probe.regions[start + 2 + component]
            } else {
                celt
            };
            assert_eq!(energy.sources, main.sources);
            let plot = energy
                .series
                .iter()
                .find(|p| p.label == format!("Reconstructed energy · Ch {}", component + 1))
                .unwrap();
            assert!(!plot.values.is_empty());
            assert!(plot.values.iter().all(|v| v.is_finite()));
        }
    }
    // The continuous window clips pre-skip exactly once. It keeps the
    // physical frame id and untrimmed sample index for every audible sample.
    let context =
        analyze_audio_context(playback().audio(), &s, ids[2], 1, &AtomicBool::new(false)).unwrap();
    assert_eq!(context.skipped, 0);
    assert_eq!(context.start_us, 6_500);
    assert_eq!(context.samples(), 408);
    assert_eq!(context.frame_sample(0), Some((ids[1], 72)));
    assert_eq!(context.frame_sample(168), Some((ids[2], 0)));
    assert_eq!(context.frame_sample(407), Some((ids[2], 239)));
    assert!(context.pcm.samples == samples[312 * 6..]);
}

fn without_first_stream(packet: &[u8]) -> Vec<u8> {
    let mut data = vec![packet[0], 0];
    data.extend_from_slice(&packet[2 + usize::from(packet[1])..]);
    data
}

#[test]
fn optional_playout_preserves_measured_pcm_and_does_not_replace_a_healthy_stream() {
    use analyzer_playback::{AudioChannels, GapSource};
    use analyzer_runtime::context::{analyze_audio_preview, decode_audio_interval};
    let absent = without_first_stream(PACKETS[2]);
    let damaged = movie(SURROUND, [PACKETS[0], PACKETS[1], &absent]);
    let clean = movie(SURROUND, PACKETS);
    let ids = track(&damaged, 1);
    let cancel = AtomicBool::new(false);
    let context = |s: &AnalysisSession| {
        analyze_audio_context(playback().audio(), s, ids[1], 1, &cancel).unwrap()
    };
    let original = context(&damaged);
    let intact = context(&clean);
    let (data, plan) =
        analyze_audio_preview(playback().audio(), &damaged, ids[1], 1, &cancel).unwrap();
    assert_eq!(*data, original);
    assert!(data.pcm.gaps.as_slice() == std::slice::from_ref(&(168..408)));
    assert_eq!(data.samples(), 408);
    assert!(data.frame_sample(168).is_none());
    let before = analyzer_runtime::wave_bytes(&data.pcm, 0..data.samples()).unwrap();
    let plan = plan.unwrap();
    let mix = plan.prepare(&damaged, &cancel).unwrap();
    assert!(mix.belongs_to(&data));
    assert!(!mix.belongs_to(&std::sync::Arc::new(data.as_ref().clone())));
    let [region] = mix.regions() else {
        panic!("one missing stream")
    };
    assert_eq!(region.frame, ids[2]);
    assert_eq!(region.first_sample, 0);
    assert_eq!(region.gap.samples, 168..408);
    assert_eq!(
        region.gap.source,
        GapSource::EmptyFrame {
            header: 0,
            index: 0
        }
    );
    let AudioChannels::Shared(channels) = &region.gap.outputs else {
        panic!("coupled stream")
    };
    assert_eq!(channels.outputs(), [0, 2]);
    assert_eq!(mix.synthesized_samples(0..408), 240);
    assert_eq!(mix.synthesized_samples(165..171), 3);
    assert!(mix.replacement(167).is_none());
    assert!(mix.replacement(408).is_none());
    let mut nonzero = false;
    for pos in 168..408 {
        let row = mix.replacement(pos).unwrap();
        for c in [1, 3, 4, 5] {
            assert_eq!(row[c], intact.pcm.samples[pos * 6 + c]);
        }
        nonzero |= row[0] != 0. || row[2] != 0.;
    }
    assert!(nonzero);
    assert_eq!(*data, original);
    assert_eq!(
        analyzer_runtime::wave_bytes(&data.pcm, 0..408).unwrap(),
        before
    );
    assert!(before[before.len() - 240 * 6 * 4..].iter().all(|&v| v == 0));
    assert!(analyzer_runtime::wave_bytes(&data.pcm, 168..408).is_err());
    assert!(
        decode_audio_interval(playback().audio(), &damaged, ids[1], 6500..15000, &cancel).is_err()
    );
    assert!(
        analyze_audio_preview(playback().audio(), &clean, ids[1], 1, &cancel)
            .unwrap()
            .1
            .is_none()
    );
}

#[test]
fn a_missing_multistream_packet_is_clipped_to_the_measured_window_after_priming() {
    use analyzer_runtime::context::{AudioContextError, analyze_audio_preview};
    let empty = [0xec, 0, 0xec, 0, 0xe8, 0, 0xe8];
    let s = movie(SURROUND, [PACKETS[0], &empty, PACKETS[2]]);
    let ids = track(&s, 1);
    let cancel = AtomicBool::new(false);
    let (data, plan) = analyze_audio_preview(playback().audio(), &s, ids[2], 1, &cancel).unwrap();
    let plan = plan.expect("timed empty packet");
    assert!(matches!(
        plan.prepare(&s, &AtomicBool::new(true)),
        Err(AudioContextError::Cancelled)
    ));
    let other = movie(SURROUND, PACKETS);
    assert!(matches!(
        plan.prepare(&other, &cancel),
        Err(AudioContextError::Cancelled)
    ));
    let mix = plan.prepare(&s, &cancel).unwrap();
    assert_eq!(mix.regions().len(), 4);
    assert_eq!(data.skipped, 1);
    let hole = &data.pcm.gaps[0];
    // A missing selected packet may leave leading display space. That
    // priming time must remain silent in both measurement and listening.
    let start = ((6500 - data.start_us) * 48000 / 1_000_000) as usize;
    let end = start + 168;
    assert_eq!(hole.end, end);
    for r in mix.regions() {
        assert_eq!(r.first_sample, 72);
        assert_eq!(r.frame, ids[1]);
        assert_eq!(r.gap.samples, start..end);
    }
    assert_eq!(mix.synthesized_samples(0..data.samples()), 168);
    assert!((0..start).all(|i| mix.replacement(i).is_none()));
    assert!((start..end).any(|i| mix.replacement(i).unwrap().iter().any(|&v| v != 0.)));
    assert!(mix.replacement(end).is_none());
}

#[test]
fn inferred_clock_gaps_and_damaged_records_never_seed_audition_patches() {
    use analyzer_runtime::context::analyze_audio_preview;
    let mut bytes = webm_header();
    for (&t, p) in [0, 5, 10, 25, 30, 35]
        .iter()
        .zip(PACKETS.into_iter().cycle())
    {
        let mut body = vec![0x81, 0, t, 0x80];
        body.extend_from_slice(p);
        bytes.extend(element(&[0xa3], &body));
    }
    let mut s = analyzer_inputs::Inputs::from_bytes("gap.webm", bytes.into(), None).unwrap();
    let cancel = AtomicBool::new(false);
    for damage in [false, true] {
        s.frames[4].is_corrupted = damage;
        let (data, plan) =
            analyze_audio_preview(playback().audio(), &s, FrameId(2), 1, &cancel).unwrap();
        assert!(!data.pcm.gaps.is_empty());
        let mix = plan.unwrap().prepare(&s, &cancel).unwrap();
        assert_eq!(
            mix.first_failure().map(|(id, _)| id),
            damage.then_some(FrameId(4))
        );
        assert!(mix.regions().is_empty());
        assert_eq!(mix.synthesized_samples(0..data.samples()), 0);
        assert!((0..data.samples()).all(|i| mix.replacement(i).is_none()));
    }
}

fn enhanced(packets: &[(u32, &[u8])]) -> AnalysisSession {
    // Reuse only the FLV preamble and OpusHead, then write complete
    // Enhanced Audio tags at independently selected presentation times.
    let mut bytes = include_bytes!("../../../decode/src/test_opus.flv")[..52].to_vec();
    for &(ms, packet) in packets {
        bytes.push(8);
        let length = packet.len() as u32 + 5;
        bytes.extend_from_slice(&length.to_be_bytes()[1..]);
        bytes.extend_from_slice(&ms.to_be_bytes()[1..]);
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(b"\x91Opus");
        bytes.extend_from_slice(packet);
        bytes.extend_from_slice(&(length + 11).to_be_bytes());
    }
    analyzer_inputs::Inputs::from_bytes("placement.flv", bytes.into(), None).unwrap()
}

fn listen(session: &AnalysisSession, frame: u32) -> analyzer_runtime::context::PreparedPlayout {
    let id = FrameId(frame);
    let (data, plan) = analyzer_runtime::context::analyze_audio_preview(
        playback().audio(),
        session,
        id,
        1,
        &false.into(),
    )
    .unwrap();
    assert_eq!(
        *data,
        analyze_audio_context(playback().audio(), session, id, 1, &false.into()).unwrap()
    );
    let mix = plan.unwrap().prepare(session, &false.into()).unwrap();
    // Compare both optimized device lookups to the final, clipped provenance
    // for every overlap/trim example, including simultaneous signals.
    let mut synthetic = vec![false; data.samples()];
    let mut missing = vec![false; data.samples()];
    for region in mix.regions() {
        let gap = &region.gap;
        assert!(!gap.samples.is_empty());
        assert!(
            data.pcm
                .gaps
                .iter()
                .any(|h| h.start <= gap.samples.start && h.end >= gap.samples.end)
        );
        missing[gap.samples.clone()].fill(true);
        if let Some(r) = &gap.synthesized {
            assert!(!r.is_empty() && r.start >= gap.samples.start && r.end <= gap.samples.end);
            synthetic[r.clone()].fill(true);
        }
    }
    assert_eq!(
        mix.synthesized_samples(0..data.samples()),
        synthetic.iter().filter(|v| **v).count()
    );
    for (sample, allowed) in missing.into_iter().enumerate() {
        let patched = mix.replacement(sample).is_some();
        assert_eq!(mix.has_replacement(sample..sample + 1), patched);
        assert!(!patched || allowed);
    }
    mix
}

fn tone_packet() -> &'static [u8] {
    // First genuine stereo 20 ms CELT packet from the test recording.
    let bytes = include_bytes!("../../../decode/src/test_opus.flv");
    let source =
        analyzer_inputs::Inputs::from_bytes("tone.flv", bytes.as_slice().into(), None).unwrap();
    &bytes[source.frames[1].payload_range.clone()]
}

#[test]
fn overlapping_packets_cannot_claim_the_selected_frames_gap() {
    use analyzer_playback::GapSource;
    let tone = tone_packet();
    assert_eq!(tone[0], 0xfc);
    let mut earlier = vec![0xfe, (tone.len() - 1) as u8];
    earlier.extend_from_slice(&tone[1..]); // real, then empty
    let mut later = vec![0xfe, 1, 0x7e];
    later.extend_from_slice(&tone[1..]); // short, then real
    let session = enhanced(&[(0, &earlier), (20, &later)]);
    let second = listen(&session, 2);
    let [r] = second.regions() else {
        panic!("one short frame")
    };
    assert_eq!(r.frame, FrameId(2));
    assert_eq!(r.gap.samples, 960..1920);
    assert!(matches!(
        r.gap.source,
        GapSource::ShortFrame { index: 0, .. }
    ));
    assert_eq!(second.synthesized_samples(0..2880), 0);
    assert!(!second.has_replacement(960..1920));
    let first = listen(&session, 1);
    let [r] = first.regions() else {
        panic!("one empty frame")
    };
    assert_eq!(r.frame, FrameId(1));
    assert!(matches!(
        r.gap.source,
        GapSource::EmptyFrame { index: 1, .. }
    ));
    assert!(first.has_replacement(960..1920));
}

#[test]
fn the_selected_gap_can_displace_only_the_overlapped_part_of_an_earlier_short_frame() {
    let tone = tone_packet();
    for selected in [&[0xfc][..], &[0xfc, 0x7e]] {
        let s = enhanced(&[
            (0, tone),
            (20, &[0xfd, 0x7e, 0x7e]),
            (30, selected),
            (60, tone),
        ]);
        let mix = listen(&s, 3);
        let parts: Vec<_> = mix
            .regions()
            .iter()
            .map(|r| (r.frame.0, r.gap.samples.clone(), r.first_sample))
            .collect();
        assert_eq!(
            parts,
            [(2, 960..1440, 0), (3, 1440..2400, 0), (2, 2400..2880, 1440)]
        );
    }
}

#[test]
fn a_selected_leading_trim_does_not_own_a_later_packets_audible_samples() {
    let tone = tone_packet();
    let s = padded_webm(&[
        (0, tone, 0),
        (20, &[0xf4], 0),
        (30, &[0xfc], -10_000_000),
        (32, &[0xf4, 0x7e], 0),
        (50, tone, 0),
    ]);
    let mix = listen(&s, 3);
    let parts: Vec<_> = mix
        .regions()
        .iter()
        .map(|r| (r.frame.0, r.gap.samples.clone(), r.first_sample))
        .collect();
    assert_eq!(
        parts,
        [(2, 960..1440, 0), (4, 1536..1920, 0), (3, 1920..2400, 480)]
    );
    assert!(!mix.has_replacement(1440..1920));
}

#[test]
fn a_second_reordered_loss_cannot_cross_an_earlier_audible_start() {
    let tone = tone_packet();
    let s = padded_webm(&[
        (0, tone, 0),
        (20, &[0xec], 0),
        (22, &[0xec, 0x7e], -2_500_000),
        (23, &[0xe4], 0),
        (24, &[0xec], 0),
        (30, tone, 0),
    ]);
    for selected in [1, 3, 6] {
        let mix = listen(&s, selected);
        let parts: Vec<_> = mix
            .regions()
            .iter()
            .map(|r| (r.frame.0, r.gap.samples.clone()))
            .collect();
        assert_eq!(parts, [(2, 960..1176), (3, 1176..1296), (5, 1296..1392)]);
    }
}

#[test]
fn a_contiguous_measured_packets_explicit_trim_removes_a_longer_empty_packets_tail() {
    let tone = tone_packet();
    let s = padded_webm(&[
        (0, tone, 0),
        (20, &[0xfd], 0),
        (30, &[0xe4, 0xff, 0xfe], 0),
        (32, tone, -500_000),
        (60, tone, 0),
    ]);
    for selected in [1, 4, 5] {
        let mix = listen(&s, selected);
        assert!(!mix.has_replacement(1560..1584));
        assert_eq!(mix.synthesized_samples(1560..1584), 0);
        assert!(
            mix.regions()
                .iter()
                .all(|r| r.gap.samples.end <= 1560 || r.gap.samples.start >= 1584)
        );
    }
}

#[test]
fn a_wholly_skipped_selection_blocks_an_overlapping_empty_frame() {
    use analyzer_playback::GapSource;
    let tone = tone_packet();
    let mut earlier = vec![0xfe, (tone.len() - 1) as u8];
    earlier.extend_from_slice(&tone[1..]);
    for (later, damaged) in [
        (&[0xfc, 0x7e][..], false),
        (&[0xfc][..], false),
        (tone, true),
    ] {
        let mut s = enhanced(&[(0, &earlier), (20, later), (40, tone)]);
        s.frames[2].is_corrupted = damaged;
        // An earlier selection still owns its entire packet. Choosing the
        // overlapping record or a later one gives that record priority.
        let original = listen(&s, 1);
        assert_eq!(original.regions()[0].frame, FrameId(1));
        assert!(original.has_replacement(960..1920));
        for selected in [2, 3] {
            let mix = listen(&s, selected);
            if damaged {
                assert!(mix.regions().is_empty());
                assert_eq!(mix.first_failure().map(|(id, _)| id), Some(FrameId(2)));
            } else {
                let [region] = mix.regions() else {
                    panic!("one whole-packet gap")
                };
                assert_eq!(region.frame, FrameId(2));
                assert_eq!(region.gap.samples, 960..1920);
                assert_eq!(region.first_sample, 0);
                if later.len() == 1 {
                    assert!(matches!(region.gap.source, GapSource::EmptyFrame { .. }));
                    continue;
                }
                assert!(matches!(region.gap.source, GapSource::ShortFrame { .. }));
            }
            assert_eq!(mix.synthesized_samples(960..1920), 0);
            assert!(!mix.has_replacement(960..1920));
        }
    }
}

#[test]
fn skipped_owners_look_through_a_fully_overlapped_packet() {
    use analyzer_playback::GapSource;
    let tone = tone_packet();
    let pair = [&[0xfd][..], &tone[1..], &tone[1..]].concat();
    for (later, damaged) in [(&[0xfc, 0x7e][..], false), (tone, true)] {
        let mut s = enhanced(&[
            (0, &pair),
            (20, &[0xff, 3]),
            (30, &[0xf4, 0xff, 0xfe]), // 10 ms, entirely inside the first packet
            (45, later),
            (65, tone),
        ]);
        s.frames[4].is_corrupted = damaged;
        let mix = listen(&s, 1);
        assert!(mix.regions().iter().any(|r| r.frame == FrameId(2)));
        assert!(
            mix.regions()
                .iter()
                .filter(|r| r.frame == FrameId(2))
                .all(|r| r.gap.samples.end <= 2160)
        );
        assert!(!mix.has_replacement(2160..3120));
        if damaged {
            assert_eq!(mix.first_failure().map(|(id, _)| id), Some(FrameId(4)));
            assert!(mix.regions().iter().all(|r| r.frame != FrameId(4)));
        } else {
            let r = mix.regions().last().unwrap();
            assert_eq!((r.frame, r.gap.samples.clone()), (FrameId(4), 2160..3120));
            assert!(matches!(r.gap.source, GapSource::ShortFrame { .. }));
        }
    }
}

fn padded_webm(packets: &[(u8, &[u8], i32)]) -> AnalysisSession {
    let mut bytes = opus_track(b"OpusHead\x01\x02\0\0\x80\xbb\0\0\0\0\0", 0);
    for &(ms, packet, discard_ns) in packets {
        let block = [&[0x81, 0, ms, 0][..], packet].concat();
        let mut group = element(&[0xa1], &block);
        group.extend(element(&[0x75, 0xa2], &discard_ns.to_be_bytes()));
        bytes.extend(element(&[0xa0], &group));
    }
    analyzer_inputs::Inputs::from_bytes("padded.webm", bytes.into(), None).unwrap()
}

#[test]
fn skipped_owners_respect_audible_start_and_ignore_discarded_packets() {
    let tone = tone_packet();
    for (discard, end, expected) in [
        (-6_500_000, 1920, 1992..2640),
        (20_000_000, 1920, 0..0),
        (-500_000, 1704, 1704..2640),
    ] {
        let s = padded_webm(&[
            (0, tone, 0),
            (20, &[0xfc], 0),
            (35, &[0xfc], discard),
            (55, tone, 0),
        ]);
        let mix = listen(&s, 1);
        let first = &mix.regions()[0];
        assert_eq!(
            (first.frame, first.gap.samples.clone()),
            (FrameId(2), 960..end)
        );
        if expected.is_empty() {
            assert_eq!(mix.regions().len(), 1);
        } else {
            assert_eq!(mix.regions()[1].gap.samples, expected);
            assert_eq!(mix.regions()[1].first_sample, expected.start - 1680);
        }
    }
}

#[test]
fn skipped_owners_stop_at_a_selection_across_clipped_webm_records() {
    let tone = tone_packet();
    for (middle, discard) in [
        (tone, 20_000_000),
        (tone, -10_000_000),
        (&[0xfc][..], -10_000_000),
    ] {
        let s = padded_webm(&[
            (0, tone, 0),
            (20, &[0xfd], 0),
            (30, middle, discard),
            (35, &[0xfc, 0x7e], 0),
            (55, tone, 0),
        ]);
        let mix = listen(&s, 4);
        let selected: Vec<_> = mix
            .regions()
            .iter()
            .filter(|r| r.frame == FrameId(4))
            .map(|r| (r.gap.samples.clone(), r.first_sample))
            .collect();
        if discard < 0 && middle == tone {
            // The middle packet left a measured island. Neither empty
            // frames nor a short selection may replace those samples.
            assert_eq!(selected, [(1680..1920, 0), (2400..2640, 720)]);
        } else {
            assert_eq!(selected, [(1680..2640, 0)]);
        }
        assert!(!mix.has_replacement(1680..2640));
    }
}

#[test]
fn a_natural_end_is_not_a_trimmed_gap_boundary() {
    let tone = tone_packet();
    for prior in [&[0xe4, 0xff, 0xfe][..], &[0xe4]] {
        let s = padded_webm(&[
            (0, tone, 0),
            (20, prior, 0),
            (22, &[0xe4], -500_000),
            (25, &[0xe4], 0),
            (28, tone, 0),
        ]);
        for selected in [1, 3] {
            let mix = listen(&s, selected);
            let gap = mix
                .regions()
                .iter()
                .find(|r| r.frame == FrameId(3))
                .unwrap();
            assert_eq!(
                (gap.gap.samples.clone(), gap.first_sample),
                (1104..1200, 24)
            );
            assert!(!mix.has_replacement(1080..1104));
            assert_eq!(mix.regions().last().unwrap().gap.samples, 1200..1320);
        }
    }
}

#[test]
fn trimmed_out_of_order_gaps_do_not_hide_damage_or_short_frames() {
    let tone = tone_packet();
    for (later, damaged) in [(&[0xfc, 0x7e][..], false), (tone, true)] {
        let mut s = padded_webm(&[
            (0, tone, 0),
            (20, &[0xfd], 0),
            (30, &[0xfc], -10_000_000),
            (35, later, 0),
            (55, tone, 0),
        ]);
        s.frames[4].is_corrupted = damaged;
        let mix = listen(&s, 1);
        assert!(!mix.has_replacement(1680..2640));
        assert!(
            mix.regions()
                .iter()
                .filter(|r| r.frame == FrameId(2))
                .all(|r| r.gap.samples.end <= 1680)
        );
        if damaged {
            assert_eq!(mix.first_failure().unwrap().0, FrameId(4));
        } else {
            let r = mix.regions().last().unwrap();
            assert_eq!(
                (r.frame, r.gap.samples.clone(), r.first_sample),
                (FrameId(4), 1680..2640, 0)
            );
        }
    }
}

#[test]
fn only_the_packet_that_cut_a_measured_span_may_reuse_its_edge() {
    let tone = tone_packet();
    let s = padded_webm(&[
        (0, tone, 0),
        (20, &[0xf6, 2, 0xff, 0xfe], 0),
        (30, &[0xe4], 0),
        (32, &[0xe4], -500_000),
        (40, tone, 0),
    ]);
    for selected in [4, 5] {
        let mix = listen(&s, selected);
        let fourth = mix
            .regions()
            .iter()
            .find(|r| r.frame == FrameId(4))
            .unwrap();
        assert_eq!(
            (fourth.gap.samples.clone(), fourth.first_sample),
            (1584..1680, 24)
        );
        assert!(!mix.has_replacement(1560..1584));
        // The cut applies only to the explicit trim. The old packet
        // still owns its disjoint final 5 ms.
        let tail = mix.regions().last().unwrap();
        assert_eq!(
            (tail.frame, tail.gap.samples.clone(), tail.first_sample),
            (FrameId(2), 1680..1920, 720)
        );
    }
}

#[test]
fn almost_fully_trimmed_gaps_still_advance_the_quantized_clock() {
    let tone = tone_packet();
    for second in [&[0xe4][..], &[0xe4, 0x7e]] {
        for (trim_ns, trim) in [(0, 0), (-500_000, 24), (-2_250_000, 108)] {
            for rounded in [22, 23] {
                let s = padded_webm(&[
                    (0, tone, 0),
                    (20, second, trim_ns),
                    (rounded, &[0xe4], 0),
                    (25, tone, 0),
                ]);
                for selected in [1, 2, 3, 4] {
                    let mix = listen(&s, selected);
                    let regions: Vec<_> = mix
                        .regions()
                        .iter()
                        .map(|r| (r.frame, r.gap.samples.clone(), r.first_sample))
                        .collect();
                    assert_eq!(
                        regions,
                        [
                            (FrameId(2), 960 + trim..1080, trim),
                            (FrameId(3), 1080..1200, 0)
                        ]
                    );
                    assert!(!mix.has_replacement(960..960 + trim));
                }
            }
        }
    }
}

#[test]
fn a_reordered_clock_cannot_skip_a_trimmed_short_or_damaged_packet() {
    let tone = tone_packet();
    for (middle, damaged) in [(&[0xec, 0x7e][..], false), (tone, true)] {
        let mut s = padded_webm(&[
            (0, tone, 0),
            (20, &[0xec], 0),
            (22, middle, -2_500_000),
            (24, &[0xec], 0),
            (30, tone, 0),
        ]);
        s.frames[3].is_corrupted = damaged;
        for selected in [1, 3, 5] {
            let mix = listen(&s, selected);
            assert_eq!(mix.regions()[0].gap.samples, 960..1176);
            assert!(!mix.has_replacement(1176..1296));
            if damaged {
                assert_eq!(mix.first_failure().unwrap().0, FrameId(3));
            } else {
                let middle = &mix.regions()[1];
                assert_eq!(
                    (
                        middle.frame,
                        middle.gap.samples.clone(),
                        middle.first_sample
                    ),
                    (FrameId(3), 1176..1296, 120)
                );
            }
        }
    }
}

#[test]
fn a_reordered_empty_frame_cannot_erase_an_earlier_owner_with_its_leading_trim() {
    let tone = tone_packet();
    let s = padded_webm(&[
        (0, tone, 0),
        (20, &[0xfd], 0),
        (30, &[0xfc, 0x7e], -10_000_000),
        (32, &[0xec], 0),
        (37, &[0xec], -1_000_000),
        (60, tone, 0),
    ]);
    for selected in [1, 3, 6] {
        let mix = listen(&s, selected);
        assert_eq!(mix.regions()[0].gap.samples, 960..1920);
        assert!(mix.has_replacement(1776..1824));
        assert_eq!(mix.synthesized_samples(1776..1824), 48);
    }
}

#[test]
fn a_measured_overlap_is_not_the_preceding_packets_clock_edge() {
    let tone = tone_packet();
    for damaged in [false, true] {
        // The container preserves the independent 2.5 ms duration even
        // when the decoder cannot read the short packet.
        let mut s = padded_webm(&[
            (0, tone, 0),
            (20, &[0xf6, 2, 0xff, 0xfe], 0),
            (32, &[0xe4, 0x7e], 0),
            (33, tone, 0),
            (60, tone, 0),
        ]);
        s.frames[3].is_corrupted = damaged;
        for selected in [4, 5] {
            let mix = listen(&s, selected);
            assert!(!mix.has_replacement(1536..1584));
            assert_eq!(mix.synthesized_samples(1536..1584), 0);
            if damaged {
                assert_eq!(mix.first_failure().unwrap().0, FrameId(3));
            } else {
                let r = mix
                    .regions()
                    .iter()
                    .find(|r| r.frame == FrameId(3))
                    .unwrap();
                assert_eq!((r.gap.samples.clone(), r.first_sample), (1536..1584, 0));
            }
        }
    }
}

#[test]
fn a_window_boundary_is_not_the_preceding_packets_clock_edge() {
    let tone = tone_packet();
    let s = enhanced(&[
        (0, tone),
        (970, tone),
        (990, &[0xfc]),
        (999, &[0xe4, 0x7e]),
        (1000, tone),
    ]);
    let mix = listen(&s, 1);
    let r = mix
        .regions()
        .iter()
        .find(|r| r.frame == FrameId(4))
        .unwrap();
    assert_eq!((r.gap.samples.clone(), r.first_sample), (47952..48000, 0));
    assert!(!mix.has_replacement(47952..48000));
}

#[test]
fn measured_islands_do_not_erase_the_selected_gaps_tail() {
    let tone = tone_packet();
    for (selected, fillable) in [(&[0xfd, 0x7e, 0x7e][..], false), (&[0xfd][..], true)] {
        let session = enhanced(&[
            (0, tone),
            (20, selected),
            (30, &[0xf4, 0xff, 0xfe]),
            (40, &[0xfc]),
            (60, tone),
        ]);
        let mix = listen(&session, 2);
        assert!(!mix.has_replacement(1440..1920));
        let tail = mix.regions().last().unwrap();
        assert_eq!(
            (tail.frame, tail.gap.samples.clone(), tail.first_sample),
            (FrameId(2), 1920..2880, 960)
        );
        assert_eq!(mix.has_replacement(1920..2880), fillable);
        assert_eq!(
            mix.synthesized_samples(1920..2880),
            if fillable { 960 } else { 0 }
        );
    }
}

#[test]
fn a_packet_inside_measured_pcm_cannot_revoke_a_later_gap() {
    let tone = tone_packet();
    let mut partial = vec![0xfe, (tone.len() - 1) as u8];
    partial.extend_from_slice(&tone[1..]);
    let session = enhanced(&[(0, tone), (20, &partial), (25, &[0xf4]), (60, tone)]);
    for selected in [3, 4] {
        let mix = listen(&session, selected);
        let [tail] = mix.regions() else {
            panic!("only the second half of the partial packet is missing")
        };
        assert_eq!(
            (tail.frame, tail.gap.samples.clone(), tail.first_sample),
            (FrameId(2), 1920..2880, 960)
        );
        assert!(mix.has_replacement(1920..2880));
    }
}

#[test]
fn a_disjoint_short_or_damaged_packet_remains_protected_after_a_clock_reversal() {
    let tone = tone_packet();
    for (middle, damaged) in [(&[0xfc, 0x7e][..], false), (tone, true)] {
        let mut s = padded_webm(&[
            (0, tone, 0),
            (20, middle, -10_000_000),
            (22, &[0xe4], 0),
            (26, &[0xfc], 0),
            (46, tone, 0),
        ]);
        s.frames[2].is_corrupted = damaged;
        for selected in [3, 5] {
            let mix = listen(&s, selected);
            assert!(!mix.has_replacement(1440..1920));
            assert_eq!(mix.synthesized_samples(1440..1920), 0);
            if !damaged {
                let clipped = mix
                    .regions()
                    .iter()
                    .find(|r| r.frame == FrameId(2))
                    .unwrap();
                assert_eq!(
                    (clipped.gap.samples.clone(), clipped.first_sample),
                    (1440..1920, 480)
                );
            }
        }
    }
}

#[test]
fn a_trailing_short_frame_does_not_lock_an_earlier_empty_frame() {
    let tone = tone_packet();
    for (later, damaged) in [(&[0xf4, 0x7e][..], false), (tone, true)] {
        let mut s = enhanced(&[(0, tone), (20, &[0xfe, 0, 0x7e]), (25, later), (60, tone)]);
        s.frames[3].is_corrupted = damaged;
        let mix = listen(&s, 1);
        assert!(!mix.has_replacement(1200..1680));
        assert_eq!(mix.synthesized_samples(1200..1680), 0);
        assert!(mix.has_replacement(960..1200));
        assert!(!mix.has_replacement(1920..2880));
        if !damaged {
            assert!(mix.has_replacement(1680..1920));
            let right = mix
                .regions()
                .iter()
                .find(|r| r.gap.samples.start == 1680)
                .unwrap();
            assert_eq!((right.frame, right.first_sample), (FrameId(2), 720));
        }
    }
}

#[test]
fn silent_parts_of_mixed_or_exhausted_packets_are_not_device_replacements() {
    let tone = tone_packet();
    for (packet, next, silent) in [
        (&[0xfe, 0, 0x7e][..], 60, 1920..2880),
        (&[0xff, 5][..], 120, 3840..5760),
    ] {
        let s = enhanced(&[(0, tone), (20, packet), (next, tone)]);
        let mix = listen(&s, 1);
        assert!(mix.has_replacement(960..1920));
        assert_eq!(mix.synthesized_samples(silent.clone()), 0);
        assert!(!mix.has_replacement(silent.clone()));
        assert!(mix.replacement(silent.start).is_none());
    }
}

#[test]
fn a_selected_missing_packet_has_priority_over_later_skipped_records() {
    let tone = tone_packet();
    let s = padded_webm(&[
        (0, tone, 0),
        (20, &[0xfd], 0),
        (30, &[0xfc], -10_000_000),
        (35, &[0xfc, 0x7e], 0),
        (55, tone, 0),
    ]);
    let mix = listen(&s, 3);
    assert!(
        mix.regions()
            .iter()
            .any(|r| r.frame == FrameId(3) && r.gap.samples == (1920..2400))
    );
    let s = enhanced(&[(0, tone), (20, &[0xfd]), (30, &[0xfc, 0x7e]), (60, tone)]);
    let mix = listen(&s, 2);
    assert_eq!(mix.regions().len(), 2);
    assert!(mix.regions().iter().all(|r| r.frame == FrameId(2)));
    assert_eq!(mix.regions()[1].gap.samples, 1920..2880);
}

#[test]
fn the_selected_multistream_packet_owns_the_routing_of_an_overlapped_gap() {
    use analyzer_playback::AudioChannels;
    let double = |missing_stream: usize, missing_part: usize, gap: &[u8]| {
        // Self-delimited VBR pairs. Each stream has two 5 ms frames.
        let mut packet = Vec::new();
        let mut source = PACKETS[1];
        for stream in 0..4 {
            packet.push(if stream < 2 { 0xee } else { 0xea });
            let last = stream == 3;
            let n = if last {
                source.len() - 1
            } else {
                usize::from(source[1])
            };
            let header = if last { 1 } else { 2 };
            let frame = &source[header..header + n];
            let part = |index| {
                if stream == missing_stream && index == missing_part {
                    gap
                } else {
                    frame
                }
            };
            packet.push(part(0).len() as u8);
            if !last {
                packet.push(part(1).len() as u8);
            }
            packet.extend_from_slice(part(0));
            packet.extend_from_slice(part(1));
            source = &source[header + n..];
        }
        packet
    };
    let a = double(0, 1, &[]);
    let b = double(1, 0, &[]);
    let mut bytes = webm_header();
    for (t, packet) in [
        (0, PACKETS[0]),
        (5, a.as_slice()),
        (10, b.as_slice()),
        (20, PACKETS[2]),
    ] {
        let mut body = vec![0x81, 0, t, 0x80];
        body.extend_from_slice(packet);
        bytes.extend(element(&[0xa3], &body));
    }
    let session = analyzer_inputs::Inputs::from_bytes("overlap.webm", bytes.into(), None).unwrap();
    for (selected, stream, channels) in [(2, 0, [0, 2]), (3, 1, [3, 4])] {
        let mix = listen(&session, selected);
        let [region] = mix.regions() else {
            panic!("one routed interval")
        };
        assert_eq!(region.frame, FrameId(selected));
        assert_eq!(region.gap.stream, stream);
        let AudioChannels::Shared(outputs) = &region.gap.outputs else {
            panic!("a coupled signal")
        };
        assert_eq!(outputs.outputs(), channels);
        assert_eq!(region.gap.samples, 168..408);
    }
    // Now stream 1 is absent for the whole selection, so the measured
    // decoder skips the record. Stream 0 is still healthy in this packet.
    let mut partial = PACKETS[2].to_vec();
    let offset = 2 + usize::from(partial[1]);
    let n = usize::from(partial[offset + 1]);
    partial[offset + 1] = 0;
    partial.drain(offset + 2..offset + 2 + n);
    // Stream 0 on the earlier packet may itself be short. It cannot
    // mute the selected record's healthy pair or retain its old route.
    let short = double(0, 1, &[0x7e]);
    for earlier in [a.as_slice(), short.as_slice()] {
        let mut bytes = webm_header();
        for (t, packet) in [
            (0, PACKETS[0]),
            (5, earlier),
            (10, partial.as_slice()),
            (15, PACKETS[1]),
        ] {
            let mut body = vec![0x81, 0, t, 0x80];
            body.extend_from_slice(packet);
            bytes.extend(element(&[0xa3], &body));
        }
        let s = analyzer_inputs::Inputs::from_bytes("skipped.webm", bytes.into(), None).unwrap();
        let mix = listen(&s, 3);
        let [r] = mix.regions() else {
            panic!("only the selected stream")
        };
        assert_eq!(r.frame, FrameId(3));
        assert_eq!(r.gap.stream, 1);
        assert_eq!(r.gap.samples, 168..408);
        let AudioChannels::Shared(route) = &r.gap.outputs else {
            panic!("a stereo pair")
        };
        assert_eq!(route.outputs(), [3, 4]);
        assert!((168..408).any(|i| {
            mix.replacement(i)
                .is_some_and(|row| row[0] != 0. || row[2] != 0.)
        }));
    }
}

#[test]
fn a_layout_reset_and_a_later_layout_change_bound_the_same_replay() {
    let stereo = tone_packet();
    let mono: &[u8] = &[0xf8, 0xff, 0xfe];
    let mut s = enhanced(&[
        (0, stereo),
        (20, stereo),
        (40, mono),
        (60, &[0xf8]),
        (80, mono),
        (100, stereo),
        (120, mono),
        (140, &[0xf8]),
    ]);
    s.origin = analyzer_core::SessionOrigin::LiveTransport;
    s.format = analyzer_inputs::formats::PCAP;
    s.frames[0].payload_range = 0..0;
    for damaged in [2, 7] {
        s.frames[damaged].is_corrupted = true;
    }
    let output = listen(&s, 3);
    assert_eq!(output.first_failure().map(|(id, _)| id), None);
    let [r] = output.regions() else {
        panic!("only one gap in this layout")
    };
    assert_eq!(r.frame, FrameId(4));
    assert_eq!(r.gap.samples, 960..1920);
}

#[test]
fn whole_empty_packets_share_clock_tolerance_and_do_not_allocate_silent_tails() {
    let tiny: &[u8] = &[0xe4, 0xff, 0xfe];
    let rounded = enhanced(&[(0, tiny), (2, &[0xe4]), (5, tiny)]);
    for selected in [1, 2, 3] {
        let output = listen(&rounded, selected);
        let [r] = output.regions() else {
            panic!("one 2.5 ms packet")
        };
        assert_eq!(r.gap.samples, 120..240);
        assert_eq!(r.first_sample, 0);
    }

    let tone = tone_packet();
    let s = enhanced(&[
        (0, tone),
        (20, &[0xfc]),
        (40, &[0xfc]),
        (60, &[0xfc]),
        (80, &[0xfc]),
        (100, &[0xfc]),
        (120, tone),
    ]);
    let output = listen(&s, 1);
    assert_eq!(output.regions().len(), 5);
    assert!(output.has_replacement(960..1920));
    assert!(!output.has_replacement(3840..5760));
    assert_eq!(output.synthesized_samples(3840..5760), 0);
    assert!(output.replacement(4800).is_none());
}

#[test]
fn routed_outputs_are_shared_and_a_short_stream_does_not_mute_its_siblings() {
    use analyzer_playback::AudioChannels;
    let mut dops = SURROUND.to_vec();
    dops[2..4].fill(0);
    let short = |packet: &[u8]| {
        let mut coded = without_first_stream(packet);
        coded[1] = 1;
        coded.insert(2, 0x7e);
        coded
    };
    let s = movie(&dops, [PACKETS[0], &short(PACKETS[1]), &short(PACKETS[2])]);
    let output = listen(&s, 1);
    let [first, second] = output.regions() else {
        panic!("two short streams")
    };
    let route = |r: &analyzer_runtime::context::PlayoutRegion| {
        let AudioChannels::Shared(mapped) = &r.gap.outputs else {
            panic!("coupled stream")
        };
        mapped.outputs().as_ptr()
    };
    assert_eq!(route(first), route(second));
    assert_eq!(output.synthesized_samples(240..720), 0);
    assert!(output.has_replacement(240..480));
    assert!(!output.has_replacement(0..240));
    assert!(!output.has_replacement(720..730));
    assert!(!output.has_replacement(330..330));

    // Clock jumps discard predictor history. They cannot multiply
    // identical routing lists retained by the same listening window.
    let mut bytes = webm_header();
    for (t, packet) in [
        (0, PACKETS[0]),
        (5, PACKETS[1]),
        (10, &short(PACKETS[1])),
        (35, &short(PACKETS[2])),
        (40, PACKETS[2]),
    ] {
        let mut body = vec![0x81, 0, t, 0x80];
        body.extend_from_slice(packet);
        bytes.extend(element(&[0xa3], &body));
    }
    let s = analyzer_inputs::Inputs::from_bytes("routing.webm", bytes.into(), None).unwrap();
    let mix = listen(&s, 2);
    let [left, right] = mix.regions() else {
        panic!("two separated gaps")
    };
    assert_eq!(route(left), route(right));
    assert!(left.gap.samples.end < right.gap.samples.start);
}

#[test]
fn dops_keeps_the_informational_input_rate_and_indexed_routing() {
    let s = movie(SURROUND, PACKETS);
    let config = &s.frames[0];
    assert_eq!(config.kind, FrameKind::Config);
    let unit = s.sub_unit(config.sub_units[0]).unwrap();
    assert_eq!(unit.kind, units::OPUS_SPECIFIC_BOX);
    let header = view(&s, EntityAnchor::SubUnit(unit.id));
    assert_eq!(header.target, targets::OPUS_SPECIFIC_BOX);
    assert_eq!(header.raw_bytes.as_ref(), SURROUND);
    assert!(header.error_message.is_none());
    let node = |path| header.tree.find_by_path(path).unwrap();
    assert_eq!(node("output_channel_count").value, SyntaxValue::UInt(6));
    assert_eq!(node("input_sample_rate").value, SyntaxValue::UInt(44_100));
    assert_eq!(node("pre_skip").value, SyntaxValue::UInt(312));
    assert_eq!(node("pre_skip").span.byte_range(), 2..4);
    assert_eq!(node("output_gain").value, SyntaxValue::Int(-768));
    assert_eq!(node("mapping_family").value, SyntaxValue::UInt(1));
    assert_eq!(
        node("channel_mapping.stream_count").value,
        SyntaxValue::UInt(4)
    );
    assert_eq!(
        node("channel_mapping.coupled_count").value,
        SyntaxValue::UInt(2)
    );
    for (i, &entry) in SURROUND[13..].iter().enumerate() {
        let route = header
            .tree
            .find_by_path(&format!("channel_mapping.mapping_entry[{i}]"))
            .unwrap();
        assert_eq!(route.value, SyntaxValue::UInt(entry.into()));
        assert_eq!(route.span.byte_range(), 13 + i..14 + i);
        assert_eq!(
            header.tree.node_at_bit(BitPos::from_byte(13 + i)),
            BitHit::Node(route.id)
        );
    }
}

fn assert_contextual_streams(s: &AnalysisSession, id: FrameId, boundaries: &[usize]) {
    let frame = s.frame(id).unwrap();
    let unit = s.sub_unit(frame.sub_units[0]).unwrap();
    assert_eq!(unit.kind, units::OPUS_PACKET);
    assert_eq!(unit.byte_range, frame.payload_range);
    let read = playback().unit_inspector(s, unit.id).unwrap();
    for anchor in [EntityAnchor::Frame(id), EntityAnchor::SubUnit(unit.id)] {
        let initial = view(s, anchor);
        assert!(initial.error_message.is_none());
        assert!(!initial.unit_loaded(unit.id));
        let region = initial.region_for_unit(s, unit.id).unwrap();
        assert!(
            initial
                .tree
                .find_by_path("celt_header[0].silence")
                .is_none()
        );
        let more = read(s, unit, None, &mut || false).unwrap();
        let expanded = initial.with_unit_page(s, region, more).unwrap();
        assert_eq!(expanded.raw_bytes, initial.raw_bytes);
        assert!(expanded.unit_loaded(unit.id));
        assert!(expanded.unit_error(unit.id).is_none());
        assert!(!expanded.tree.is_partial());
        for (i, range) in boundaries.windows(2).enumerate() {
            let start = range[0];
            let end = range[1];
            let body = start
                + if end == expanded.raw_bytes.len() {
                    1
                } else {
                    2
                };
            let path = format!("streams.stream[{i}]");
            let frames = format!("{path}.frames");
            assert_eq!(
                initial.tree.find_by_path(&path).unwrap().span.byte_range(),
                start..end
            );
            assert_eq!(
                initial
                    .tree
                    .find_by_path(&frames)
                    .unwrap()
                    .span
                    .byte_range(),
                body..end
            );
            let length = expanded.tree.find_by_path(&format!("{path}.frame_length"));
            if body == start + 2 {
                let length = length.unwrap();
                assert_eq!(length.value, SyntaxValue::UInt((end - body) as u64));
                assert_eq!(
                    expanded.tree.node_at_bit(BitPos::from_byte(start + 1)),
                    BitHit::Node(length.id)
                );
            } else {
                assert!(length.is_none());
            }
            let symbols = expanded
                .tree
                .find_by_path(&format!("{frames}.symbols"))
                .unwrap();
            assert_eq!(symbols.span.byte_range(), body..end);
            let silence = expanded
                .tree
                .find_by_path(&format!("{frames}.symbols.celt_header[0].silence"))
                .unwrap();
            assert_eq!(silence.value, SyntaxValue::Bool(false));
            assert_eq!(
                expanded.backing.local_byte(unit.byte_range.start + body),
                Some(body)
            );
        }
    }
}

#[test]
fn dops_context_expands_each_stream_with_its_own_packet_boundaries() {
    let s = movie(SURROUND, PACKETS);
    let ids = track(&s, 1);
    assert_contextual_streams(&s, ids[2], &[0, 26, 55, 69, 82]);

    // A neighboring sample with an identical declaration owns a different
    // physical range. Its page cannot be attached to the selected frame.
    let initial = view(&s, EntityAnchor::Frame(ids[2]));
    let selected = s.frame(ids[2]).unwrap().sub_units[0];
    let region = initial.region_for_unit(&s, selected).unwrap();
    let previous = s.sub_unit(s.frame(ids[1]).unwrap().sub_units[0]).unwrap();
    let read = playback().unit_inspector(&s, previous.id).unwrap();
    let other = read(&s, previous, None, &mut || false).unwrap();
    assert!(initial.with_unit_page(&s, region, other).is_err());
    assert!(!initial.unit_loaded(selected));
}

#[test]
fn dops_family_zero_decodes_a_plain_stereo_packet_without_an_extra_length() {
    // Remove the Appendix B size byte of the first coupled stream.
    let stereo = PACKETS.map(|p| [&p[..1], &p[2..2 + usize::from(p[1])]].concat());
    let s = movie(STEREO, stereo.each_ref().map(Vec::as_slice));
    let ids = track(&s, 1);
    assert_eq!(s.tracks[0].channels, Some(2));
    assert_eq!(
        s.mp4_record(ids[0]).unwrap().audible_samples(),
        Some(120..240)
    );
    let pcm = playback().audio().decode_audio(&s, ids[2]).unwrap();
    assert_eq!(pcm.layout, ChannelLayout::stereo());
    assert_eq!(pcm.samples.len(), 480);
    assert!((pcm.samples[438] + 0.08523302).abs() < 0.0001);
    assert!((pcm.samples[439] + 0.12102775).abs() < 0.0001);
    let probe = pcm.probe.unwrap();
    assert_eq!(probe.sources.len(), 1);
    assert!(
        probe
            .fields
            .iter()
            .any(|(name, v)| *name == "Final range" && v == "0x1cb1ef00")
    );
    assert_contextual_streams(&s, ids[2], &[0, 25]);
}

#[test]
fn dops_rejects_conflicting_stream_durations_without_losing_the_tocs() {
    use yams_diagnostics::Diagnostic;

    let mut damaged = PACKETS[2].to_vec();
    damaged[69] = 0xb0; // 10 ms instead of the other streams' 5 ms
    let s = movie(SURROUND, [PACKETS[0], PACKETS[1], &damaged]);
    let id = track(&s, 1)[2];
    let Err(DecodeError::DecoderFailed(error)) = playback().audio().decode_audio(&s, id) else {
        panic!("conflicting Opus stream durations must fail decoding");
    };
    assert_eq!(error.frame_id(), id);
    assert_eq!(error.diagnostic().unwrap().code(), "opus.stream_duration");
    let unit = s.frame(id).unwrap().sub_units[0];
    let initial = view(&s, EntityAnchor::SubUnit(unit));
    assert!(initial.error_message.is_some());
    assert_eq!(initial.raw_bytes.as_ref(), damaged.as_slice());
    let bad = initial
        .tree
        .find_by_path("streams.stream[3].toc.bits.config")
        .unwrap();
    assert_eq!(bad.value, SyntaxValue::UInt(22));
    assert_eq!(bad.span.start, BitPos::from_byte(69));
    assert_eq!(
        initial.tree.node_at_bit(bad.span.start),
        BitHit::Node(bad.id)
    );
}
